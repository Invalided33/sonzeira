//! Lyrics from LRCLIB, a free database that needs no account. Most songs
//! come with the moment each line is sung. For an episode of a podcast, what
//! its makers have written about it takes their place.

use crate::models::{Kind, SavedTrack};
use crate::youtube::{Innertube, normalize, phrase};
use anyhow::{Context, Result};
use reqwest::{RequestBuilder, Response, StatusCode, header};
use serde::Deserialize;
use std::path::Path;
use std::time::Duration;

const API: &str = "https://lrclib.net/api";
/// The service asks clients to name themselves and accepts a generic name.
const CLIENT: &str = "lyrics-client/1.0";

/// Lyrics timed for a recording of another length run out of step with this one.
const MAX_DRIFT: f64 = 3.0;

/// A shorter silence is only a breath between two lines.
const BREAK: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub start: Duration,
    /// Empty while nobody sings.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lyrics {
    /// In the order they are sung.
    Synced(Vec<Line>),
    /// The words alone. Empty lines separate the verses.
    Plain(Vec<String>),
    Instrumental,
}

impl Lyrics {
    /// Read LRC, with `[mm:ss.xx] words` on each line, or plain text.
    pub fn parse(text: &str) -> Self {
        let mut lines: Vec<_> = text.lines().filter_map(timed_line).collect();
        if lines.is_empty() {
            return Self::plain(text);
        }
        lines.sort_by_key(|line| line.start);
        let starts: Vec<_> = lines.iter().map(|line| line.start).collect();
        let mut next = starts.iter().skip(1);
        lines.retain(|line| {
            let next = next.next();
            !line.text.is_empty() || next.is_some_and(|next| *next - line.start >= BREAK)
        });
        Self::Synced(lines)
    }

    fn plain(text: &str) -> Self {
        let text = text.trim();
        if text.is_empty() {
            Self::Instrumental
        } else {
            Self::Plain(text.lines().map(|line| line.trim().to_owned()).collect())
        }
    }
}

/// The line being sung, or `None` before the first one.
pub fn line_at(lines: &[Line], position: Duration) -> Option<usize> {
    lines
        .partition_point(|line| line.start <= position)
        .checked_sub(1)
}

fn timed_line(line: &str) -> Option<Line> {
    let (stamp, text) = line.trim().strip_prefix('[')?.split_once(']')?;
    let (minutes, seconds) = stamp.split_once(':')?;
    let seconds = f64::from(minutes.parse::<u32>().ok()?) * 60.0 + seconds.parse::<f64>().ok()?;
    Some(Line {
        start: Duration::try_from_secs_f64(seconds).ok()?,
        text: text.trim().to_owned(),
    })
}

/// The lyrics of a song, or `None` if the service does not know it.
///
/// `track.duration` should be the length of the audio that plays. A downloaded
/// song keeps its lyrics in a file beside it, so they also show up offline.
pub async fn load(http: &reqwest::Client, track: &SavedTrack) -> Result<Option<Lyrics>> {
    let file = track
        .local_path
        .as_ref()
        .map(Path::new)
        .filter(|audio| audio.is_file())
        .map(|audio| audio.with_extension("lrc"));
    // Notes can have times in them as well, which stand for something else.
    let read = match track.kind {
        Kind::Episode => Lyrics::plain,
        Kind::Music | Kind::Video => Lyrics::parse,
    };
    if let Some(file) = &file
        && let Ok(text) = tokio::fs::read_to_string(file).await
    {
        return Ok(Some(read(&text)));
    }
    let text = match (track.kind, &track.youtube_id) {
        (Kind::Episode, Some(video)) => Innertube::new(http.clone()).about(video).await?,
        _ => fetch(http, track).await?,
    };
    let Some(text) = text else {
        return Ok(None);
    };
    if let Some(file) = &file
        && let Err(e) = tokio::fs::write(file, &text).await
    {
        log::warn!("keep lyrics in {}: {e}", file.display());
    }
    Ok(Some(read(&text)))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Record {
    track_name: String,
    artist_name: String,
    duration: Option<f64>,
    instrumental: bool,
    plain_lyrics: Option<String>,
    synced_lyrics: Option<String>,
}

impl Record {
    /// LRC only if its times fit, otherwise the words alone.
    fn text(self, in_step: bool) -> Option<String> {
        self.synced_lyrics
            .filter(|_| in_step)
            .or(self.plain_lyrics)
            .filter(|text| !text.trim().is_empty())
            .or_else(|| self.instrumental.then(String::new))
    }
}

async fn fetch(http: &reqwest::Client, track: &SavedTrack) -> Result<Option<String>> {
    let duration = track.duration.to_string();
    // Matches the names as a whole and the length to within two seconds.
    let mut query = vec![
        ("track_name", track.title.as_str()),
        ("artist_name", track.artist.as_str()),
        ("duration", duration.as_str()),
    ];
    if !track.album.is_empty() {
        query.push(("album_name", track.album.as_str()));
    }
    let exact: Option<Record> = get(http, "get", &query).await?;
    if let Some(record) = &exact
        && (record.instrumental || record.synced_lyrics.is_some())
    {
        return Ok(exact.and_then(|record| record.text(true)));
    }
    // YouTube adds credits to its titles and joins several artists into one
    // name. Look for the song under its bare title and first artist.
    let (title, artist) = (
        bare_title(&track.title, &track.artist),
        first(&track.artist),
    );
    let query = [("track_name", title.as_str()), ("artist_name", &artist)];
    let mut records: Vec<Record> = get(http, "search", &query).await?.unwrap_or_default();
    records.extend(exact);
    Ok(pick(records, track))
}

async fn get<T: serde::de::DeserializeOwned>(
    http: &reqwest::Client,
    endpoint: &str,
    query: &[(&str, &str)],
) -> Result<Option<T>> {
    let request = http
        .get(format!("{API}/{endpoint}"))
        .header(header::USER_AGENT, CLIENT)
        .query(query)
        .timeout(Duration::from_secs(12));
    let response = send(request).await.context("request lyrics")?;
    // The service also rejects what it cannot look up, like a length of zero.
    if matches!(
        response.status(),
        StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST
    ) {
        return Ok(None);
    }
    let record = response.error_for_status().context("lyrics service")?;
    Ok(Some(record.json().await.context("decode lyrics")?))
}

/// The service limits how often an address may ask, and a mobile network puts
/// many people behind the same one. Wait for the next turn, but only once.
async fn send(request: RequestBuilder) -> Result<Response> {
    let again = request.try_clone();
    let response = request.send().await?;
    let Some(again) = again.filter(|_| response.status() == StatusCode::TOO_MANY_REQUESTS) else {
        return Ok(response);
    };
    let wait = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|seconds| seconds.to_str().ok()?.parse().ok())
        .unwrap_or(2);
    tokio::time::sleep(Duration::from_secs(wait.min(10))).await;
    Ok(again.send().await?)
}

/// Prefer lyrics that keep in step with the audio, then the closest title.
fn pick(records: Vec<Record>, track: &SavedTrack) -> Option<String> {
    let title = normalize(&track.title);
    let artist = first(&track.artist);
    let bare = bare_title(&track.title, &track.artist);
    records
        .into_iter()
        .filter(|r| {
            phrase(&normalize(&r.artist_name), &artist)
                && bare_title(&r.track_name, &r.artist_name) == bare
        })
        .filter_map(|r| {
            let drift = (r.duration? - f64::from(track.duration)).abs();
            let in_step = drift <= MAX_DRIFT;
            let rank = (
                !(in_step && r.synced_lyrics.is_some()),
                normalize(&r.track_name) != title,
                (drift * 100.0) as u32,
            );
            Some((rank, r.text(in_step)?))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, text)| text)
}

/// The first of several artists. A duo is found by the name of either.
fn first(artists: &str) -> String {
    let first = artists.split([',', '&', '/']).next().unwrap_or_default();
    let first = normalize(first);
    let end = [" e ", " and ", " feat ", " ft ", " x "]
        .iter()
        .filter_map(|joint| first.find(joint))
        .min();
    first[..end.unwrap_or(first.len())].to_owned()
}

/// The title without versions, credits and the artist, as in
/// "Artist - Title (Official Video) [feat. Guest]".
fn bare_title(title: &str, artist: &str) -> String {
    let mut depth = 0u32;
    let outside: String = title
        .chars()
        .filter(|c| match c {
            '(' | '[' => {
                depth += 1;
                false
            }
            ')' | ']' => {
                depth = depth.saturating_sub(1);
                false
            }
            _ => depth == 0,
        })
        .collect();
    let parts: Vec<_> = outside
        .to_lowercase()
        .replace('|', " - ")
        .replace(" part. ", " feat ")
        .split(" - ")
        .map(normalize)
        .filter(|part| !part.is_empty())
        .collect();
    let title = match parts.as_slice() {
        [] => normalize(title),
        [credit, title, ..] if credit.starts_with(&first(artist)) => title.clone(),
        [title, ..] => title.clone(),
    };
    let end = [" feat ", " ft "]
        .iter()
        .filter_map(|credit| title.find(credit))
        .min();
    title[..end.unwrap_or(title.len())].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::DzTrack;

    fn track(artist: &str, title: &str, duration: u32) -> SavedTrack {
        SavedTrack {
            title: title.into(),
            artist: artist.into(),
            duration,
            ..DzTrack::default().into()
        }
    }

    fn record(artist: &str, title: &str, duration: f64, synced: bool) -> Record {
        let words = format!("{title} {duration}");
        Record {
            track_name: title.into(),
            artist_name: artist.into(),
            duration: Some(duration),
            synced_lyrics: synced.then(|| format!("[00:01.00] {words}")),
            plain_lyrics: Some(words),
            ..Default::default()
        }
    }

    #[test]
    fn follows_the_song_and_marks_only_long_breaks() {
        let text = "[ar:Artist]\n[00:10.50] First\n[00:12.00] \n[00:13.00] Second\n\
                    [00:20.00]\n[01:02.03] Third\n[01:10.00] \n";
        let Lyrics::Synced(lines) = Lyrics::parse(text) else {
            panic!("expected timed lyrics");
        };
        let words: Vec<_> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(words, ["First", "Second", "", "Third"]);
        let at = |ms| line_at(&lines, Duration::from_millis(ms));
        assert_eq!(at(0), None);
        assert_eq!(at(10_499), None);
        assert_eq!(at(10_500), Some(0));
        assert_eq!(at(19_999), Some(1));
        assert_eq!(at(30_000), Some(2));
        assert_eq!(at(600_000), Some(3));
    }

    #[test]
    fn text_without_times_is_shown_as_it_is() {
        assert_eq!(
            Lyrics::parse("One\n\n Two [live]\n"),
            Lyrics::Plain(vec!["One".into(), "".into(), "Two [live]".into()])
        );
        assert_eq!(Lyrics::parse(" \n"), Lyrics::Instrumental);
    }

    #[test]
    fn finds_the_song_behind_credits_and_guests() {
        for (artist, title) in [
            ("The Kid LAROI e Justin Bieber", "STAY (Official Video)"),
            ("The Kid LAROI, Justin Bieber", "The Kid LAROI - Stay [HD]"),
            ("The Kid LAROI & Justin Bieber", "Stay feat. Justin Bieber"),
        ] {
            assert_eq!(first(artist), "the kid laroi");
            assert_eq!(bare_title(title, artist), "stay", "{title}");
        }
        assert_eq!(bare_title("(Intro)", "Artist"), "intro");
        assert_eq!(
            bare_title("Killer Queen - Remastered 2011", "Queen"),
            "killer queen"
        );
        let live = "Jorge & Mateus, @Convidado - Seu Astral | Ao Vivo Em Goiânia";
        assert_eq!(bare_title(live, "Jorge & Mateus"), "seu astral");
        let guest = "Amor a Três Part. Belo | DVD Londres Ao Vivo";
        assert_eq!(bare_title(guest, "Príncipe"), "amor a tres");
        assert_eq!(bare_title("Money, Part 2", "Artist"), "money part 2");
        assert_eq!(first("Jorge & Mateus"), "jorge");
        assert_eq!(first("Danilo e Davi"), "danilo");
    }

    #[test]
    fn times_are_only_used_for_a_recording_of_the_same_length() {
        let records = || {
            vec![
                record("Someone Else", "Stay", 141.0, true),
                record("The Kid LAROI", "Stay With Me", 141.0, true),
                record("The Kid LAROI, Justin Bieber", "Stay (Remix)", 142.0, true),
                record("The Kid LAROI & Justin Bieber", "STAY", 143.0, true),
                record("The Kid LAROI", "Stay", 141.0, false),
            ]
        };
        let song = |duration| track("The Kid LAROI e Justin Bieber", "STAY", duration);
        // The title decides between two versions that both fit.
        assert_eq!(pick(records(), &song(141)).unwrap(), "[00:01.00] STAY 143");
        // Another cut of the song has the words, but not the times.
        assert_eq!(pick(records(), &song(180)).unwrap(), "STAY 143");
        assert_eq!(pick(records(), &track("Loi", "Stay", 141)), None);
        let instrumental = Record {
            plain_lyrics: None,
            instrumental: true,
            ..record("Artist", "Song", 60.0, false)
        };
        let found = pick(vec![instrumental], &track("Artist", "Song", 60)).unwrap();
        assert_eq!(Lyrics::parse(&found), Lyrics::Instrumental);
    }

    #[tokio::test]
    async fn waits_when_the_service_is_busy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let answers = tokio::spawn(async move {
            for status in ["429 Too Many Requests\r\nretry-after: 0", "200 OK"] {
                let (mut client, _) = server.accept().await.unwrap();
                assert_ne!(client.read(&mut [0; 1024]).await.unwrap(), 0);
                let answer =
                    format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                client.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        let http = crate::http::client().unwrap();
        assert_eq!(send(http.get(url)).await.unwrap().status(), StatusCode::OK);
        answers.await.unwrap();
    }

    #[tokio::test]
    async fn a_downloaded_song_reads_the_lyrics_beside_it() {
        let dir = std::env::temp_dir().join(format!("esound-lyrics-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let audio = dir.join("7.webm");
        std::fs::write(&audio, "audio").unwrap();
        std::fs::write(audio.with_extension("lrc"), "[00:01.00] Offline").unwrap();
        let mut song = track("Artist", "Song", 60);
        song.local_path = Some(audio.to_string_lossy().into_owned());
        // No request may leave: this proxy refuses every connection.
        let http = crate::http::builder()
            .unwrap()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:9").unwrap())
            .build()
            .unwrap();
        let found = load(&http, &song).await;
        // Without the song, its lyrics are looked up like any other.
        std::fs::remove_file(&audio).unwrap();
        let deleted = load(&http, &song).await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(deleted.is_err());
        assert_eq!(
            found.unwrap(),
            Some(Lyrics::Synced(vec![Line {
                start: Duration::from_secs(1),
                text: "Offline".into()
            }]))
        );
    }
}
