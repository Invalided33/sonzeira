//! Reads the pages of YouTube Music and the lists of its searches.
//!
//! The service sends shelves of entries. Each one says what it is, who made it
//! and where it leads, with links that are the same in every language. All of
//! this goes by its word, and nothing by the look of a title or the length of a
//! recording. What the app has no use for is left out.

use super::{artwork, parse_length, valid_video_id};
use crate::answer::{Answer, At, List};
use crate::models::*;
use std::fmt;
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
fn episode_page(endpoint: At<'_>) -> Option<&str> {
    let id = endpoint.at("browseEndpoint/browseId")?;
    id.text()?.strip_prefix("MPED")
}

/// What a tap on something plays or opens, as far as that tells what it is.
pub(super) fn kind(endpoint: Option<At<'_>>) -> Option<Kind> {
    let endpoint = endpoint?;
    let video = endpoint.at(concat!(
        "watchEndpoint/watchEndpointMusicSupportedConfigs/",
        "watchEndpointMusicConfig/musicVideoType"
    ));
    match video.and_then(At::text) {
        Some("MUSIC_VIDEO_TYPE_PODCAST_EPISODE") => Some(Kind::Episode),
        Some(kind) if MUSIC_TYPES.contains(&kind) => Some(Kind::Music),
        Some(_) => Some(Kind::Video),
        None => episode_page(endpoint).map(|_| Kind::Episode),
    }
}

fn page_link(endpoint: Option<At<'_>>, name: impl Into<Text>) -> Option<PageLink> {
    let endpoint = endpoint?;
    let page = endpoint.get("browseEndpoint")?;
    // The app has its own one for what it plays.
    if episode_page(endpoint).is_some() {
        return None;
    }
    let kind = page.at(concat!(
        "browseEndpointContextSupportedConfigs/",
        "browseEndpointContextMusicConfig/pageType"
    ));
    let kind = match kind.and_then(At::text) {
        Some("MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_AUDIOBOOK_ARTIST") => PageKind::Artist,
        Some("MUSIC_PAGE_TYPE_USER_CHANNEL") => PageKind::Channel,
        Some("MUSIC_PAGE_TYPE_ALBUM" | "MUSIC_PAGE_TYPE_AUDIOBOOK") => PageKind::Album,
        Some("MUSIC_PAGE_TYPE_PLAYLIST") => PageKind::Playlist,
        Some("MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE") => PageKind::Podcast,
        _ => PageKind::List,
    };
    let field = |name| page.get(name).and_then(At::text);
    Some(PageLink {
        kind,
        name: name.into(),
        id: field("browseId")?.into(),
        params: field("params").unwrap_or_default().into(),
    })
}

/// One of the pieces that a text comes in.
fn piece(run: At<'_>) -> &str {
    let text = run.text().or_else(|| run.get("text")?.text());
    text.unwrap_or_default()
}

/// Something that the service says, piece by piece. Each one can lead to a page.
#[derive(Clone, Copy)]
pub(super) struct Part<'a>(pub List<'a>);

impl<'a> Part<'a> {
    pub fn of(text: At<'a>) -> Self {
        let simple = text.get("simpleText").map(At::alone);
        Self(simple.unwrap_or_else(|| text.list("runs")))
    }

    pub fn chars(self) -> impl Iterator<Item = char> {
        self.0.iter().flat_map(|run| piece(run).chars())
    }

    /// Without the space around it.
    pub fn text(self) -> Text {
        let mut runs = self.0.iter();
        match (runs.next(), runs.next()) {
            (Some(all), None) => piece(all).trim().into(),
            _ => compose(|line| self.add_to(line)),
        }
    }

    /// Continue a line with it.
    fn add_to(self, line: &mut String) {
        if !line.is_empty() {
            line.push_str(DOT);
        }
        let start = line.len();
        for run in self.0.iter() {
            let begins = line.len() == start;
            let text = piece(run);
            line.push_str(if begins { text.trim_start() } else { text });
        }
        line.truncate(start + line[start..].trim_end().len());
    }

    pub fn pages(self) -> impl Iterator<Item = PageLink> {
        let page = |run: At<'a>| page_link(run.get("navigationEndpoint"), piece(run));
        self.0.iter().filter_map(page)
    }
}

impl fmt::Display for Part<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|run| f.write_str(piece(run)))
    }
}

/// What a line says. The service puts a dot between one thing and the next.
pub(super) fn parts<'a>(line: List<'a>) -> impl Iterator<Item = Part<'a>> {
    let is_space = |run| piece(run).trim().is_empty();
    line.split(|run| piece(run) == " • ")
        .filter(move |runs| !runs.iter().all(is_space))
        .map(Part)
}

/// Several things in one line.
fn said<'a>(parts: impl Iterator<Item = Part<'a>>) -> Text {
    compose(|line| parts.for_each(|part| part.add_to(line)))
}

fn text(value: At<'_>, path: &str) -> Text {
    let text = value.at(path).map(|text| Part::of(text).text());
    text.unwrap_or_default()
}

/// Add those of a kind that is not among the pages so far.
fn complete<'a>(pages: &mut Vec<PageLink>, more: impl Iterator<Item = &'a PageLink>) {
    for page in more {
        if pages.iter().all(|own| own.kind != page.kind) {
            pages.push(page.clone());
        }
    }
}

/// The recording that an entry plays. Below its title are `lines`, and the
/// first thing in the first of them is who made it. An episode does not go by
/// the place, but says which podcast it is from. `common` is what the page says
/// once for all of its tracks.
fn track<'a>(
    video: &str,
    title: Text,
    kind: Kind,
    lines: impl Iterator<Item = List<'a>>,
    common: &SavedTrack,
) -> Option<SavedTrack> {
    if !valid_video_id(video) || title.is_empty() {
        return None;
    }
    let mut artist = common.artist.clone();
    let mut album = common.album.clone();
    let mut note = Text::default();
    let pages = share(|pages| {
        note = compose(|note| {
            for (line, runs) in lines.enumerate() {
                for (i, part) in parts(runs).enumerate() {
                    let known = pages.len();
                    pages.extend(part.pages());
                    let names = |kind| pages[known..].iter().any(|page| page.kind == kind);
                    let is_first = (line, i) == (0, 0);
                    if names(PageKind::Album) {
                        album = part.text();
                    } else if names(PageKind::Podcast) || (is_first && kind != Kind::Episode) {
                        artist = part.text();
                    } else {
                        part.add_to(note);
                    }
                }
            }
        });
        if !pages.is_empty() {
            complete(pages, common.pages.iter());
        }
    });
    Some(SavedTrack {
        id: video_key(video),
        youtube_id: Some(video.into()),
        title,
        artist,
        album,
        cover: common.cover.clone(),
        kind,
        pages: if pages.is_empty() {
            Arc::clone(&common.pages)
        } else {
            pages
        },
        note,
        ..Default::default()
    })
}

fn picture(entry: At<'_>, field: &str) -> Option<Text> {
    let picture = entry.get(field)?;
    artwork(picture.at("musicThumbnailRenderer/thumbnail/thumbnails")?)
}

fn is_round(entry: At<'_>, field: &str) -> bool {
    let picture = entry.get(field);
    let crop = picture.and_then(|picture| picture.at("musicThumbnailRenderer/thumbnailCrop"));
    crop.and_then(At::text) == Some("MUSIC_THUMBNAIL_CROP_CIRCLE")
}

fn is_explicit(badges: List<'_>) -> bool {
    badges.iter().any(|badge| {
        let icon = badge.at("musicInlineBadgeRenderer/icon/iconType");
        icon.and_then(At::text) == Some("MUSIC_EXPLICIT_BADGE")
    })
}

/// A line of a list: a song, an episode, or a page that a search has found.
fn row(row: At<'_>, common: &SavedTrack) -> Option<Item> {
    let policy = row.get("musicItemRendererDisplayPolicy");
    if policy.and_then(At::text) == Some("MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT") {
        return None;
    }
    let columns = row.list("flexColumns").iter();
    let mut lines =
        columns.map(|column| column.list("musicResponsiveListItemFlexColumnRenderer/text/runs"));
    let title = lines.next()?;
    let name = Part(title).text();
    let cover = picture(row, "thumbnail");
    let whole = row.get("navigationEndpoint");
    let tap = title.first().and_then(|run| run.get("navigationEndpoint"));
    let tap = tap.or(whole);
    let video = row
        .at("playlistItemData/videoId")
        .or_else(|| tap?.at("watchEndpoint/videoId"));
    let video = video.and_then(At::text);
    let Some(video) = video.or_else(|| episode_page(tap?)) else {
        let link = page_link(whole, name.clone())?;
        let shape = if is_round(row, "thumbnail") {
            Shape::Round
        } else {
            Shape::Square
        };
        return Some(Item::Card(Card {
            title: name,
            subtitle: said(lines.flat_map(parts)),
            cover,
            shape,
            link: Link::Page(link),
        }));
    };
    let length = "fixedColumns/0/musicResponsiveListItemFixedColumnRenderer/text";
    let kind = kind(tap).unwrap_or(Kind::Video);
    let mut track = track(video, name, kind, lines, common)?;
    track.duration = parse_length(&text(row, length)).unwrap_or_default();
    track.explicit = is_explicit(row.list("badges"));
    track.cover = cover.or(track.cover);
    Some(Item::Track(Arc::new(track), Shape::Square))
}

/// A picture with a title: an album, an artist, a podcast or a video.
fn card(card: At<'_>, common: &SavedTrack) -> Option<Item> {
    let tap = card.get("navigationEndpoint")?;
    let title = text(card, "title");
    let line = card.list("subtitle/runs");
    let cover = picture(card, "thumbnailRenderer");
    let ratio = card.get("aspectRatio").and_then(At::text);
    let shape = if is_round(card, "thumbnailRenderer") {
        Shape::Round
    } else if ratio == Some("MUSIC_TWO_ROW_ITEM_THUMBNAIL_ASPECT_RATIO_RECTANGLE_16_9") {
        Shape::Wide
    } else {
        Shape::Square
    };
    if let Some(video) = tap.at("watchEndpoint/videoId") {
        let kind = kind(Some(tap)).unwrap_or(Kind::Video);
        let mut track = track(video.text()?, title, kind, [line].into_iter(), common)?;
        track.explicit = is_explicit(card.list("subtitleBadges"));
        track.cover = cover.or(track.cover);
        return Some(Item::Track(Arc::new(track), shape));
    }
    Some(Item::Card(Card {
        link: Link::Page(page_link(Some(tap), title.clone())?),
        title,
        subtitle: said(parts(line)),
        cover,
        shape,
    }))
}

/// An episode with all that is said about it. How long it is comes in words,
/// "1 h 7 min", and goes first because the line may not fit.
fn episode(row: At<'_>, common: &SavedTrack) -> Option<Item> {
    let tap = row.get("onTap");
    let video = tap?.at("watchEndpoint/videoId")?.text()?;
    let length = "playbackProgress/musicPlaybackProgressRenderer/durationText/runs";
    let lines = ["secondTitle/runs", length, "subtitle/runs"].map(|line| row.list(line));
    let kind = kind(tap).unwrap_or(Kind::Episode);
    let mut track = track(video, text(row, "title"), kind, lines.into_iter(), common)?;
    track.cover = picture(row, "thumbnail").or(track.cover);
    Some(Item::Track(Arc::new(track), Shape::Wide))
}

fn items(entries: List<'_>, common: &SavedTrack) -> Vec<Item> {
    let item = |entry: At<'_>| {
        if let Some(value) = entry.get("musicResponsiveListItemRenderer") {
            row(value, common)
        } else if let Some(value) = entry.get("musicTwoRowItemRenderer") {
            card(value, common)
        } else {
            episode(entry.get("musicMultiRowListItemRenderer")?, common)
        }
    };
    let mut items = Vec::with_capacity(entries.iter().count());
    items.extend(entries.iter().filter_map(item));
    items
}

/// The entries of a list. Grids have another name for them.
fn entries(value: At<'_>) -> List<'_> {
    let entries = value.list("contents");
    if entries.is_empty() {
        value.list("items")
    } else {
        entries
    }
}

fn rest(value: Option<At<'_>>, entries: List<'_>, service: &'static str) -> Option<Rest> {
    let own = value.and_then(|value| value.at("continuations/0/nextContinuationData/continuation"));
    let last = entries.iter().last().and_then(|entry| {
        entry.at("continuationItemRenderer/continuationEndpoint/continuationCommand/token")
    });
    let token = own.or(last)?.text()?.into();
    Some(Rest { service, token })
}

/// The playlist that a shelf plays, if it is one.
fn playlist<'a>(value: At<'a>, entries: List<'a>) -> Option<&'a str> {
    let of_entry = |entry: At<'a>| {
        let tap = entry
            .at(concat!(
                "musicResponsiveListItemRenderer/flexColumns/0/",
                "musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint"
            ))
            .or_else(|| entry.at("musicTwoRowItemRenderer/navigationEndpoint"))
            .or_else(|| entry.at("musicMultiRowListItemRenderer/onTap"));
        tap?.at("watchEndpoint/playlistId")
    };
    let own = value.get("playlistId");
    own.or_else(|| entries.iter().find_map(of_entry))?.text()
}

fn shelf(section: At<'_>, common: &SavedTrack, service: &'static str) -> Option<Shelf> {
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
    let header = value
        .get("header")
        .and_then(|header| header.values().next());
    let head = header.unwrap_or(value);
    let title = text(head, "title");
    let more = [
        head.at("title/runs/0/navigationEndpoint"),
        head.at("moreContentButton/buttonRenderer/navigationEndpoint"),
        value.get("bottomEndpoint"),
    ];
    let more = more
        .into_iter()
        .find_map(|tap| page_link(tap, title.clone()));
    let in_column = value.get("numItemsPerColumn").and_then(|number| {
        let text = number.text().and_then(|text| text.parse().ok());
        text.or(number.number())
    });
    // A grid can also be one of lines, where there is a lot to say about each.
    let is_line = |entry: At<'_>| entry.get("musicMultiRowListItemRenderer").is_some();
    let layout = match (carousel, in_column) {
        (Some(_), Some(rows)) if rows > 1 => Layout::Columns(rows as usize),
        (Some(_), _) => Layout::Sideways,
        (None, _) if grid.is_some() && !entries.iter().any(is_line) => Layout::Grid,
        (None, _) => Layout::Rows,
    };
    Some(Shelf {
        title,
        layout,
        items,
        more,
        rest: rest(Some(value), entries, service),
        follow: playlist(value, entries).map_or(Follow::Radio, |id| Follow::List(id.into())),
    })
}

fn shelves<'a>(
    sections: List<'a>,
    common: &'a SavedTrack,
    service: &'static str,
) -> impl Iterator<Item = Shelf> {
    let shelves = sections.iter().flat_map(|section| {
        // Some come in a box of their own.
        let inner = section.list("itemSectionRenderer/contents");
        inner.iter().chain([section])
    });
    shelves.filter_map(move |section| shelf(section, common, service))
}

/// Where a page with two columns says what it is.
const COLUMN_HEAD: &str = concat!(
    "contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/",
    "sectionListRenderer/contents/0/musicResponsiveHeaderRenderer"
);

/// What it says about itself there.
const COLUMN_ABOUT: &str = "description/musicDescriptionShelfRenderer/description";

/// What a page says about itself.
fn head(answer: At<'_>, link: &PageLink) -> Page {
    let mut page = Page::default();
    let icon = "microformat/microformatDataRenderer/thumbnail/thumbnails";
    page.icon = answer.at(icon).and_then(artwork);
    if let Some(header) = answer.at(COLUMN_HEAD) {
        page.title = text(header, "title");
        let lines = ["subtitle/runs", "secondSubtitle/runs"].map(|line| header.list(line));
        page.subtitle = said(lines.into_iter().flat_map(parts));
        page.about = text(header, COLUMN_ABOUT);
        page.picture = picture(header, "thumbnail").map(|picture| (picture, Shape::Square));
        for run in header.list("straplineTextOne/runs").iter() {
            let name = Text::from(piece(run));
            let link = page_link(run.get("navigationEndpoint"), name.clone());
            page.by.push((name, link.map(Link::Page)));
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
    page.title = text(header, "title");
    page.about = text(header, "description");
    page.subtitle = text(header, "monthlyListenerCount");
    if page.subtitle.is_empty() {
        let count = "subscriptionButton/subscribeButtonRenderer/longSubscriberCountText";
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
                artist: match &page.by[..] {
                    [(name, _)] => name.clone(),
                    by => compose(|names| names.extend(by.iter().map(|(name, _)| &**name))),
                },
                album: page.title.clone(),
                cover: cover.cloned(),
                pages: share(|pages| complete(pages, by.chain([own]))),
                ..Default::default()
            }
        }
        PageKind::Podcast | PageKind::Channel => SavedTrack {
            artist: page.title.clone(),
            cover: page.icon.as_ref().or(cover).cloned(),
            pages: share(|pages| pages.push(own.clone())),
            ..Default::default()
        },
        _ => SavedTrack::default(),
    }
}

/// Where the shelves of a page are, which can have one column or two.
const SECTIONS: [&str; 2] = [
    concat!(
        "contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/",
        "sectionListRenderer/contents"
    ),
    concat!(
        "contents/twoColumnBrowseResultsRenderer/secondaryContents/",
        "sectionListRenderer/contents"
    ),
];

/// What a page has to say on a shelf of its own.
fn description(sections: List<'_>) -> Option<Part<'_>> {
    let mut sections = sections.iter();
    let shelf = sections.find_map(|section| section.get("musicDescriptionShelfRenderer"))?;
    shelf.get("description").map(Part::of)
}

/// A whole page. Fails only if there is nothing on it.
pub(super) fn page(answer: &Answer, link: &PageLink) -> Option<Page> {
    let answer = answer.root();
    let mut page = head(answer, link);
    // It goes by the name that it has given itself.
    let own = PageLink {
        name: page.title.clone(),
        ..link.clone()
    };
    let common = common(&page, &own);
    *Arc::make_mut(&mut page.common) = common;
    for sections in SECTIONS.map(|path| answer.list(path)) {
        let shelves = shelves(sections, &page.common, "browse");
        page.shelves.extend(shelves);
        if page.about.is_empty() {
            page.about = description(sections).map(Part::text).unwrap_or_default();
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
pub(super) fn found(answer: &Answer) -> Vec<Shelf> {
    let sections = answer.root().list(concat!(
        "contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/",
        "sectionListRenderer/contents"
    ));
    shelves(sections, &SavedTrack::default(), "search").collect()
}

/// More entries of a list, and where it goes on after them.
pub(super) fn more(
    answer: &Answer,
    common: &SavedTrack,
    service: &'static str,
) -> (Vec<Item>, Option<Rest>) {
    let answer = answer.root();
    let added =
        answer.list("onResponseReceivedActions/0/appendContinuationItemsAction/continuationItems");
    let named = answer.get("continuationContents");
    let named = named.and_then(|lists| lists.values().next());
    let entries = match named {
        Some(value) if added.is_empty() => entries(value),
        _ => added,
    };
    (items(entries, common), rest(named, entries, service))
}

/// What the page of an episode says about it.
pub(super) fn about(answer: &Answer) -> Option<String> {
    let answer = answer.root();
    let own = answer
        .at(COLUMN_HEAD)
        .and_then(|head| head.at(COLUMN_ABOUT));
    let on_shelves = SECTIONS.map(|path| description(answer.list(path)));
    let places = [own.map(Part::of)].into_iter().chain(on_shelves);
    let mut texts = places.flatten().map(|part| {
        let mut text = String::new();
        part.add_to(&mut text);
        text
    });
    texts.find(|about| !about.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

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

    fn picture_of(name: &str) -> Option<Text> {
        picture(
            Answer::from(json!({ "image": image(name) })).root(),
            "image",
        )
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
            params: Text::default(),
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
        let page = page(&answer.into(), &asked).unwrap();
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
            pages: [artist, album.clone()].into(),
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
    fn columns(header: Value, sections: Vec<Value>) -> Answer {
        let mut answer = shelves_of(vec![json!({ "musicResponsiveHeaderRenderer": header })]);
        answer["secondaryContents"] = json!({"sectionListRenderer": {"contents": sections}});
        json!({"contents": {"twoColumnBrowseResultsRenderer": answer}}).into()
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
        assert_eq!(*songs[0].pages, [artist.clone(), album.clone()]);
        assert!(Arc::ptr_eq(&songs[0].pages, &page.common.pages));
        assert_eq!(
            (&*songs[1].artist, songs[1].duration),
            ("Banda e Convidada", 3601)
        );
        assert_eq!(*songs[1].pages, [artist, guest, album]);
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
            *first.pages,
            [link(PageKind::Podcast, "Conversa", "MPSPPLepisodes")]
        );

        let actions = json!([{"appendContinuationItemsAction": {
            "continuationItems": [episode("Segundo", "episode0002"), goes_on("last page")]
        }}]);
        let answer = json!({ "onResponseReceivedActions": actions }).into();
        let (items, rest) = more(&answer, &page.common, "browse");
        let Item::Track(second, _) = &items[0] else {
            panic!("{items:?}");
        };
        assert_eq!((&*second.title, &second.pages), ("Segundo", &first.pages));
        assert_eq!((items.len(), rest.unwrap().token), (1, "last page".into()));
        let (items, rest) = more(&json!({}).into(), &page.common, "browse");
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
            found(&answer.into())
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
        assert_eq!(*track.pages, *std::slice::from_ref(&show));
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
            let tap = Answer::from(plays("video000001", name, None));
            assert_eq!(kind(Some(tap.root())), Some(expected), "{name}");
        }
        let opened = |page, id| kind(Some(Answer::from(opens(page, id)).root()));
        let episode = opened("NON_MUSIC_AUDIO_TRACK_PAGE", "MPEDepisode0001");
        assert_eq!(episode, Some(Kind::Episode));
        assert_eq!(opened("ALBUM", "MPREdois"), None);
    }

    #[test]
    fn an_episode_has_its_own_text() {
        let text = |text| {
            let section = json!({"musicDescriptionShelfRenderer": {"description": says(text)}});
            let page = shelves_of(vec![section]);
            about(&json!({"contents": {"singleColumnBrowseResultsRenderer": page}}).into())
        };
        assert_eq!(text(" Sobre\no episódio ").unwrap(), "Sobre\no episódio");
        assert_eq!(text(""), None);
        assert_eq!(about(&json!({}).into()), None);
    }
}
