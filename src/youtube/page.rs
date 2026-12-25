//! Reads the pages of YouTube Music and the lists of its searches.
//!
//! The service sends shelves of entries. Each one says what it is, who made it
//! and where it leads, with links that are the same in every language. All of
//! this goes by its word, and nothing by the look of a title or the length of a
//! recording. What the app has no use for is left out.

use super::{artwork, parse_length, text_of, valid_video_id};
use crate::models::*;
use serde_json::Value;
use std::sync::Arc;

/// How YouTube Music marks a released song, a music video, and what else the
/// artist or label published, such as a whole concert. Other videos are uploads
/// by anybody, including lessons, reactions and karaoke.
const MUSIC_TYPES: [&str; 3] = [
    "MUSIC_VIDEO_TYPE_ATV",
    "MUSIC_VIDEO_TYPE_OMV",
    "MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC",
];

/// The page of an episode has the id of its video in its own. Now and then, a
/// search says nothing more than this about it.
fn episode_page(endpoint: &Value) -> Option<&str> {
    let id = endpoint.pointer("/browseEndpoint/browseId")?;
    id.as_str()?.strip_prefix("MPED")
}

/// What a tap on something plays or opens, as far as that tells what it is.
pub(super) fn kind(endpoint: Option<&Value>) -> Option<Kind> {
    let endpoint = endpoint?;
    let video = endpoint.pointer(concat!(
        "/watchEndpoint/watchEndpointMusicSupportedConfigs/",
        "watchEndpointMusicConfig/musicVideoType"
    ));
    match video.and_then(Value::as_str) {
        Some("MUSIC_VIDEO_TYPE_PODCAST_EPISODE") => Some(Kind::Episode),
        Some(kind) if MUSIC_TYPES.contains(&kind) => Some(Kind::Music),
        Some(_) => Some(Kind::Video),
        None => episode_page(endpoint).map(|_| Kind::Episode),
    }
}

fn page_type(endpoint: &Value) -> Option<&str> {
    let kind = endpoint.pointer(concat!(
        "/browseEndpoint/browseEndpointContextSupportedConfigs/",
        "browseEndpointContextMusicConfig/pageType"
    ));
    kind?.as_str()
}

fn page_link(endpoint: Option<&Value>, name: &str) -> Option<PageLink> {
    let endpoint = endpoint?;
    let page = endpoint.get("browseEndpoint")?;
    // The app has its own one for what it plays.
    if episode_page(endpoint).is_some() {
        return None;
    }
    let kind = match page_type(endpoint) {
        Some("MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_AUDIOBOOK_ARTIST") => PageKind::Artist,
        Some("MUSIC_PAGE_TYPE_USER_CHANNEL") => PageKind::Channel,
        Some("MUSIC_PAGE_TYPE_ALBUM" | "MUSIC_PAGE_TYPE_AUDIOBOOK") => PageKind::Album,
        Some("MUSIC_PAGE_TYPE_PLAYLIST") => PageKind::Playlist,
        Some("MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE") => PageKind::Podcast,
        _ => PageKind::List,
    };
    let field = |name| page.get(name).and_then(Value::as_str);
    Some(PageLink {
        kind,
        name: name.to_owned(),
        id: field("browseId")?.to_owned(),
        params: field("params").unwrap_or_default().to_owned(),
    })
}

fn list<'a>(value: &'a Value, path: &str) -> &'a [Value] {
    let list = value.pointer(path).and_then(Value::as_array);
    list.map_or(&[], Vec::as_slice)
}

fn text(value: &Value, path: &str) -> String {
    let text = value.pointer(path).and_then(text_of);
    text.unwrap_or_default().trim().to_owned()
}

/// Something that is said in a line, and the pages that it names.
pub(super) struct Part {
    pub text: String,
    pub pages: Vec<PageLink>,
}

/// What a line says. The service puts a dot between one thing and the next.
pub(super) fn parts(line: &[Value]) -> Vec<Part> {
    fn text(run: &Value) -> &str {
        run.get("text").and_then(Value::as_str).unwrap_or_default()
    }
    let part = |runs: &[Value]| Part {
        text: runs.iter().map(text).collect::<String>().trim().to_owned(),
        pages: runs
            .iter()
            .filter_map(|run| page_link(run.get("navigationEndpoint"), text(run)))
            .collect(),
    };
    line.split(|run| text(run) == " • ")
        .map(part)
        .filter(|part| !part.text.is_empty())
        .collect()
}

/// The recording that an entry plays. Below its title are `lines`, and the
/// first thing in the first of them is who made it. An episode does not go by
/// the place, but says which podcast it is from.
fn track(
    video: &str,
    title: String,
    kind: Kind,
    lines: Vec<Vec<Part>>,
    common: &SavedTrack,
) -> Option<SavedTrack> {
    if !valid_video_id(video) || title.is_empty() {
        return None;
    }
    let mut track = SavedTrack {
        id: video_key(video),
        youtube_id: Some(video.to_owned()),
        title,
        kind,
        ..Default::default()
    };
    let mut notes = Vec::new();
    for (i, part) in lines.into_iter().enumerate().flat_map(|(line, parts)| {
        let parts = parts.into_iter().enumerate();
        parts.map(move |(i, part)| ((line, i), part))
    }) {
        let names = |kind| part.pages.iter().any(|page| page.kind == kind);
        if names(PageKind::Album) {
            track.album = part.text;
        } else if names(PageKind::Podcast) || (i == (0, 0) && kind != Kind::Episode) {
            track.artist = part.text;
        } else {
            notes.push(part.text);
        }
        track.pages.extend(part.pages);
    }
    track.note = notes.join(DOT);
    complete(&mut track, common);
    Some(track)
}

/// Add what the page says once for all of its tracks.
fn complete(track: &mut SavedTrack, common: &SavedTrack) {
    if track.artist.is_empty() {
        track.artist.clone_from(&common.artist);
    }
    if track.album.is_empty() {
        track.album.clone_from(&common.album);
    }
    if track.cover.is_none() {
        track.cover.clone_from(&common.cover);
    }
    for page in &common.pages {
        if track.pages.iter().all(|own| own.kind != page.kind) {
            track.pages.push(page.clone());
        }
    }
}

fn picture(entry: &Value, field: &str) -> Option<String> {
    artwork(entry.pointer(&format!(
        "/{field}/musicThumbnailRenderer/thumbnail/thumbnails"
    ))?)
}

fn is_round(entry: &Value, field: &str) -> bool {
    let crop = entry.pointer(&format!("/{field}/musicThumbnailRenderer/thumbnailCrop"));
    crop.and_then(Value::as_str) == Some("MUSIC_THUMBNAIL_CROP_CIRCLE")
}

fn is_explicit(badges: Option<&Value>) -> bool {
    let badges = badges.and_then(Value::as_array);
    badges.into_iter().flatten().any(|badge| {
        let icon = badge.pointer("/musicInlineBadgeRenderer/icon/iconType");
        icon.and_then(Value::as_str) == Some("MUSIC_EXPLICIT_BADGE")
    })
}

/// A line of a list: a song, an episode, or a page that a search has found.
fn row(row: &Value, common: &SavedTrack) -> Option<Item> {
    let policy = row.get("musicItemRendererDisplayPolicy");
    if policy.and_then(Value::as_str) == Some("MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT") {
        return None;
    }
    let column = "/musicResponsiveListItemFlexColumnRenderer/text";
    let columns = list(row, "/flexColumns").iter();
    let mut columns = columns.map(|value| list(value, &format!("{column}/runs")));
    let title = columns.next()?;
    let lines: Vec<_> = columns.map(parts).collect();
    let name = text(row, &format!("/flexColumns/0{column}"));
    let cover = picture(row, "thumbnail");
    let whole = row.get("navigationEndpoint");
    let tap = title.first().and_then(|run| run.get("navigationEndpoint"));
    let tap = tap.or(whole);
    let video = row
        .pointer("/playlistItemData/videoId")
        .or_else(|| tap?.pointer("/watchEndpoint/videoId"));
    let video = video.and_then(Value::as_str);
    let Some(video) = video.or_else(|| episode_page(tap?)) else {
        let link = page_link(whole, &name)?;
        let shape = if is_round(row, "thumbnail") {
            Shape::Round
        } else {
            Shape::Square
        };
        return Some(Item::Card(Card {
            title: name,
            subtitle: said(lines.into_iter().flatten()),
            cover,
            shape,
            link: Link::Page(link),
        }));
    };
    let length = "/fixedColumns/0/musicResponsiveListItemFixedColumnRenderer/text";
    let kind = kind(tap).unwrap_or(Kind::Video);
    let mut track = track(video, name, kind, lines, common)?;
    track.duration = parse_length(&text(row, length)).unwrap_or_default();
    track.explicit = is_explicit(row.get("badges"));
    track.cover = cover.or(track.cover);
    Some(Item::Track(Arc::new(track), Shape::Square))
}

fn said(parts: impl Iterator<Item = Part>) -> String {
    parts.map(|part| part.text).collect::<Vec<_>>().join(DOT)
}

/// A picture with a title: an album, an artist, a podcast or a video.
fn card(card: &Value, common: &SavedTrack) -> Option<Item> {
    let tap = card.get("navigationEndpoint")?;
    let title = text(card, "/title");
    let line = parts(list(card, "/subtitle/runs"));
    let cover = picture(card, "thumbnailRenderer");
    let ratio = card.get("aspectRatio").and_then(Value::as_str);
    let shape = if is_round(card, "thumbnailRenderer") {
        Shape::Round
    } else if ratio == Some("MUSIC_TWO_ROW_ITEM_THUMBNAIL_ASPECT_RATIO_RECTANGLE_16_9") {
        Shape::Wide
    } else {
        Shape::Square
    };
    if let Some(video) = tap.pointer("/watchEndpoint/videoId") {
        let kind = kind(Some(tap)).unwrap_or(Kind::Video);
        let mut track = track(video.as_str()?, title, kind, vec![line], common)?;
        track.explicit = is_explicit(card.get("subtitleBadges"));
        track.cover = cover.or(track.cover);
        return Some(Item::Track(Arc::new(track), shape));
    }
    Some(Item::Card(Card {
        link: Link::Page(page_link(Some(tap), &title)?),
        title,
        subtitle: said(line.into_iter()),
        cover,
        shape,
    }))
}

/// An episode with all that is said about it. How long it is comes in words,
/// "1 h 7 min", and goes first because the line may not fit.
fn episode(row: &Value, common: &SavedTrack) -> Option<Item> {
    let tap = row.get("onTap");
    let video = tap?.pointer("/watchEndpoint/videoId")?.as_str()?;
    let length = "/playbackProgress/musicPlaybackProgressRenderer/durationText/runs";
    let lines = ["/secondTitle/runs", length, "/subtitle/runs"];
    let lines = lines.map(|line| parts(list(row, line)));
    let kind = kind(tap).unwrap_or(Kind::Episode);
    let mut track = track(video, text(row, "/title"), kind, lines.into(), common)?;
    track.cover = picture(row, "thumbnail").or(track.cover);
    Some(Item::Track(Arc::new(track), Shape::Wide))
}

fn items(entries: &[Value], common: &SavedTrack) -> Vec<Item> {
    let item = |entry: &Value| {
        if let Some(value) = entry.get("musicResponsiveListItemRenderer") {
            row(value, common)
        } else if let Some(value) = entry.get("musicTwoRowItemRenderer") {
            card(value, common)
        } else {
            episode(entry.get("musicMultiRowListItemRenderer")?, common)
        }
    };
    entries.iter().filter_map(item).collect()
}

/// The entries of a list. Grids have another name for them.
fn entries(value: &Value) -> &[Value] {
    let entries = list(value, "/contents");
    if entries.is_empty() {
        list(value, "/items")
    } else {
        entries
    }
}

fn rest(value: &Value, entries: &[Value], service: &'static str) -> Option<Rest> {
    let own = value.pointer("/continuations/0/nextContinuationData/continuation");
    let last = entries.last().and_then(|entry| {
        let command = "/continuationItemRenderer/continuationEndpoint/continuationCommand/token";
        entry.pointer(command)
    });
    let token = own.or(last)?.as_str()?.into();
    Some(Rest { service, token })
}

/// The playlist that a shelf plays, if it is one.
fn playlist<'a>(value: &'a Value, entries: &'a [Value]) -> Option<&'a str> {
    let of_entry = |entry: &'a Value| {
        let tap = entry
            .pointer(concat!(
                "/musicResponsiveListItemRenderer/flexColumns/0/",
                "musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint"
            ))
            .or_else(|| entry.pointer("/musicTwoRowItemRenderer/navigationEndpoint"))
            .or_else(|| entry.pointer("/musicMultiRowListItemRenderer/onTap"));
        tap?.pointer("/watchEndpoint/playlistId")
    };
    let own = value.get("playlistId");
    own.or_else(|| entries.iter().find_map(of_entry))?.as_str()
}

fn shelf(section: &Value, common: &SavedTrack, service: &'static str) -> Option<Shelf> {
    let carousel = section.get("musicCarouselShelfRenderer");
    let grid = section.get("gridRenderer");
    let value = carousel
        .or(grid)
        .or_else(|| section.get("musicShelfRenderer"))
        .or_else(|| section.get("musicPlaylistShelfRenderer"))?;
    let entries = entries(value);
    let items = items(entries, common);
    if items.is_empty() {
        return None;
    }
    // Some shelves have the title in a header, whose name depends on the shelf.
    let header = value.get("header").and_then(Value::as_object);
    let header = header.and_then(|header| header.values().next());
    let head = header.unwrap_or(value);
    let title = text(head, "/title");
    let more = [
        head.pointer("/title/runs/0/navigationEndpoint"),
        head.pointer("/moreContentButton/buttonRenderer/navigationEndpoint"),
        value.get("bottomEndpoint"),
    ];
    let more = more.into_iter().find_map(|tap| page_link(tap, &title));
    let in_column = value.get("numItemsPerColumn").and_then(|number| {
        let text = number.as_str().and_then(|text| text.parse().ok());
        text.or_else(|| Some(number.as_u64()? as usize))
    });
    // A grid can also be one of lines, where there is a lot to say about each.
    let is_line = |entry: &Value| entry.get("musicMultiRowListItemRenderer").is_some();
    let layout = match (carousel, in_column) {
        (Some(_), Some(rows)) if rows > 1 => Layout::Columns(rows),
        (Some(_), _) => Layout::Sideways,
        (None, _) if grid.is_some() && !entries.iter().any(is_line) => Layout::Grid,
        (None, _) => Layout::Rows,
    };
    Some(Shelf {
        title,
        layout,
        items,
        more,
        rest: rest(value, entries, service),
        follow: playlist(value, entries).map_or(Follow::Radio, |id| Follow::List(id.into())),
    })
}

fn shelves(sections: &[Value], common: &SavedTrack, service: &'static str) -> Vec<Shelf> {
    let shelves = sections.iter().flat_map(|section| {
        // Some come in a box of their own.
        let inner = list(section, "/itemSectionRenderer/contents").iter();
        inner.chain([section])
    });
    shelves
        .filter_map(|section| shelf(section, common, service))
        .collect()
}

/// What a page says about itself.
fn head(answer: &Value, link: &PageLink) -> Page {
    let mut page = Page::default();
    let icon = "/microformat/microformatDataRenderer/thumbnail/thumbnails";
    page.icon = answer.pointer(icon).and_then(artwork);
    if let Some(header) = answer.pointer(concat!(
        "/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/",
        "sectionListRenderer/contents/0/musicResponsiveHeaderRenderer"
    )) {
        page.title = text(header, "/title");
        let lines = ["/subtitle/runs", "/secondSubtitle/runs"];
        page.subtitle = said(lines.iter().flat_map(|line| parts(list(header, line))));
        page.about = text(
            header,
            "/description/musicDescriptionShelfRenderer/description",
        );
        page.picture = picture(header, "thumbnail").map(|picture| (picture, Shape::Square));
        for run in list(header, "/straplineTextOne/runs") {
            let name = run.get("text").and_then(Value::as_str).unwrap_or_default();
            let link = page_link(run.get("navigationEndpoint"), name);
            page.by.push((name.to_owned(), link.map(Link::Page)));
        }
        return page;
    }
    let header = |name| answer.get("header")?.get(name);
    let Some(header) = header("musicImmersiveHeaderRenderer")
        .or_else(|| header("musicVisualHeaderRenderer"))
        .or_else(|| header("musicHeaderRenderer"))
    else {
        page.title.clone_from(&link.name);
        return page;
    };
    page.title = text(header, "/title");
    page.about = text(header, "/description");
    page.subtitle = text(header, "/monthlyListenerCount");
    if page.subtitle.is_empty() {
        let count = "/subscriptionButton/subscribeButtonRenderer/longSubscriberCountText";
        page.subtitle = text(header, count);
    }
    let banner = picture(header, "thumbnail").map(|picture| (picture, Shape::Wide));
    let round = || Some((picture(header, "foregroundThumbnail")?, Shape::Round));
    page.picture = banner.or_else(round);
    page
}

/// What the rows of a page leave out, because the page says it already.
fn common(page: &Page, own: &PageLink) -> SavedTrack {
    let cover = page.picture.as_ref().map(|(picture, _)| picture);
    match own.kind {
        PageKind::Album => {
            let by = page.by.iter().filter_map(|(_, link)| match link {
                Some(Link::Page(link)) => Some(link),
                _ => None,
            });
            SavedTrack {
                artist: page.by.iter().map(|(name, _)| name.as_str()).collect(),
                album: page.title.clone(),
                cover: cover.cloned(),
                pages: by.chain([own]).cloned().collect(),
                ..Default::default()
            }
        }
        PageKind::Podcast | PageKind::Channel => SavedTrack {
            artist: page.title.clone(),
            cover: page.icon.as_ref().or(cover).cloned(),
            pages: vec![own.clone()],
            ..Default::default()
        },
        _ => SavedTrack::default(),
    }
}

/// A whole page. Fails only if there is nothing on it.
pub(super) fn page(answer: &Value, link: &PageLink) -> Option<Page> {
    let mut page = head(answer, link);
    // It goes by the name that it has given itself.
    let own = PageLink {
        kind: link.kind,
        name: page.title.clone(),
        id: link.id.clone(),
        params: link.params.clone(),
    };
    page.common = common(&page, &own).into();
    let single = concat!(
        "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/",
        "sectionListRenderer/contents"
    );
    let double = concat!(
        "/contents/twoColumnBrowseResultsRenderer/secondaryContents/",
        "sectionListRenderer/contents"
    );
    for sections in [single, double].map(|path| list(answer, path)) {
        let shelves = shelves(sections, &page.common, "browse");
        page.shelves.extend(shelves);
        if page.about.is_empty() {
            let about = sections.iter().find_map(|section| {
                let about = section.get("musicDescriptionShelfRenderer")?;
                Some(text(about, "/description"))
            });
            page.about = about.unwrap_or_default();
        }
    }
    // The entries of a podcast do not name its playlist, and that one often has
    // another order than the page.
    if link.kind == PageKind::Podcast
        && let Some(shelf) = page.shelves.first_mut()
    {
        let common = Arc::clone(&page.common);
        let rest = shelf.rest.clone();
        shelf.follow = rest.map_or(Follow::Nothing, |rest| Follow::Page { rest, common });
    }
    page.link = Some(own);
    let empty = page.shelves.is_empty() && page.about.is_empty();
    (!empty).then_some(page)
}

/// The lists that a search has found.
pub(super) fn found(answer: &Value) -> Vec<Shelf> {
    let sections = concat!(
        "/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/",
        "sectionListRenderer/contents"
    );
    shelves(list(answer, sections), &SavedTrack::default(), "search")
}

/// More entries of a list, and where it goes on after them.
pub(super) fn more(
    answer: &Value,
    common: &SavedTrack,
    service: &'static str,
) -> (Vec<Item>, Option<Rest>) {
    let added = list(
        answer,
        "/onResponseReceivedActions/0/appendContinuationItemsAction/continuationItems",
    );
    let named = answer
        .get("continuationContents")
        .and_then(Value::as_object);
    let value = named.and_then(|lists| lists.values().next());
    let value = value.unwrap_or(&Value::Null);
    let entries = if added.is_empty() {
        entries(value)
    } else {
        added
    };
    (items(entries, common), rest(value, entries, service))
}

/// What the page of an episode says about it.
pub(super) fn about(answer: &Value) -> Option<String> {
    let link = PageLink {
        kind: PageKind::List,
        name: String::new(),
        id: String::new(),
        params: String::new(),
    };
    Some(page(answer, &link)?.about).filter(|about| !about.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn opens(page: &str, id: &str) -> Value {
        let context = json!({"browseEndpointContextMusicConfig": {
            "pageType": format!("MUSIC_PAGE_TYPE_{page}")
        }});
        json!({"browseEndpoint": {
            "browseId": id, "browseEndpointContextSupportedConfigs": context
        }})
    }

    fn plays(video: &str, kind: &str, list: Option<&str>) -> Value {
        let config = json!({"watchEndpointMusicConfig": {
            "musicVideoType": format!("MUSIC_VIDEO_TYPE_{kind}")
        }});
        let mut endpoint = json!({
            "videoId": video, "watchEndpointMusicSupportedConfigs": config
        });
        if let Some(list) = list {
            endpoint["playlistId"] = list.into();
        }
        json!({ "watchEndpoint": endpoint })
    }

    /// A line of texts, some of which lead somewhere.
    fn line(texts: &[(&str, Value)]) -> Value {
        let run = |(text, tap): &(&str, Value)| match tap {
            Value::Null => json!({ "text": text }),
            tap => json!({"text": text, "navigationEndpoint": tap}),
        };
        json!({"runs": texts.iter().map(run).collect::<Vec<_>>()})
    }

    fn says(text: &str) -> Value {
        line(&[(text, Value::Null)])
    }

    fn image(name: &str) -> Value {
        let url = format!("https://yt3.googleusercontent.com/{name}=w226-h226-l90-rj");
        let images = json!([{"url": url, "width": 226, "height": 226}]);
        json!({"musicThumbnailRenderer": {"thumbnail": {"thumbnails": images}}})
    }

    fn picture_of(name: &str) -> Option<String> {
        artwork(image(name).pointer("/musicThumbnailRenderer/thumbnail/thumbnails")?)
    }

    fn row(columns: &[Value], length: Option<&str>) -> Value {
        let column = |name: &str, text: &Value| json!({ name: { "text": text } });
        let flex = "musicResponsiveListItemFlexColumnRenderer";
        let fixed = "musicResponsiveListItemFixedColumnRenderer";
        let lengths = length.map(|length| column(fixed, &says(length)));
        json!({"musicResponsiveListItemRenderer": {
            "flexColumns": columns.iter().map(|text| column(flex, text)).collect::<Vec<_>>(),
            "fixedColumns": lengths.into_iter().collect::<Vec<_>>(),
        }})
    }

    fn card(title: &str, subtitle: &[(&str, Value)], tap: Value) -> Value {
        json!({"musicTwoRowItemRenderer": {
            "title": says(title), "subtitle": line(subtitle), "navigationEndpoint": tap,
            "thumbnailRenderer": image(title)
        }})
    }

    fn shelves_of(sections: Vec<Value>) -> Value {
        json!({"tabs": [{"tabRenderer": {"content": {
            "sectionListRenderer": {"contents": sections}
        }}}]})
    }

    fn link(kind: PageKind, name: &str, id: &str) -> PageLink {
        PageLink {
            kind,
            name: name.into(),
            id: id.into(),
            params: String::new(),
        }
    }

    const DOTS: (&str, Value) = (" • ", Value::Null);

    #[test]
    fn an_artist_has_songs_albums_and_videos() {
        let artist = || opens("ARTIST", "UCband");
        let mut gone = row(&[says("Fora do ar"), says("Banda")], None);
        gone["musicResponsiveListItemRenderer"]["musicItemRendererDisplayPolicy"] =
            "MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT".into();
        let songs = json!({
            "title": says("Top músicas"),
            "contents": [
                row(
                    &[
                        line(&[("Tempo", plays("song0000001", "ATV", Some("OLAKsongs")))]),
                        line(&[("Banda", artist())]),
                        says("Tocou 202 mi vezes"),
                        line(&[("Dois", opens("ALBUM", "MPREdois"))]),
                    ],
                    None,
                ),
                gone,
                {"aNewKindOfRenderer": {}},
            ],
            "bottomEndpoint": opens("PLAYLIST", "VLsongs"),
        });
        let mut still = card(
            "Ao vivo",
            &[
                ("Banda", artist()),
                DOTS,
                ("26 mi de visualizações", Value::Null),
            ],
            plays("video000001", "OMV", None),
        );
        still["musicTwoRowItemRenderer"]["aspectRatio"] =
            "MUSIC_TWO_ROW_ITEM_THUMBNAIL_ASPECT_RATIO_RECTANGLE_16_9".into();
        let mut fan = card("Outra banda", &[], opens("ARTIST", "UCother"));
        fan["musicTwoRowItemRenderer"]["thumbnailRenderer"]["musicThumbnailRenderer"]["thumbnailCrop"] =
            "MUSIC_THUMBNAIL_CROP_CIRCLE".into();
        let album = card("Dois", &[("1986", Value::Null)], opens("ALBUM", "MPREdois"));
        let carousel = |title, contents| {
            json!({"musicCarouselShelfRenderer": {
                "header": {"musicCarouselShelfBasicHeaderRenderer": {"title": title}},
                "contents": contents,
            }})
        };
        let answer = json!({
            "header": {"musicImmersiveHeaderRenderer": {
                "title": says("Banda"),
                "monthlyListenerCount": says("8 mi ouvintes mensais"),
                "description": says("De Brasília."),
                "thumbnail": image("banner"),
            }},
            "contents": {"singleColumnBrowseResultsRenderer": shelves_of(vec![
                json!({"musicShelfRenderer": songs}),
                carousel(line(&[("Álbuns", opens("ARTIST_DISCOGRAPHY", "MPADband"))]), [album]),
                carousel(says("Vídeos"), [still]),
                carousel(says("Parecidos"), [fan]),
                // Nothing in there can be played or opened.
                carousel(says("Letras"), [json!({"musicNavigationButtonRenderer": {}})]),
            ])},
        });

        let asked = link(PageKind::Artist, "a banda", "UCband");
        let page = page(&answer, &asked).unwrap();
        assert_eq!((&*page.title, &*page.about), ("Banda", "De Brasília."));
        assert_eq!(page.subtitle, "8 mi ouvintes mensais");
        assert_eq!(page.picture, picture_of("banner").map(|p| (p, Shape::Wide)));
        assert_eq!(page.link, Some(link(PageKind::Artist, "Banda", "UCband")));
        let [songs, albums, videos, fans] = &page.shelves[..] else {
            panic!("{:?}", page.shelves);
        };
        let artist = link(PageKind::Artist, "Banda", "UCband");
        let album = link(PageKind::Album, "Dois", "MPREdois");
        let song = SavedTrack {
            id: video_key("song0000001"),
            youtube_id: Some("song0000001".into()),
            title: "Tempo".into(),
            artist: "Banda".into(),
            album: "Dois".into(),
            note: "Tocou 202 mi vezes".into(),
            pages: vec![artist, album.clone()],
            ..Default::default()
        };
        let songs_of_it = Follow::List("OLAKsongs".into());
        let expected = Shelf {
            more: Some(link(PageKind::Playlist, "Top músicas", "VLsongs")),
            ..Shelf::of_tracks("Top músicas", vec![song.into()], songs_of_it)
        };
        assert_eq!(*songs, expected);
        let card = Card {
            title: "Dois".into(),
            subtitle: "1986".into(),
            cover: picture_of("Dois"),
            shape: Shape::Square,
            link: Link::Page(album),
        };
        let expected = Shelf {
            more: Some(link(PageKind::List, "Álbuns", "MPADband")),
            follow: Follow::Radio,
            ..Shelf::of_cards("Álbuns", Layout::Sideways, vec![card])
        };
        assert_eq!(*albums, expected);
        let Item::Track(video, Shape::Wide) = &videos.items[0] else {
            panic!("{:?}", videos.items);
        };
        assert_eq!(video.note, "26 mi de visualizações");
        assert_eq!((&*video.artist, video.pages.len()), ("Banda", 1));
        assert_eq!(
            (videos.layout, &videos.follow),
            (Layout::Sideways, &Follow::Radio)
        );
        assert_eq!(fans.items[0].shape(), Shape::Round);
    }

    /// What two column pages have in common.
    fn columns(header: Value, sections: Vec<Value>) -> Value {
        let mut answer = shelves_of(vec![json!({ "musicResponsiveHeaderRenderer": header })]);
        answer["secondaryContents"] = json!({"sectionListRenderer": {"contents": sections}});
        json!({"contents": {"twoColumnBrowseResultsRenderer": answer}})
    }

    #[test]
    fn the_songs_of_an_album_only_say_what_is_different() {
        let title = |name, video| line(&[(name, plays(video, "ATV", Some("OLAKdois")))]);
        let guest = line(&[
            ("Banda", opens("ARTIST", "UCband")),
            (" e ", Value::Null),
            ("Convidada", opens("ARTIST", "UCguest")),
        ]);
        let songs = [
            row(&[title("Um", "song0000001"), json!({})], Some("4:59")),
            row(&[title("Dois", "song0000002"), guest], Some("1:00:01")),
        ];
        let header = json!({
            "title": says("Disco"),
            "subtitle": line(&[("Álbum", Value::Null), DOTS, ("1986", Value::Null)]),
            "secondSubtitle": line(&[("2 músicas", Value::Null)]),
            "straplineTextOne": line(&[("Banda", opens("ARTIST", "UCband"))]),
            "thumbnail": image("Disco"),
        });
        let sections = vec![json!({"musicShelfRenderer": {"contents": songs}})];
        let asked = link(PageKind::Album, "", "MPREdois");
        let page = page(&columns(header, sections), &asked).unwrap();
        assert_eq!(page.subtitle, "Álbum  ·  1986  ·  2 músicas");
        let artist = link(PageKind::Artist, "Banda", "UCband");
        assert_eq!(
            page.by,
            [("Banda".into(), Some(Link::Page(artist.clone())))]
        );
        let album = link(PageKind::Album, "Disco", "MPREdois");
        let guest = link(PageKind::Artist, "Convidada", "UCguest");
        let songs: Vec<_> = page.shelves[0].tracks().collect();
        assert_eq!((&*songs[0].artist, songs[0].duration), ("Banda", 299));
        assert_eq!(songs[0].pages, [artist.clone(), album.clone()]);
        assert_eq!(
            (&*songs[1].artist, songs[1].duration),
            ("Banda e Convidada", 3601)
        );
        assert_eq!(songs[1].pages, [artist, guest, album]);
        for song in songs {
            assert_eq!((&*song.album, &song.cover), ("Disco", &picture_of("Disco")));
        }
    }

    fn episode(title: &str, video: &str) -> Value {
        json!({"musicMultiRowListItemRenderer": {
            "title": says(title),
            "subtitle": line(&[("há 5 dias", Value::Null)]),
            "playbackProgress": {"musicPlaybackProgressRenderer": {
                "durationText": line(&[DOTS, ("1 h 7 min", Value::Null)])
            }},
            "onTap": plays(video, "PODCAST_EPISODE", None),
        }})
    }

    fn goes_on(token: &str) -> Value {
        json!({"continuationItemRenderer": {"continuationEndpoint": {
            "continuationCommand": {"token": token}
        }}})
    }

    #[test]
    fn a_podcast_plays_its_episodes_one_after_the_other() {
        let header = json!({
            "title": says("Conversa"),
            "straplineTextOne": line(&[("Canal", opens("USER_CHANNEL", "UCchannel"))]),
            "thumbnail": image("Conversa"),
            "description": {"musicDescriptionShelfRenderer": {"description": says("Toda semana.")}},
        });
        let contents = [episode("Primeiro", "episode0001"), goes_on("next page")];
        let show = |contents: &[Value]| {
            let sections = vec![json!({"musicShelfRenderer": {"contents": contents}})];
            let asked = link(PageKind::Podcast, "", "MPSPPLepisodes");
            page(&columns(header.clone(), sections), &asked).unwrap()
        };
        let page = show(&contents);
        assert_eq!(page.about, "Toda semana.");
        let list = &page.shelves[0];
        assert_eq!((list.layout, list.items.len()), (Layout::Rows, 1));
        let rest = list.rest.clone().unwrap();
        assert_eq!((rest.service, &*rest.token), ("browse", "next page"));
        let follow = Follow::Page {
            rest,
            common: Arc::clone(&page.common),
        };
        assert_eq!(list.follow, follow, "its playlist can have another order");
        assert_eq!(show(&contents[..1]).shelves[0].follow, Follow::Nothing);
        let first = list.tracks().next().unwrap();
        assert_eq!((first.kind, &*first.artist), (Kind::Episode, "Conversa"));
        assert_eq!(first.note, "1 h 7 min  ·  há 5 dias");
        assert_eq!(
            first.pages,
            [link(PageKind::Podcast, "Conversa", "MPSPPLepisodes")]
        );

        let actions = json!([{"appendContinuationItemsAction": {
            "continuationItems": [episode("Segundo", "episode0002"), goes_on("last page")]
        }}]);
        let answer = json!({ "onResponseReceivedActions": actions });
        let (items, rest) = more(&answer, &page.common, "browse");
        let Item::Track(second, _) = &items[0] else {
            panic!("{items:?}");
        };
        assert_eq!((&*second.title, &second.pages), ("Segundo", &first.pages));
        assert_eq!((items.len(), rest.unwrap().token), (1, "last page".into()));
        let (items, rest) = more(&json!({}), &page.common, "browse");
        assert!(items.is_empty() && rest.is_none());
    }

    #[test]
    fn a_search_lists_episodes_and_podcasts() {
        let found_in = |contents: Vec<Value>| {
            let shelf = json!({"musicShelfRenderer": {
                "title": says("Episódios"),
                "contents": contents,
                "continuations": [{"nextContinuationData": {"continuation": "more"}}],
            }});
            let mut answer = json!({"contents": {"tabbedSearchResultsRenderer": {}}});
            answer["contents"]["tabbedSearchResultsRenderer"] = shelves_of(vec![shelf]);
            found(&answer)
        };
        let show = || opens("PODCAST_SHOW_DETAIL_PAGE", "MPSPPLshow");
        let mut first = row(
            &[
                line(&[(
                    "Piloto",
                    opens("NON_MUSIC_AUDIO_TRACK_PAGE", "MPEDepisode0001"),
                )]),
                line(&[("11 de dez.", Value::Null), DOTS, ("Conversa", show())]),
            ],
            None,
        );
        let entry = &mut first["musicResponsiveListItemRenderer"];
        entry["playlistItemData"] = json!({"videoId": "episode0001"});
        let mut second = row(&[says("Conversa"), says("Canal")], None);
        second["musicResponsiveListItemRenderer"]["navigationEndpoint"] = show();
        // What little there is about one if a part of the service is down.
        let mut third = row(&[says("Final"), says("23 de dez. de 2026")], None);
        third["musicResponsiveListItemRenderer"]["navigationEndpoint"] =
            opens("SONG_INFO", "MPEDepisode0002");
        let shelves = found_in(vec![first, second, third]);
        let [
            Item::Track(track, _),
            Item::Card(card),
            Item::Track(last, _),
        ] = &shelves[0].items[..]
        else {
            panic!("{shelves:?}");
        };
        assert_eq!(
            (last.id, last.kind),
            (video_key("episode0002"), Kind::Episode)
        );
        // The date comes first here, and says nothing about who made it.
        assert_eq!((&*track.artist, &*track.note), ("Conversa", "11 de dez."));
        assert_eq!(track.kind, Kind::Episode);
        let show = link(PageKind::Podcast, "Conversa", "MPSPPLshow");
        assert_eq!(track.pages, std::slice::from_ref(&show));
        assert_eq!((&card.link, &*card.subtitle), (&Link::Page(show), "Canal"));
        assert_eq!(shelves[0].rest.as_ref().unwrap().service, "search");
        assert!(found_in(Vec::new()).is_empty());
    }

    #[test]
    fn the_service_says_what_a_recording_is() {
        for (name, expected) in [
            ("ATV", Kind::Music),
            ("OMV", Kind::Music),
            ("OFFICIAL_SOURCE_MUSIC", Kind::Music),
            ("UGC", Kind::Video),
            ("PODCAST_EPISODE", Kind::Episode),
            // One that did not exist when this was written.
            ("HOLOGRAM", Kind::Video),
        ] {
            let tap = plays("video000001", name, None);
            assert_eq!(kind(Some(&tap)), Some(expected), "{name}");
        }
        let page = opens("NON_MUSIC_AUDIO_TRACK_PAGE", "MPEDepisode0001");
        assert_eq!(kind(Some(&page)), Some(Kind::Episode));
        assert_eq!(kind(Some(&opens("ALBUM", "MPREdois"))), None);
    }

    #[test]
    fn an_episode_has_its_own_text() {
        let text = |text| {
            let section = json!({"musicDescriptionShelfRenderer": {"description": says(text)}});
            json!({"contents": {"singleColumnBrowseResultsRenderer": shelves_of(vec![section])}})
        };
        assert_eq!(
            about(&text(" Sobre\no episódio ")).unwrap(),
            "Sobre\no episódio"
        );
        assert_eq!(about(&text("")), None);
        assert_eq!(about(&json!({})), None);
    }
}
