//! Minimal YouTube InnerTube (`youtubei/v1`) client.
//!
//! Finds recordings (search), says what they are (queue), suggests more of them
//! (next), reads the pages of artists, albums and podcasts (browse) and extracts
//! a direct audio stream (player), without an account.
//!
//! Search results and radio songs name their video. A track from the Deezer
//! catalog does not, and gets one as follows:
//! 1. Search YouTube Music songs by artist, title, version and duration.
//!    Fall back to ranked WEB videos when the catalog has no suitable match.
//! 2. Select a supported audio-only stream with a usable HTTPS URL.
//! 3. Check once per anonymous session that the CDN serves whole files to it.
//! 4. Report missing formats or service restrictions without loading video.

mod page;

use crate::answer::{Answer, At, List};
use crate::http::Names;
use crate::http3::{self, Http3, Reply};
use crate::language::{for_services, say};
use crate::models::{
    Item, Kind, Page, PageKind, PageLink, Rest, SavedTrack, Shelf, Text, places, share, video_key,
};
use anyhow::{Context, Result, bail};
use futures::future::BoxFuture;
use icu_normalizer::properties::{CanonicalDecompositionBorrowed, Decomposed};
use page::Part;
use reqwest::header::{self, HeaderMap};
use reqwest::{Request, Response, StatusCode, Url};
use serde::Serialize;
use smol_str::format_smolstr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const YTI_DOMAIN: &str = "www.youtube.com";

// ---- InnerTube clients ---------------------------------------------------

/// A website, as its services know it. They answer versions of any year alike.
#[derive(Serialize)]
struct Site {
    #[serde(skip)]
    host: &'static str,
    #[serde(rename = "clientName")]
    client: &'static str,
    #[serde(rename = "clientVersion")]
    version: &'static str,
}

const WEB: Site = Site {
    host: "https://www.youtube.com",
    client: "WEB",
    version: "2.20250101.00.00",
};
const MUSIC: Site = Site {
    host: "https://music.youtube.com",
    client: "WEB_REMIX",
    version: "1.20250101.01.00",
};

// Restrict the large search response to the song metadata used below.
const MUSIC_FIELDS: &str = concat!(
    "contents/tabbedSearchResultsRenderer/tabs/tabRenderer/content/sectionListRenderer/",
    "contents/musicShelfRenderer/contents/musicResponsiveListItemRenderer(",
    "playlistItemData/videoId,flexColumns/musicResponsiveListItemFlexColumnRenderer/",
    "text/runs(text,navigationEndpoint/watchEndpoint/videoId))"
);

const VIDEO_FIELDS: &str = concat!(
    "contents/twoColumnSearchResultsRenderer/primaryContents/sectionListRenderer/",
    "contents/itemSectionRenderer/contents/videoRenderer(videoId,title/runs/text,",
    "ownerText/runs/text,ownerBadges/metadataBadgeRenderer/style,lengthText/simpleText)"
);

/// What the app shows of a song in a YouTube Music queue.
macro_rules! queue_song {
    () => {
        concat!(
            "playlistPanelVideoRenderer(title/runs/text,shortBylineText/runs/text,",
            "longBylineText/runs(text,navigationEndpoint/browseEndpoint(browseId,",
            "browseEndpointContextSupportedConfigs)),",
            "thumbnail/thumbnails(url,width),",
            "lengthText/runs/text,videoId,selected,navigationEndpoint/watchEndpoint/",
            "watchEndpointMusicSupportedConfigs/watchEndpointMusicConfig/musicVideoType)"
        )
    };
}

// Request the same queue shown on Music's "Up next" tab, omitting menus,
// tracking data, lyrics and the duplicate music-video counterparts.
const QUEUE_FIELDS: &str = concat!(
    "contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/",
    "watchNextTabbedResultsRenderer/tabs/tabRenderer/content/musicQueueRenderer/",
    "content/playlistPanelRenderer/contents(",
    queue_song!(),
    ",playlistPanelVideoWrapperRenderer/primaryRenderer/",
    queue_song!(),
    ")"
);

const DESCRIBE_FIELDS: &str = concat!(
    "queueDatas/content(",
    queue_song!(),
    ",playlistPanelVideoWrapperRenderer/primaryRenderer/",
    queue_song!(),
    ")"
);

/// A page has everything in it that the website shows, and says a lot more. It
/// refuses to leave that out by naming all fields.
const PAGE_FIELDS: &str = concat!(
    "contents,header,microformat/microformatDataRenderer/thumbnail,",
    "continuationContents,onResponseReceivedActions"
);

/// What the app shows of an entry that a search has found.
macro_rules! found {
    () => {
        concat!(
            "(title,continuations,contents/musicResponsiveListItemRenderer(",
            "flexColumns,fixedColumns,playlistItemData,badges,thumbnail,",
            "navigationEndpoint,musicItemRendererDisplayPolicy))"
        )
    };
}

const LIST_FIELDS: &str = concat!(
    "contents/tabbedSearchResultsRenderer/tabs/tabRenderer/content/sectionListRenderer/",
    "contents/musicShelfRenderer",
    found!(),
    ",continuationContents/musicShelfContinuation",
    found!()
);

/// Of the page of all podcasts, only the names and pictures of the shows. The
/// app asks for them every time it starts, and they are a small part of it.
const SHOWS_FIELDS: &str = concat!(
    "contents/singleColumnBrowseResultsRenderer/tabs/tabRenderer/content/",
    "sectionListRenderer/contents/musicCarouselShelfRenderer(header,contents/",
    "musicTwoRowItemRenderer(title,subtitle,navigationEndpoint,thumbnailRenderer))"
);

/// In English, the names of generated channels are known.
const ENGLISH: &str = "en";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchKind {
    Songs,
    Videos,
    Artists,
    Albums,
    Podcasts,
    Episodes,
}

const VISITOR: &str = "https://www.youtube.com/youtubei/v1/visitor_id?prettyPrint=false";

/// The whole answer also describes every video format and the page's ads.
const PLAYER: &str = concat!(
    "https://www.youtube.com/youtubei/v1/player?prettyPrint=false&fields=",
    "playabilityStatus(status,reason),",
    "streamingData/adaptiveFormats(url,mimeType,bitrate,contentLength,isDrc,audioTrack)"
);

/// Identity sent to [`PLAYER`]. Most official apps now get URLs that stop
/// after the first megabyte unless the device proves its integrity. These
/// are the ones still served whole files, as tracked by yt-dlp.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlayerClient {
    #[serde(skip)]
    id: &'static str,
    client_name: &'static str,
    client_version: &'static str,
    device_make: &'static str,
    device_model: &'static str,
    os_name: &'static str,
    os_version: &'static str,
    user_agent: &'static str,
}

/// Offers Opus. Only answers to a session.
const VISION: PlayerClient = PlayerClient {
    id: "101",
    client_name: "VISIONOS",
    client_version: "1.02",
    device_make: "Apple",
    device_model: "RealityDevice17,1",
    os_name: "visionOS",
    os_version: "26.5.23O471",
    user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 \
                 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
};

/// Offers only AAC, but needs no session.
const PRODUCER: PlayerClient = PlayerClient {
    id: "92",
    client_name: "IOS_PRODUCER",
    client_version: "0.147.945",
    device_make: "Apple",
    device_model: "iPhone16,2",
    os_name: "iPhone",
    os_version: "18.3.2.22D82",
    user_agent: "com.google.ios.youtubeproducer/0.147.945 \
                 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
};

/// Who asks a question, and from where.
#[derive(Serialize)]
struct Client<'a, W> {
    #[serde(flatten)]
    who: &'a W,
    #[serde(rename = "hl")]
    language: &'a str,
    #[serde(rename = "gl", skip_serializing_if = "Option::is_none")]
    country: Option<&'a str>,
    #[serde(rename = "visitorData", skip_serializing_if = "Option::is_none")]
    visitor: Option<&'a str>,
}

/// The JSON of a question. Everything goes there from where it is.
fn question<W: Serialize, B: Serialize>(client: Client<'_, W>, body: &B) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct Context<C> {
        client: C,
    }
    #[derive(Serialize)]
    struct Question<'a, C, B> {
        context: Context<C>,
        #[serde(flatten)]
        body: &'a B,
    }
    let context = Context { client };
    Ok(serde_json::to_vec(&Question { context, body })?)
}

/// A shorter file proves nothing: distrusted sessions get ~900 KB of any song.
const MIN_PROOF: u64 = 3 * 512 * 1024;
/// About one session in five is distrusted from the start.
const SESSION_ATTEMPTS: usize = 4;

#[derive(Debug, thiserror::Error)]
pub enum AudioUnavailable {
    #[error("YouTube LOGIN_REQUIRED")]
    LoginRequired,
    /// YouTube distrusts the address the request came from.
    #[error("YouTube LOGIN_REQUIRED: verification requested")]
    VerificationRequired,
    #[error("YouTube HTTP 429")]
    RateLimited(Duration),
    #[error("No compatible full audio stream")]
    NoAudio,
    #[error("YouTube refused playback: {0}")]
    Refused(String),
    #[error("the tunnel did not connect")]
    TunnelDown,
}

/// An anonymous visitor. YouTube decides whether to trust each one when it is
/// created, and the decision holds for every song.
#[derive(Clone)]
struct Session {
    visitor: Arc<str>,
    trusted: bool,
}

/// Takes a question to a website and brings the answer.
pub(crate) trait Web: Send + Sync {
    fn ask(&self, question: Request) -> BoxFuture<'_, Result<Response>>;
}

impl Web for reqwest::Client {
    fn ask(&self, question: Request) -> BoxFuture<'_, Result<Response>> {
        let answer = self.execute(question);
        Box::pin(async { Ok(answer.await?) })
    }
}

/// Whether this is about the address that a request came from, and not about
/// what it asked for.
pub(crate) fn refusal(status: StatusCode, headers: &HeaderMap) -> Option<AudioUnavailable> {
    match status {
        StatusCode::FORBIDDEN => Some(AudioUnavailable::VerificationRequired),
        StatusCode::TOO_MANY_REQUESTS => {
            let delay = headers.get(header::RETRY_AFTER);
            let delay = delay.and_then(|h| h.to_str().ok()?.parse().ok());
            let delay = Duration::from_secs(delay.unwrap_or(300));
            Some(AudioUnavailable::RateLimited(delay))
        }
        _ => None,
    }
}

/// How song requests reach YouTube.
enum Link<'a> {
    Tcp(&'a reqwest::Client),
    Quic(http3::Connection),
}

impl Link<'_> {
    async fn post(
        &self,
        url: &str,
        headers: &[(&'static str, &str)],
        body: Vec<u8>,
    ) -> Result<Reply> {
        let http = match self {
            Self::Tcp(http) => http,
            Self::Quic(connection) => return connection.post(url, headers, body).await,
        };
        let mut request = http
            .post(url)
            .timeout(Duration::from_secs(12))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = request.send().await?;
        Ok(Reply {
            status: response.status(),
            headers: std::mem::take(response.headers_mut()),
            body: response.bytes().await?,
        })
    }
}

fn decode(reply: Reply) -> Result<Answer> {
    if let Some(refusal) = refusal(reply.status, &reply.headers) {
        return Err(refusal.into());
    }
    anyhow::ensure!(reply.status.is_success(), "HTTP {}", reply.status);
    Answer::read(reply.body)
}

/// Thin wrapper around a shared [`reqwest::Client`] that speaks InnerTube.
pub struct Innertube {
    http: reqwest::Client,
    /// For everything but songs.
    web: Box<dyn Web>,
    /// For songs, which some addresses only get this way.
    http3: Option<Http3>,
    session: Mutex<Option<Session>>,
}

impl Innertube {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            web: Box::new(http.clone()),
            http,
            http3: None,
            session: Mutex::default(),
        }
    }

    /// Request songs over [HTTP/3](crate::http3).
    pub fn over_http3(http: reqwest::Client) -> Result<Self> {
        Ok(Self {
            http3: Some(Http3::new()?),
            ..Self::new(http)
        })
    }

    pub(crate) fn asking(self, web: Box<dyn Web>) -> Self {
        Self { web, ..self }
    }

    /// What the service plays after a video: the rest of a playlist, or
    /// without one the radio of a song. A radio varies on every call. Nothing
    /// after the end of a playlist is an answer, but without a queue the call
    /// has failed. It never falls back to a search by title.
    pub async fn following(
        &self,
        video: &str,
        playlist: Option<&str>,
    ) -> Result<Vec<Arc<SavedTrack>>> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Seed<'a> {
            video_id: &'a str,
            playlist_id: &'a str,
            is_audio_only: bool,
            enable_persistent_playlist_panel: bool,
            tuner_setting_value: &'a str,
        }
        anyhow::ensure!(valid_video_id(video), "invalid YouTube Music seed");
        let radio = format_smolstr!("RDAMVM{video}");
        let playlist = playlist.unwrap_or(&radio);
        let body = Seed {
            video_id: video,
            playlist_id: playlist,
            is_audio_only: true,
            enable_persistent_playlist_panel: true,
            tuner_setting_value: "AUTOMIX_SETTING_NORMAL",
        };
        let answer = self
            .ask(&MUSIC, "next", QUEUE_FIELDS, &for_services(), &body)
            .await?;
        let tracks = parse_following(&answer, video)?;
        log::info!("{} tracks after {video} in {playlist}", tracks.len());
        Ok(tracks)
    }

    /// Prefer a song released by the requested artist. A platform-wide
    /// video search also includes concerts, covers and unrelated uploads.
    pub async fn match_track(&self, artist: &str, title: &str, duration_secs: u32) -> Result<Text> {
        let query = format!("{artist} {title}");
        let target = TrackMatch::new(artist, title, duration_secs);
        for kind in [SearchKind::Songs, SearchKind::Videos] {
            let answer = match self.search(&query, kind, ENGLISH).await {
                Ok(answer) => answer,
                Err(e) if kind == SearchKind::Songs => {
                    log::debug!("YouTube Music search failed: {e:#}");
                    continue;
                }
                Err(e) => return Err(e),
            };
            if let Some(best) = target.best(&answer, kind) {
                log::info!(
                    "yt match '{query}' → '{}' [{}] ({}s, {kind:?}, id={})",
                    best.title,
                    best.channel,
                    best.duration_secs.unwrap_or(0),
                    best.video_id
                );
                return Ok(best.video_id.into());
            }
        }
        bail!("no matching recording for '{query}'")
    }

    /// The videos for a query, best match first.
    pub async fn find(&self, query: &str, kind: SearchKind) -> Result<Vec<Text>> {
        let answer = self.search(query, kind, &for_services()).await?;
        let mut ids = Vec::new();
        for_candidates(answer.root(), kind, &mut |found| {
            if valid_video_id(found.video_id) {
                ids.push(found.video_id.into());
            }
        });
        Ok(ids)
    }

    /// What videos are, in their order. Leaves out those that cannot be played.
    pub async fn describe(&self, ids: &[Text]) -> Result<Vec<Arc<SavedTrack>>> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Videos<'a> {
            video_ids: &'a [Text],
        }
        let body = Videos { video_ids: ids };
        let answer = self
            .ask(
                &MUSIC,
                "music/get_queue",
                DESCRIBE_FIELDS,
                &for_services(),
                &body,
            )
            .await?;
        Ok(parse_descriptions(&answer))
    }

    // ---- pages -----------------------------------------------------------

    pub async fn page(&self, link: &PageLink) -> Result<Page> {
        let names = [("browseId", &*link.id), ("params", &link.params)];
        // Most of them have only one part.
        let names = &names[..if link.params.is_empty() { 1 } else { 2 }];
        let answer = self
            .ask(
                &MUSIC,
                "browse",
                PAGE_FIELDS,
                &for_services(),
                &Names(names),
            )
            .await?;
        page::page(&answer, link).with_context(|| format!("nothing on the page {}", link.id))
    }

    /// More entries of a list, and where it goes on after them. `common` is
    /// what the page of the list says about all of them.
    pub async fn more(
        &self,
        rest: &Rest,
        common: &SavedTrack,
    ) -> Result<(Vec<Item>, Option<Rest>)> {
        let fields = match rest.service {
            "search" => LIST_FIELDS,
            _ => PAGE_FIELDS,
        };
        let body = Names(&[("continuation", &rest.token)]);
        let answer = self
            .ask(&MUSIC, rest.service, fields, &for_services(), &body)
            .await?;
        Ok(page::more(&answer, common, rest.service))
    }

    /// The artists, albums, podcasts or episodes for a query.
    pub async fn list(&self, query: &str, kind: SearchKind) -> Result<Vec<Shelf>> {
        let answer = self.search(query, kind, &for_services()).await?;
        Ok(page::found(&answer))
    }

    /// The podcasts that many listen to where the listener is. The page behind
    /// them has more, by subject.
    pub async fn shows(&self) -> Result<Shelf> {
        let link = PageLink {
            kind: PageKind::List,
            name: Text::new_static(say().podcasts),
            id: Text::new_static("FEmusic_non_music_audio"),
            params: Text::default(),
        };
        let body = Names(&[("browseId", &link.id)]);
        let answer = self
            .ask(&MUSIC, "browse", SHOWS_FIELDS, &for_services(), &body)
            .await?;
        let page = page::page(&answer, &link);
        let shelf = page.and_then(|page| page.shelves.into_iter().next());
        Ok(Shelf {
            title: link.name.clone(),
            more: Some(link),
            ..shelf.context("YouTube Music lists no podcasts")?
        })
    }

    /// What its makers have written about an episode.
    pub async fn about(&self, video: &str) -> Result<Option<String>> {
        let body = Names(&[("browseId", &format_smolstr!("MPED{video}"))]);
        let answer = self
            .ask(&MUSIC, "browse", "contents", &for_services(), &body)
            .await?;
        Ok(page::about(&answer))
    }

    async fn search(&self, query: &str, kind: SearchKind, language: &str) -> Result<Answer> {
        // Which tab of the results it is, the way that the websites ask for it.
        let (site, filter, fields) = match kind {
            SearchKind::Songs => (&MUSIC, "EgWKAQIIAWoKEAkQBRAKEAMQBA%3D%3D", MUSIC_FIELDS),
            SearchKind::Videos => (&WEB, "EgIQAQ%3D%3D", VIDEO_FIELDS),
            SearchKind::Artists => (&MUSIC, "EgWKAQIgAWoSEAUQDhADEAkQChAEEBAQFRAR", LIST_FIELDS),
            SearchKind::Albums => (&MUSIC, "EgWKAQIYAWoSEAUQDhADEAkQChAEEBAQFRAR", LIST_FIELDS),
            SearchKind::Podcasts => (&MUSIC, "EgWKAQJQAWoOEBEQEBADEAQQChAJEBU%3D", LIST_FIELDS),
            SearchKind::Episodes => (&MUSIC, "EgWKAQJIAWoOEBEQEBADEAQQChAJEBU%3D", LIST_FIELDS),
        };
        let body = Names(&[("query", query), ("params", filter)]);
        self.ask(site, "search", fields, language, &body).await
    }

    /// Ask a website for some fields of what it knows. YouTube goes by the
    /// country of the connection. Where it has no music, or not the language,
    /// it refuses or says nothing, and then gets asked like in its own country.
    async fn ask(
        &self,
        site: &Site,
        service: &str,
        fields: &str,
        language: &str,
        body: &(impl Serialize + Sync),
    ) -> Result<Answer> {
        let url = format!(
            "{}/youtubei/v1/{service}?prettyPrint=false&fields={fields}",
            site.host
        );
        let mut at_home = false;
        loop {
            let client = Client {
                who: site,
                language: if at_home { ENGLISH } else { language },
                country: at_home.then_some("US"),
                visitor: None,
            };
            let request = self
                .http
                .post(&url)
                .timeout(Duration::from_secs(8))
                .header(header::CONTENT_TYPE, "application/json")
                .body(question(client, body)?);
            let response = self.web.ask(request.build()?).await;
            let response = response.with_context(|| format!("ask YouTube, {service}"))?;
            if let Some(refusal) = refusal(response.status(), response.headers()) {
                let error = anyhow::Error::new(refusal);
                return Err(error.context(format!("ask YouTube, {service}")));
            }
            if at_home || response.status() != StatusCode::BAD_REQUEST {
                let answer = response.error_for_status()?.bytes().await?;
                let answer = Answer::read(answer)?;
                if at_home || answer.root().says_something() {
                    return Ok(answer);
                }
            }
            log::info!("YouTube has no {service} for {language} in this country");
            at_home = true;
        }
    }

    /// Select only a directly available audio format supported by the decoder.
    pub async fn audio_stream(&self, video_id: &str) -> Result<AudioStream> {
        let link = match &self.http3 {
            Some(http3) => Link::Quic(http3.connect(YTI_DOMAIN).await?),
            None => Link::Tcp(&self.http),
        };
        let error = match self.opus_stream(&link, video_id).await {
            Ok(stream) => return Ok(stream),
            Err(e) => e,
        };
        // Another identity cannot cure a rate limit or a missing connection.
        match error.downcast_ref() {
            None | Some(AudioUnavailable::RateLimited(_)) => return Err(error),
            Some(reason) => log::info!("{video_id}: {reason}, trying AAC"),
        }
        match self.player(&link, &PRODUCER, video_id, None).await {
            Ok(answer) => self.stream_from(&answer, video_id, None).map_err(|_| error),
            Err(_) => Err(error),
        }
    }

    /// Find a session that the CDN trusts and keep it for the next songs.
    async fn opus_stream(&self, link: &Link<'_>, video_id: &str) -> Result<AudioStream> {
        for _ in 0..SESSION_ATTEMPTS {
            let session = self.session(link).await?;
            let answer = self
                .player(link, &VISION, video_id, Some(&session.visitor))
                .await?;
            let stream = self.stream_from(&answer, video_id, Some(&session.visitor))?;
            if session.trusted || self.serves_whole_file(&stream).await? {
                if stream.content_length > MIN_PROOF
                    && let Some(current) = &mut *self.session.lock().unwrap()
                    && current.visitor == session.visitor
                {
                    current.trusted = true;
                }
                return Ok(stream);
            }
            log::info!("YouTube distrusts this session, starting another");
            self.distrust(&stream);
        }
        Err(AudioUnavailable::VerificationRequired.into())
    }

    /// A distrusted session plays the beginning and then gets 403 for every
    /// later byte, which ends the song early and breaks any forward seek.
    async fn serves_whole_file(&self, stream: &AudioStream) -> Result<bool> {
        let last = stream.content_length.saturating_sub(1);
        let response = self
            .http
            .get(stream.url.clone())
            .header(header::RANGE, format!("bytes={last}-{last}"))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("check audio stream")?;
        Ok(response.status() == StatusCode::PARTIAL_CONTENT)
    }

    /// Do not use the session behind a stream that the CDN refused again.
    pub(crate) fn distrust(&self, stream: &AudioStream) {
        let mut session = self.session.lock().unwrap();
        if session.as_ref().map(|s| &s.visitor) == stream.session.as_ref() {
            *session = None;
        }
    }

    async fn session(&self, link: &Link<'_>) -> Result<Session> {
        if let Some(session) = self.session.lock().unwrap().clone() {
            return Ok(session);
        }
        let client = Client {
            who: &WEB,
            language: ENGLISH,
            country: Some("US"),
            visitor: None,
        };
        let body = question(client, &Names(&[]))?;
        let reply = link.post(VISITOR, &[], body).await;
        let answer = reply
            .and_then(decode)
            .context("POST /youtubei/v1/visitor_id")?;
        let visitor = answer.root().at("responseContext/visitorData");
        let visitor = visitor
            .and_then(At::text)
            .context("YouTube returned no visitor")?;
        let session = Session {
            visitor: visitor.into(),
            trusted: false,
        };
        *self.session.lock().unwrap() = Some(session.clone());
        Ok(session)
    }

    async fn player(
        &self,
        link: &Link<'_>,
        client: &PlayerClient,
        video_id: &str,
        visitor: Option<&str>,
    ) -> Result<Answer> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Video<'a> {
            video_id: &'a str,
            content_check_ok: bool,
            racy_check_ok: bool,
        }
        let headers = [
            ("user-agent", client.user_agent),
            ("x-youtube-client-name", client.id),
            ("x-youtube-client-version", client.client_version),
            ("x-goog-visitor-id", visitor.unwrap_or_default()),
        ];
        let headers = &headers[..if visitor.is_some() { 4 } else { 3 }];
        let client = Client {
            who: client,
            language: ENGLISH,
            country: Some("US"),
            visitor,
        };
        let video = Video {
            video_id,
            content_check_ok: true,
            racy_check_ok: true,
        };
        let reply = link
            .post(PLAYER, headers, question(client, &video)?)
            .await
            .context("POST /youtubei/v1/player")?;
        let status = reply.status;
        if status.is_client_error() && refusal(status, &reply.headers).is_none() {
            return Err(AudioUnavailable::Refused(format!("HTTP {status}")).into());
        }
        let answer = decode(reply).context("/player response")?;
        check_playability(&answer)?;
        Ok(answer)
    }

    fn stream_from(
        &self,
        answer: &Answer,
        video_id: &str,
        visitor: Option<&Arc<str>>,
    ) -> Result<AudioStream> {
        let format = pick_audio_format(answer).ok_or(AudioUnavailable::NoAudio)?;
        Ok(AudioStream {
            url: Url::parse(format.url)?,
            content_length: format.content_length,
            bitrate: format.bitrate,
            codec: format.codec.into(),
            video_id: video_id.into(),
            http: self.http.clone(),
            session: visitor.cloned(),
        })
    }
}

/// Whether a text has these words in it, in capitals or not.
fn mentions(text: &str, words: &str) -> bool {
    places(text, words).next().is_some()
}

fn check_playability(answer: &Answer) -> Result<()> {
    let playability = answer.root().get("playabilityStatus");
    let field = |name| {
        let field = playability.and_then(|playability| playability.get(name));
        field.and_then(At::text).unwrap_or_default()
    };
    let (status, reason) = (field("status"), field("reason"));
    if status == "OK" {
        return Ok(());
    }
    Err(if mentions(reason, "not a bot") {
        AudioUnavailable::VerificationRequired
    } else if status == "LOGIN_REQUIRED" {
        AudioUnavailable::LoginRequired
    } else {
        AudioUnavailable::Refused(format!("{status} ({reason})"))
    }
    .into())
}

/// Direct audio URL and stream metadata selected from `/player`. The ranges
/// that arrive at the same time share it.
#[derive(Debug)]
pub struct AudioStream {
    pub url: Url,
    pub content_length: u64,
    pub bitrate: u64,
    /// `opus`, which comes as WebM, or some AAC, which comes as MP4.
    pub codec: Text,
    pub video_id: Text,
    /// The URL names the address that asked for it. Nobody checks that today,
    /// but fetch the audio from there all the same.
    pub http: reqwest::Client,
    pub(crate) session: Option<Arc<str>>,
}

impl AudioStream {
    /// How the name of a file with this audio ends.
    pub fn extension(&self) -> &'static str {
        if self.codec == OPUS { "webm" } else { "m4a" }
    }
}

const OPUS: &str = "opus";

/// A recording that a search has found, as the answer says it.
struct Candidate<'a> {
    video_id: &'a str,
    title: Part<'a>,
    channel: Part<'a>,
    album: Option<&'a str>,
    duration_secs: Option<u32>,
    verified_artist: bool,
}

/// "4:19", or "4.19" in some languages.
fn parse_length(s: &str) -> Option<u32> {
    s.split([':', '.']).try_fold(0u32, |total, part| {
        total
            .checked_mul(60)?
            .checked_add(part.trim().parse().ok()?)
    })
}

fn valid_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn queue_video(item: At<'_>) -> Option<At<'_>> {
    item.get("playlistPanelVideoRenderer").or_else(|| {
        item.at("playlistPanelVideoWrapperRenderer/primaryRenderer/playlistPanelVideoRenderer")
    })
}

fn parse_following(answer: &Answer, seed: &str) -> Result<Vec<Arc<SavedTrack>>> {
    let tabs = answer.root().list(concat!(
        "contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/",
        "watchNextTabbedResultsRenderer/tabs"
    ));
    let queue = "tabRenderer/content/musicQueueRenderer/content/playlistPanelRenderer/contents";
    let items = tabs.iter().find_map(|tab| tab.at(queue));
    let items = items.context("YouTube Music returned no queue")?.items();

    // If the service supplied history, only the items after the selected
    // entry follow. The selected cut can differ from the seed.
    let is_selected = |item| {
        let selected = queue_video(item).and_then(|video| video.get("selected"));
        selected.and_then(At::truth) == Some(true)
    };
    let selected = items.iter().position(is_selected);
    let following = items.iter().skip(selected.map_or(0, |index| index + 1));
    let mut seen = std::collections::HashSet::from([video_key(seed)]);
    Ok(following
        .filter_map(|item| queue_song(queue_video(item)?))
        .filter(|track| seen.insert(track.id))
        .map(Arc::new)
        .collect())
}

fn parse_descriptions(answer: &Answer) -> Vec<Arc<SavedTrack>> {
    let items = answer.root().list("queueDatas").iter();
    items
        .filter_map(|item| queue_song(queue_video(item.get("content")?)?))
        .map(Arc::new)
        .collect()
}

/// Of several sizes, one that is right for a list. See
/// [`sharper`](crate::cover::sharper) for others.
fn artwork(images: At<'_>) -> Option<Text> {
    let images = images.items().iter().filter_map(|image| {
        let url = image.get("url")?.text()?;
        let width = image.get("width").and_then(At::number).unwrap_or(0);
        url.starts_with("https://").then_some((url, width))
    });
    let best = images.min_by_key(|(_, width)| width.abs_diff(300))?;
    Some(best.0.into())
}

fn queue_song(video: At<'_>) -> Option<SavedTrack> {
    let id = video.get("videoId")?.text();
    let id = id.filter(|id| valid_video_id(id))?;
    let text = |name| Some(Part::of(video.get(name)?).text());
    let (title, artist) = (text("title")?, text("shortBylineText")?);
    let duration = parse_length(&text("lengthText")?)?;
    if title.is_empty() || artist.is_empty() || duration == 0 {
        return None;
    }
    // Songs say "Artist • Album • Year", with links to the pages of both.
    // Videos say "Artist • 34 mi de visualizações • 104 mil marcações".
    let mut album = Text::default();
    let pages = share(|pages| {
        for part in page::parts(video.list("longBylineText/runs")) {
            let known = pages.len();
            pages.extend(part.pages());
            let is_album = |page: &PageLink| page.kind == PageKind::Album;
            if album.is_empty() && pages[known..].iter().any(is_album) {
                album = part.text();
            }
        }
    });
    Some(SavedTrack {
        id: video_key(id),
        youtube_id: Some(id.into()),
        title,
        artist,
        album,
        cover: video.at("thumbnail/thumbnails").and_then(artwork),
        duration,
        kind: page::kind(video.get("navigationEndpoint")).unwrap_or(Kind::Video),
        pages,
        ..Default::default()
    })
}

fn song_candidate(song: At<'_>) -> Option<Candidate<'_>> {
    fn text(run: At<'_>) -> Option<&str> {
        run.get("text")?.text()
    }
    let mut columns = song.list("flexColumns").iter().map(|column| {
        let runs = column.at("musicResponsiveListItemFlexColumnRenderer/text/runs");
        runs.map(At::items)
    });
    let title = columns.next()??;
    // The subtitle groups are artists (possibly several), album and m:ss.
    let metadata = columns.next()??;
    let is_dot = |run| text(run).is_some_and(|text| text.trim() == "•");
    let mut groups = metadata.split(is_dot);
    let artists = groups.next()?;
    let album = text(groups.next()?.first()?)?;
    let length = text(metadata.iter().last()?)?;
    let id = song.at("playlistItemData/videoId").or_else(|| {
        title
            .first()?
            .at("navigationEndpoint/watchEndpoint/videoId")
    });
    let named = |runs: List<'_>| runs.iter().any(|run| text(run).is_some());
    (named(title) && named(artists)).then_some(Candidate {
        video_id: id?.text()?,
        title: Part(title),
        channel: Part(artists),
        album: Some(album),
        duration_secs: parse_length(length),
        verified_artist: false,
    })
}

fn video_candidate(video: At<'_>) -> Option<Candidate<'_>> {
    let title = video.list("title/runs");
    let length = video.at("lengthText/simpleText").and_then(At::text);
    let mut badges = video.list("ownerBadges").iter().map(|badge| {
        let style = badge.at("metadataBadgeRenderer/style");
        style.and_then(At::text)
    });
    (!title.is_empty()).then_some(Candidate {
        video_id: video.get("videoId")?.text()?,
        title: Part(title),
        channel: Part(video.list("ownerText/runs")),
        album: None,
        duration_secs: length.and_then(parse_length),
        verified_artist: badges.any(|style| style == Some("BADGE_STYLE_TYPE_VERIFIED_ARTIST")),
    })
}

/// Go through the recordings that a search has found, in their order.
fn for_candidates<'a>(answer: At<'a>, kind: SearchKind, visit: &mut impl FnMut(Candidate<'a>)) {
    let found = match kind {
        SearchKind::Videos => answer.get("videoRenderer").map(video_candidate),
        _ => {
            let song = answer.get("musicResponsiveListItemRenderer");
            song.map(song_candidate)
        }
    };
    if let Some(candidate) = found {
        candidate.into_iter().for_each(visit);
        return;
    }
    for inside in answer.values().chain(answer.items().iter()) {
        for_candidates(inside, kind, visit);
    }
}

/// Take the accents off a letter. Other marks, such as those that make another
/// syllable in Japanese, are not in this range and stay.
fn without_accents(mut c: char) -> char {
    const LETTERS: CanonicalDecompositionBorrowed = CanonicalDecompositionBorrowed::new();
    while let Decomposed::Expansion(letter, '\u{0300}'..='\u{036f}') = LETTERS.decompose(c) {
        c = letter;
    }
    c
}

/// Lowercase words without accents and punctuation, which differ between
/// catalogs and which people leave out when they type.
pub(crate) fn normalize(text: &str) -> String {
    let mut words = String::with_capacity(text.len());
    normalize_into(text.chars(), &mut words);
    words
}

/// The same in memory that was used before.
pub(crate) fn normalize_into(text: impl Iterator<Item = char>, out: &mut String) {
    out.clear();
    add_normalized(text, out);
}

/// Put them behind what is there already.
pub(crate) fn add_normalized(text: impl Iterator<Item = char>, out: &mut String) {
    let start = out.len();
    let mut space = false;
    for c in text.flat_map(char::to_lowercase) {
        // Unicode counts the strokes as part of these letters.
        let (letter, second) = match without_accents(c) {
            '\'' | '’' | '\u{0300}'..='\u{036f}' => continue,
            // A capital sigma does not say which one of the small ones it is.
            'ς' => ('σ', None),
            'ø' => ('o', None),
            'ł' => ('l', None),
            'đ' => ('d', None),
            'ı' => ('i', None),
            'ß' => ('s', Some('s')),
            'æ' => ('a', Some('e')),
            'œ' => ('o', Some('e')),
            c => (c, None),
        };
        if letter.is_alphanumeric() {
            if space {
                out.push(' ');
                space = false;
            }
            out.push(letter);
            out.extend(second);
        } else {
            space = out.len() > start;
        }
    }
}

/// Require complete words. "Alive" and "Olive" are not live versions.
fn split_phrase<'a>(text: &'a str, pattern: &str) -> Option<(&'a str, &'a str)> {
    if pattern.is_empty() {
        return None;
    }
    let (i, _) = text.match_indices(pattern).find(|&(i, _)| {
        (i == 0 || text.as_bytes()[i - 1] == b' ')
            && text
                .as_bytes()
                .get(i + pattern.len())
                .is_none_or(|&c| c == b' ')
    })?;
    Some((text[..i].trim_end(), text[i + pattern.len()..].trim_start()))
}

pub(crate) fn phrase(text: &str, pattern: &str) -> bool {
    split_phrase(text, pattern).is_some()
}

/// Whether normalized text names a concert.
fn live_marker(text: &str) -> bool {
    [
        "ao vivo",
        "en vivo",
        "live",
        "in concert",
        "em concerto",
        "unplugged",
        "concert",
        "tour",
    ]
    .iter()
    .any(|marker| phrase(text, marker))
}

struct TrackMatch {
    artist: String,
    title: String,
    duration_secs: u32,
    live: bool,
}

impl TrackMatch {
    fn new(artist: &str, title: &str, duration_secs: u32) -> Self {
        let title = normalize(title);
        let live = title.ends_with(" live")
            || [
                "ao vivo",
                "en vivo",
                "live at",
                "live in",
                "live from",
                "live on",
                "live version",
                "live session",
                "unplugged",
                "in concert",
            ]
            .iter()
            .any(|marker| phrase(&title, marker));
        Self {
            artist: normalize(artist),
            title,
            duration_secs,
            live,
        }
    }

    fn best<'a>(&self, answer: &'a Answer, kind: SearchKind) -> Option<Candidate<'a>> {
        let mut best: Option<(i32, Candidate<'a>)> = None;
        let mut words = Default::default();
        for_candidates(answer.root(), kind, &mut |candidate| {
            let score = self.score(&candidate, kind, &mut words);
            // Of equal ones, the search engine's first one.
            if let Some(score) = score
                && best.as_ref().is_none_or(|(highest, _)| score > *highest)
            {
                best = Some((score, candidate));
            }
        });
        best.map(|(_, candidate)| candidate)
    }

    /// The words of the candidates take turns in the same memory.
    fn score(
        &self,
        c: &Candidate<'_>,
        kind: SearchKind,
        [title, channel, album]: &mut [String; 3],
    ) -> Option<i32> {
        normalize_into(c.title.chars(), title);
        normalize_into(c.channel.chars(), channel);
        normalize_into(c.album.unwrap_or_default().chars(), album);
        let (title, channel, album) = (&**title, &**channel, &**album);
        let is_song = kind == SearchKind::Songs;
        // The artist may appear only in the credits on YouTube Music.
        let base_title = self.title.split(" feat ").next().unwrap_or_default();
        let (prefix, suffix) = split_phrase(title, base_title)?;
        if is_song
            && (!prefix.is_empty()
                || !(suffix.is_empty()
                    || suffix.starts_with("feat ")
                    || suffix.starts_with("ft ")
                    || suffix.starts_with("with ")
                    || suffix.starts_with("remaster")))
        {
            return None;
        }
        let artist_in_channel = phrase(channel, &self.artist);
        let vevo = channel.strip_suffix("vevo").is_some_and(|prefix| {
            prefix
                .split_whitespace()
                .flat_map(str::chars)
                .eq(self.artist.split_whitespace().flat_map(str::chars))
        });
        if !artist_in_channel && !vevo && (is_song || !phrase(title, &self.artist)) {
            return None;
        }

        // Only version markers outside the requested title count. "Live
        // Forever" must still match, but "Live Forever (Live)" must not.
        let extra_live = (prefix != self.artist && live_marker(prefix))
            || live_marker(suffix)
            || (album != self.title && live_marker(album));
        if extra_live && !self.live {
            return None;
        }
        for marker in [
            "cover",
            "karaoke",
            "instrumental",
            "reaction",
            "reacao",
            "tutorial",
            "remix",
            "mashup",
            "8d audio",
            "slowed",
            "sped up",
            "acoustic",
            "acustico",
        ] {
            if phrase(title, marker) && !phrase(&self.title, marker) {
                return None;
            }
        }

        let mut score = if title == self.title { 40 } else { 0 };
        if let Some(length) = c.duration_secs.filter(|_| self.duration_secs > 0) {
            let delta = length.abs_diff(self.duration_secs);
            // Music results should have the actual audio length. Official
            // videos, in contrast, may have a spoken intro or credits.
            score += match delta {
                0..=2 => 45,
                3..=5 => 35,
                6..=12 => 20,
                _ if is_song => return None,
                13..=30 => 5,
                _ => -20,
            };
        }
        score += if vevo || (artist_in_channel && c.verified_artist) {
            80
        } else if channel.strip_suffix(" topic") == Some(&self.artist) {
            70
        } else if channel == self.artist {
            55
        } else if artist_in_channel {
            20
        } else {
            0
        };
        if [
            "official audio",
            "audio oficial",
            "official video",
            "official music video",
            "video oficial",
            "clipe oficial",
        ]
        .iter()
        .any(|p| phrase(title, p))
        {
            score += 15;
        }
        Some(score)
    }
}

struct AudioFormat<'a> {
    url: &'a str,
    codec: &'a str,
    bitrate: u64,
    content_length: u64,
}

/// Videos can carry dubs and narration besides the original recording.
fn soundtrack_rank(format: At<'_>) -> u8 {
    let Some(track) = format.get("audioTrack") else {
        return 3;
    };
    let name = track.get("displayName").and_then(At::text);
    let name = name.unwrap_or_default();
    if mentions(name, "original") {
        3
    } else if mentions(name, "descriptive") {
        0
    } else if track.get("audioIsDefault").and_then(At::truth) == Some(true) {
        2
    } else {
        1
    }
}

/// Prefer the original recording with its dynamics intact, then WebM/Opus to
/// audio-only MP4/AAC, then the highest bitrate with a directly usable URL.
fn pick_audio_format(answer: &Answer) -> Option<AudioFormat<'_>> {
    let formats = answer.root().list("streamingData/adaptiveFormats");
    formats
        .iter()
        .filter_map(|f| {
            let mime = f.get("mimeType")?.text()?;
            // Accept audio-only representations. In particular, an MP4 video
            // which happens to carry AAC would waste mobile data and CPU.
            let container = mime.split(';').next().unwrap_or_default().trim();
            let codec = mime
                .split_once("codecs=")
                .map_or("", |(_, v)| v.trim_matches('"'));
            let opus = match container {
                "audio/webm" if codec == OPUS => true,
                "audio/mp4" if codec.starts_with("mp4a.40.") && !codec.contains(',') => false,
                _ => return None,
            };
            let format = AudioFormat {
                url: f
                    .get("url")?
                    .text()
                    .filter(|url| url.starts_with("https://"))?,
                codec,
                bitrate: f.get("bitrate").and_then(At::number).unwrap_or(0).into(),
                content_length: f
                    .get("contentLength")?
                    .text()?
                    .parse()
                    .ok()
                    .filter(|&len| len > 0)?,
            };
            // Same recording with the loud parts compressed.
            let compressed = f.get("isDrc").and_then(At::truth) == Some(true);
            let rank = (soundtrack_rank(f), !compressed, opus, format.bitrate);
            Some((rank, format))
        })
        .max_by_key(|(rank, _)| *rank)
        .map(|(_, format)| format)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn distinguish_verification_requests_from_account_only_tracks() {
        let check = |status, reason| {
            let answer = json!({"playabilityStatus": {"status": status, "reason": reason}});
            check_playability(&answer.into()).map_err(|e| e.downcast::<AudioUnavailable>().unwrap())
        };
        assert!(check("OK", "").is_ok());
        // YouTube also reports a distrusted address through other statuses.
        for status in ["LOGIN_REQUIRED", "UNPLAYABLE"] {
            assert!(matches!(
                check(status, "Sign in to confirm you’re Not a Bot"),
                Err(AudioUnavailable::VerificationRequired)
            ));
        }
        assert!(matches!(
            check("LOGIN_REQUIRED", "Sign in to view this video"),
            Err(AudioUnavailable::LoginRequired)
        ));
        assert!(matches!(
            check("UNPLAYABLE", "Video unavailable"),
            Err(AudioUnavailable::Refused(_))
        ));
    }

    fn picked(formats: Value) -> Option<String> {
        let answer = json!({"streamingData": {"adaptiveFormats": formats}});
        pick_audio_format(&answer.into()).map(|f| f.url.to_owned())
    }

    #[test]
    fn missing_direct_url_does_not_hide_a_later_playable_format() {
        let url = picked(json!([
            {"mimeType":"audio/webm; codecs=opus", "contentLength":"9", "bitrate":160000},
            {"mimeType":"audio/webm; codecs=opus", "contentLength":"9", "url":"https://example.org/song", "bitrate":96000},
            {"mimeType":"audio/webm; codecs=opus", "contentLength":"9", "url":"", "bitrate":192000},
            {"mimeType":"audio/webm; codecs=opus", "url":"https://example.org/endless", "bitrate":192000}
        ]));
        assert_eq!(url.as_deref(), Some("https://example.org/song"));
    }

    #[test]
    fn accepts_aac_audio_only_and_never_a_music_video() {
        let mut offered = json!([
            {"mimeType":"video/mp4; codecs=avc1,mp4a.40.2","url":"https://example.org/movie","contentLength":"9","bitrate":1200000},
            {"mimeType":"audio/mp4; codecs=mp4a.40.2,avc1","url":"https://example.org/mixed","contentLength":"9","bitrate":960000}
        ]);
        assert_eq!(picked(offered.clone()), None);
        offered.as_array_mut().unwrap().push(
            json!({"mimeType":"audio/mp4; codecs=mp4a.40.2", "url":"https://example.org/music","contentLength":"9","bitrate":128000})
        );
        assert_eq!(
            picked(offered).as_deref(),
            Some("https://example.org/music")
        );
    }

    #[test]
    fn prefers_the_original_recording_over_dubs_and_compressed_dynamics() {
        let format = |url: &str, bitrate: u64, extra: Value| {
            let mut format = json!({"mimeType": "audio/webm; codecs=\"opus\"", "contentLength": "9",
                "url": format!("https://example.org/{url}"), "bitrate": bitrate});
            format
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            format
        };
        let track = |name: &str, default: bool| json!({"audioTrack": {"displayName": name, "audioIsDefault": default}});
        // The louder master and the dub have the higher peak bitrates.
        assert_eq!(
            picked(json!([
                format("drc", 170000, json!({"isDrc": true})),
                format("full", 150000, json!({})),
                format("low", 60000, json!({}))
            ]))
            .as_deref(),
            Some("https://example.org/full")
        );
        assert_eq!(
            picked(json!([
                format("dub", 156000, track("Indonesian", false)),
                format("localized", 155000, track("Portuguese", true)),
                format("original", 144000, track("English (US) original", false)),
                format("narrated", 158000, track("English descriptive", false))
            ]))
            .as_deref(),
            Some("https://example.org/original")
        );
        assert_eq!(
            picked(json!([
                format("dub", 156000, track("Indonesian", false)),
                format("default", 144000, track("English", true))
            ]))
            .as_deref(),
            Some("https://example.org/default")
        );
    }

    fn radio_panel(items: Vec<Value>) -> Value {
        let panel = json!({"playlistPanelRenderer": {"contents": items}});
        let tab = json!({"tabRenderer": {"content": {"musicQueueRenderer": {"content": panel}}}});
        json!({"contents": {"singleColumnMusicWatchNextResultsRenderer": {"tabbedRenderer": {
            "watchNextTabbedResultsRenderer": {"tabs": [{}, tab]}
        }}}})
    }

    fn after(seed: &str, answer: Value) -> Result<Vec<Arc<SavedTrack>>> {
        parse_following(&answer.into(), seed)
    }

    fn radio_song(id: &str, title: &str, selected: bool) -> Value {
        json!({"playlistPanelVideoRenderer": {
            "videoId": id, "selected": selected, "title": {"runs": [{"text": title}]},
            "shortBylineText": {"runs": [{"text": "Artist A"}, {"text": " & "}, {"text": "B"}]},
            "lengthText": {"runs": [{"text": "3:09"}]},
            "thumbnail": {"thumbnails": [
                {"width": 120, "url": "https://art.test/small"},
                {"width": 302, "url": "https://art.test/medium"},
                {"width": 544, "url": "https://art.test/large"}
            ]}
        }})
    }

    #[test]
    fn radio_preserves_server_order_and_skips_history_seed_and_duplicates() {
        let seed = "J7p4bzqLvCw";
        let response = radio_panel(vec![
            radio_song("B3fore00000", "Previous", false),
            radio_song(seed, "Blinding Lights", true),
            json!({"playlistPanelVideoWrapperRenderer": {
                "primaryRenderer": radio_song("3_g2un5M350", "Starboy", false),
                "counterpart": [radio_song("C0unter0000", "Starboy Video", false)]
            }}),
            radio_song(seed, "Blinding Lights", false),
            radio_song("!nval!d0000", "Bad ID", false),
            radio_song("3_g2un5M350", "Starboy", false),
            json!({"playlistPanelVideoRenderer": {"videoId": "XfEMj-z3TtA"}}),
            radio_song("XfEMj-z3TtA", "STAY", false),
        ]);
        let tracks = after(seed, response).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].youtube_id.as_deref(), Some("3_g2un5M350"));
        assert_eq!(tracks[0].title, "Starboy");
        assert_eq!(tracks[0].artist, "Artist A & B");
        assert_eq!(tracks[0].duration, 189);
        assert_eq!(tracks[0].cover.as_deref(), Some("https://art.test/medium"));
        assert_eq!(tracks[1].title, "STAY");
    }

    #[test]
    fn radio_unavailable_never_falls_back_to_search_results() {
        let seed = "J7p4bzqLvCw";
        let unrelated = json!({"contents": [radio_song("3_g2un5M350", "Not a queue", false)]});
        assert!(after(seed, unrelated).is_err());
        let denied = json!({"playabilityStatus": {"status":"LOGIN_REQUIRED"}});
        assert!(after(seed, denied).is_err());
        // The last song of a playlist has nothing after it.
        let last = radio_panel(vec![radio_song(seed, "Blinding Lights", true)]);
        assert!(after(seed, last).unwrap().is_empty());
    }

    fn song(id: &str, artist: &str, title: &str, album: &str, duration: &str) -> Value {
        json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": { "videoId": id },
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": title}]}}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [
                    {"text": artist}, {"text": " • "}, {"text": album}, {"text": " • "}, {"text": duration}
                ]}}}
            ]
        }})
    }

    fn video(id: &str, channel: &str, title: &str, duration: &str) -> Value {
        json!({"videoRenderer": {
            "videoId": id,
            "ownerText": {"runs": [{"text": channel}]},
            "title": {"runs": [{"text": title}]},
            "lengthText": {"simpleText": duration}
        }})
    }

    #[test]
    fn youtube_music_says_which_videos_are_music() {
        // Each part of a line can link to a page. Its name depends on the
        // language, but not what it is.
        let byline = |parts: &[(&str, &str)]| -> Value {
            let part = |(text, page): &(&str, &str)| {
                if page.is_empty() {
                    return json!({ "text": text });
                }
                let kind = json!({"pageType": format!("MUSIC_PAGE_TYPE_{page}")});
                let link = json!({"browseEndpoint": {
                    "browseId": format!("id of {text}"),
                    "browseEndpointContextSupportedConfigs": {
                        "browseEndpointContextMusicConfig": kind
                    }
                }});
                json!({"text": text, "navigationEndpoint": link})
            };
            parts.iter().map(part).collect()
        };
        let item = |id: &str, kind: Option<&str>, byline: &Value| {
            let mut video = json!({
                "videoId": id,
                "title": {"runs": [{"text": "Amor a Três (Ao Vivo)"}]},
                "shortBylineText": {"runs": [{"text": "Príncipe"}]},
                "longBylineText": {"runs": byline},
                "lengthText": {"runs": [{"text": "4:02"}]}
            });
            if let Some(kind) = kind {
                video["navigationEndpoint"] = json!({"watchEndpoint": {
                    "watchEndpointMusicSupportedConfigs": {"watchEndpointMusicConfig": {
                        "musicVideoType": format!("MUSIC_VIDEO_TYPE_{kind}")
                    }}
                }});
            }
            json!({"content": {"playlistPanelVideoRenderer": video}})
        };
        let artist = ("Príncipe", "ARTIST");
        let dot = (" • ", "");
        let views = &byline(&[artist, dot, ("34 mi de visualizações", "")]);
        let song = &byline(&[artist, dot, ("Londres", "ALBUM"), dot, ("2019年", "")]);
        let mut blocked = item("lessonlesso", Some("UGC"), views);
        blocked["content"]["playlistPanelVideoRenderer"]["title"] = json!({});
        let answer = json!({"queueDatas": [
            item("3mheNafgN80", Some("OMV"), views),
            item("songsongson", Some("ATV"), song),
            item("concertconc", Some("OFFICIAL_SOURCE_MUSIC"), views),
            item("karaokekara", Some("UGC"), views),
            item("podcastpodc", Some("PODCAST_EPISODE"), views),
            item("unknownunkn", None, views),
            blocked
        ]});
        let found = parse_descriptions(&answer.into());
        let kinds: Vec<_> = found.iter().map(|track| track.kind).collect();
        use Kind::{Episode, Music, Video};
        assert_eq!(kinds, [Music, Music, Music, Video, Episode, Video]);
        assert_eq!(found[0].album, "");
        assert_eq!(found[1].album, "Londres");
        assert_eq!(found[0].duration, 242);
        let pages = found[1].pages.iter();
        let pages: Vec<_> = pages.map(|page| (page.kind, &*page.name)).collect();
        assert_eq!(
            pages,
            [(PageKind::Artist, "Príncipe"), (PageKind::Album, "Londres")]
        );
    }

    #[test]
    fn a_refusal_of_the_address_is_told_from_other_errors() {
        let decode = |status: u16, headers: &[(header::HeaderName, &'static str)]| {
            let headers = headers.iter().cloned();
            let headers =
                headers.map(|(name, value)| (name, header::HeaderValue::from_static(value)));
            decode(Reply {
                status: StatusCode::from_u16(status).unwrap(),
                headers: headers.collect(),
                body: "{}".into(),
            })
        };
        assert!(decode(200, &[]).is_ok());
        let reason = |result: Result<Answer>| {
            let error = result.err().unwrap();
            error.downcast::<AudioUnavailable>()
        };
        assert!(matches!(
            reason(decode(403, &[])),
            Ok(AudioUnavailable::VerificationRequired)
        ));
        for (headers, seconds) in [(&[][..], 300), (&[(header::RETRY_AFTER, "7")], 7)] {
            assert!(matches!(
                reason(decode(429, headers)),
                Ok(AudioUnavailable::RateLimited(delay)) if delay.as_secs() == seconds
            ));
        }
        for status in [400, 404, 500] {
            assert!(reason(decode(status, &[])).is_err());
        }
    }

    #[tokio::test]
    async fn a_country_without_music_gets_the_answers_of_another() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let site = Site {
            host: format!("http://{}", server.local_addr().unwrap()).leak(),
            client: "WEB",
            version: "1",
        };
        let clients = tokio::spawn(async move {
            let mut clients = Vec::new();
            for (status, answer) in [
                ("400 Bad Request", ""),
                ("200 OK", r#"{"videoId": "3mheNafgN80"}"#),
                ("200 OK", r#"{"contents": [{}]}"#),
                ("200 OK", r#"{"videoId": "3mheNafgN80"}"#),
                // At home, one question is enough.
                ("200 OK", r#"{"videoId": "3mheNafgN80"}"#),
            ] {
                let (mut socket, _) = server.accept().await.unwrap();
                let mut request = String::new();
                while !request.ends_with('}') {
                    let mut part = [0; 4096];
                    let len = socket.read(&mut part).await.unwrap();
                    assert_ne!(len, 0);
                    request += std::str::from_utf8(&part[..len]).unwrap();
                }
                let (_, question) = request.split_once("\r\n\r\n").unwrap();
                let question: Value = serde_json::from_str(question).unwrap();
                assert_eq!(question["query"], "amor");
                clients.push(question["context"]["client"].clone());
                let len = answer.len();
                let answer = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {len}\r\nconnection: close\r\n\r\n{answer}"
                );
                socket.write_all(answer.as_bytes()).await.unwrap();
            }
            clients
        });
        let yt = Innertube::new(crate::http::client().unwrap());
        for _ in 0..3 {
            let query = Names(&[("query", "amor")]);
            let answer = yt.ask(&site, "search", "videoId", "pt", &query).await;
            let answer = answer.unwrap();
            let video = answer.root().get("videoId").and_then(At::text);
            assert_eq!(video, Some("3mheNafgN80"));
        }
        let here = json!({"clientName": "WEB", "clientVersion": "1", "hl": "pt"});
        let home = json!({"clientName": "WEB", "clientVersion": "1", "hl": "en", "gl": "US"});
        let expected = [&here, &home, &here, &home, &here];
        assert!(clients.await.unwrap().iter().eq(expected));
    }

    #[test]
    fn lengths_are_understood_in_every_language() {
        for text in ["4:19", "04:19", "4.19"] {
            assert_eq!(parse_length(text), Some(259));
        }
        assert_eq!(parse_length("10:01:01"), Some(36_061));
        assert_eq!(parse_length("ao vivo"), None);
    }

    #[test]
    fn names_are_compared_without_accents_in_any_alphabet() {
        for (name, plain) in [
            ("Ação, Céu & Avião", "acao ceu aviao"),
            ("Beyoncé – Halo", "beyonce halo"),
            ("Björk's Jóga", "bjorks joga"),
            ("Dvořák: Žluťoučký kůň", "dvorak zlutoucky kun"),
            ("Świętokrzyska Łódź", "swietokrzyska lodz"),
            ("İstanbul Şarkısı", "istanbul sarkisi"),
            ("Sơn Tùng M-TP: Chạy Ngay Đi", "son tung m tp chay ngay di"),
            ("Røyksopp, Sigur Rós & Ænima", "royksopp sigur ros aenima"),
            ("Café (e\u{301}te\u{301})", "cafe ete"),
            ("Большой Ёлка", "большои елка"),
            // These marks make other letters, not accents.
            ("ガラスの仮面", "ガラスの仮面"),
            ("사랑했나봐", "사랑했나봐"),
        ] {
            assert_eq!(normalize(name), plain);
        }
    }

    #[test]
    fn music_catalog_checks_artist_title_album_version_and_duration() {
        let target = TrackMatch::new("Adele", "Hello", 295);
        let answer = Answer::from(json!([
            song("other", "Another singer", "Hello", "25", "4:55"),
            song("wrong-title", "Adele", "Hello Again", "25", "4:55"),
            song("concert", "Adele", "Hello", "Live at Wembley", "4:55"),
            song("extended", "Adele", "Hello", "25", "6:54"),
            song("studio", "Adele", "Hello", "25", "4:56"),
            song("tie", "Adele", "Hello", "Best Of", "4:56")
        ]));
        let best = target.best(&answer, SearchKind::Songs).unwrap();
        assert_eq!(best.video_id, "studio");
        assert_eq!(best.duration_secs, Some(296));
    }

    #[test]
    fn vevo_beats_a_live_topic_upload_even_with_a_video_intro() {
        let target = TrackMatch::new("The Weeknd", "Blinding Lights", 202);
        let answer = Answer::from(json!([
            video(
                "live",
                "The Weeknd - Topic",
                "Blinding Lights (Live)",
                "3:22"
            ),
            video(
                "lyrics",
                "Lyrics",
                "The Weeknd - Blinding Lights (Lyrics)",
                "3:22"
            ),
            video(
                "vevo",
                "TheWeekndVEVO",
                "The Weeknd - Blinding Lights (Official Video)",
                "4:23"
            )
        ]));
        assert_eq!(
            target.best(&answer, SearchKind::Videos).unwrap().video_id,
            "vevo"
        );
    }

    #[test]
    fn reject_live_only_results_for_studio_requests() {
        for title in [
            "Live: Alive",
            "Alive (AO VIVO)",
            "Alive [En vivo]",
            "Alive - Live at Wembley",
            "Alive (Unplugged)",
        ] {
            let answer = video("concert", "Pearl Jam - Topic", title, "5:41").into();
            assert!(
                TrackMatch::new("Pearl Jam", "Alive", 341)
                    .best(&answer, SearchKind::Videos)
                    .is_none(),
                "{title}"
            );
        }
        let answer = video("live", "Oasis", "Oasis - Live Forever (Live)", "4:36").into();
        assert!(
            TrackMatch::new("Oasis", "Live Forever", 276)
                .best(&answer, SearchKind::Videos)
                .is_none()
        );
    }

    #[test]
    fn explicit_live_and_remix_requests_are_preserved() {
        for version in ["Ao Vivo", "Live", "Remix"] {
            let requested = format!("Infiel ({version})");
            let answer = Answer::from(json!([
                song("studio", "Marília Mendonça", "Infiel", "Infiel", "3:22"),
                song(
                    "requested",
                    "MARÍLIA MENDONÇA",
                    &requested,
                    &requested,
                    "3:23"
                )
            ]));
            let target = TrackMatch::new("Marilia Mendonca", &requested, 202);
            assert_eq!(
                target.best(&answer, SearchKind::Songs).unwrap().video_id,
                "requested"
            );
        }
    }

    #[test]
    fn honors_verified_artist_and_rejects_unrequested_alternatives() {
        let target = TrackMatch::new("Adele", "Hello", 295);
        let mut artist = video(
            "official",
            "Adele",
            "Adele - Hello (Official Music Video)",
            "6:07",
        );
        artist["videoRenderer"]["ownerBadges"] = json!([
            {"metadataBadgeRenderer":{"style":"BADGE_STYLE_TYPE_VERIFIED_ARTIST"}}
        ]);
        let answer = Answer::from(json!([
            video("fan", "Fan Channel", "Adele - Hello (Lyrics)", "4:55"),
            video("remix", "AdeleVEVO", "Hello (Remix)", "4:55"),
            video("cover", "Adele - Topic", "Hello (Cover)", "4:55"),
            artist
        ]));
        assert_eq!(
            target.best(&answer, SearchKind::Videos).unwrap().video_id,
            "official"
        );
    }
}
