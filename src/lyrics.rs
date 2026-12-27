//! Lyrics from LRCLIB, a free database that needs no account. Most songs
//! come with the moment each line is sung. For an episode of a podcast, what
//! its makers have written about it takes their place.

use crate::answer::{Answer, At};
use crate::models::{Kind, SavedTrack, places};
use crate::youtube::{Innertube, normalize_into, phrase};
use anyhow::{Context, Result};
use reqwest::{RequestBuilder, Response, StatusCode, header};
use smol_str::format_smolstr;
use std::path::Path;
use std::time::Duration;

const EXACT: &str = "https://lrclib.net/api/get";
const SEARCH: &str = "https://lrclib.net/api/search";
/// The service asks clients to name themselves and accepts a generic name.
const CLIENT: &str = "lyrics-client/1.0";

/// Lyrics timed for a recording of another length run out of step with this one.
const MAX_DRIFT: f64 = 3.0;

/// A shorter silence is only a breath between two lines.
const BREAK: Duration = Duration::from_secs(4);

/// One line, by its place in the text.
#[derive(Debug, PartialEq, Eq)]
struct Line {
    /// When it is sung, if the text says that.
    start: Duration,
    from: usize,
    to: usize,
}

impl Line {
    /// `words` are a part of the text.
    fn of(text: &str, start: Duration, words: &str) -> Self {
        let from = words.as_ptr().addr() - text.as_ptr().addr();
        let to = from + words.len();
        Self { start, from, to }
    }
}

/// A text, as it came, and its lines.
#[derive(Debug, PartialEq, Eq)]
pub struct Lines {
    text: String,
    lines: Vec<Line>,
}

impl Lines {
    /// When a line is sung, and its words.
    pub fn get(&self, line: usize) -> Option<(Duration, &str)> {
        let line = self.lines.get(line)?;
        Some((line.start, &self.text[line.from..line.to]))
    }

    pub fn iter(&self) -> impl Iterator<Item = (Duration, &str)> {
        (0..self.lines.len()).filter_map(|line| self.get(line))
    }

    /// The line being sung, or `None` before the first one.
    pub fn at(&self, position: Duration) -> Option<usize> {
        self.lines
            .partition_point(|line| line.start <= position)
            .checked_sub(1)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Lyrics {
    /// In the order they are sung. One is empty while nobody sings.
    Synced(Lines),
    /// The words alone. Empty lines separate the verses.
    Plain(Lines),
    Instrumental,
}

impl Lyrics {
    /// Read LRC, with `[mm:ss.xx] words` on each line, or plain text.
    pub fn parse(text: String) -> Self {
        let mut lines = Vec::with_capacity(text.lines().count());
        let timed = text.lines().filter_map(timed_line);
        lines.extend(timed.map(|(start, words)| Line::of(&text, start, words)));
        if lines.is_empty() {
            return Self::plain(text);
        }
        lines.sort_by_key(|line| line.start);
        let mut kept = 0;
        for i in 0..lines.len() {
            let line = &lines[i];
            let next = lines.get(i + 1).map(|next| next.start);
            if line.from < line.to || next.is_some_and(|next| next - line.start >= BREAK) {
                lines.swap(kept, i);
                kept += 1;
            }
        }
        lines.truncate(kept);
        Self::Synced(Lines { text, lines })
    }

    /// The words as they are, even if there are times among them.
    pub fn plain(text: String) -> Self {
        let words = text.trim();
        if words.is_empty() {
            return Self::Instrumental;
        }
        let mut lines = Vec::with_capacity(words.lines().count());
        let words = words.lines().map(str::trim);
        lines.extend(words.map(|words| Line::of(&text, Duration::ZERO, words)));
        Self::Plain(Lines { text, lines })
    }
}

fn timed_line(line: &str) -> Option<(Duration, &str)> {
    let (stamp, words) = line.trim().strip_prefix('[')?.split_once(']')?;
    let (minutes, seconds) = stamp.split_once(':')?;
    let seconds = f64::from(minutes.parse::<u32>().ok()?) * 60.0 + seconds.parse::<f64>().ok()?;
    Some((Duration::try_from_secs_f64(seconds).ok()?, words.trim()))
}

/// The lyrics of a song, or `None` if the service does not know it.
///
/// `length` is that of the audio that plays, in seconds. If the audio is in a
/// file, its lyrics are kept in another one beside it, so they also show up
/// offline.
pub async fn load(
    http: &reqwest::Client,
    yt: &Innertube,
    track: &SavedTrack,
    audio: Option<&Path>,
    length: u32,
) -> Result<Option<Lyrics>> {
    let file = audio.map(|audio| audio.with_extension("lrc"));
    // Notes can have times in them as well, which stand for something else.
    let read = match track.kind {
        Kind::Episode => Lyrics::plain,
        Kind::Music | Kind::Video => Lyrics::parse,
    };
    if let Some(file) = &file
        && let Ok(text) = tokio::fs::read_to_string(file).await
    {
        return Ok(Some(read(text)));
    }
    let text = match (track.kind, &track.youtube_id) {
        (Kind::Episode, Some(video)) => yt.about(video).await?,
        _ => fetch(http, track, length).await?,
    };
    let Some(mut text) = text else {
        return Ok(None);
    };
    if let Some(file) = file {
        // The disk can take its time. It gives the text back afterwards.
        let write = move || {
            if let Err(e) = std::fs::write(&file, &text) {
                log::warn!("keep lyrics in {}: {e}", file.display());
            }
            text
        };
        text = tokio::task::spawn_blocking(write).await?;
    }
    Ok(Some(read(text)))
}

/// What the service has about a recording, where its answer says it.
#[derive(Clone, Copy)]
struct Record<'a> {
    title: &'a str,
    artist: &'a str,
    duration: Option<f64>,
    instrumental: bool,
    plain: Option<&'a str>,
    synced: Option<&'a str>,
}

impl<'a> Record<'a> {
    fn read(record: At<'a>) -> Self {
        let text = |name| record.get(name).and_then(At::text);
        Self {
            title: text("trackName").unwrap_or_default(),
            artist: text("artistName").unwrap_or_default(),
            duration: record.get("duration").and_then(At::decimal),
            instrumental: record.get("instrumental").and_then(At::truth) == Some(true),
            plain: text("plainLyrics"),
            synced: text("syncedLyrics"),
        }
    }

    /// LRC only if its times fit, otherwise the words alone.
    fn text(self, in_step: bool) -> Option<&'a str> {
        self.synced
            .filter(|_| in_step)
            .or(self.plain)
            .filter(|text| !text.trim().is_empty())
            .or(self.instrumental.then_some(""))
    }
}

async fn fetch(http: &reqwest::Client, track: &SavedTrack, length: u32) -> Result<Option<String>> {
    let duration = format_smolstr!("{length}");
    // Matches the names as a whole and the length to within two seconds.
    let query = [
        ("track_name", &*track.title),
        ("artist_name", &*track.artist),
        ("duration", &*duration),
        ("album_name", &*track.album),
    ];
    let query = &query[..if track.album.is_empty() { 3 } else { 4 }];
    let exact = get(http, EXACT, query).await?;
    let exact = exact.as_ref().map(|record| Record::read(record.root()));
    if let Some(record) = exact
        && (record.instrumental || record.synced.is_some())
    {
        return Ok(record.text(true).map(String::from));
    }
    // YouTube adds credits to its titles and joins several artists into one
    // name. Look for the song under its bare title and first artist.
    let mut song = Name::default();
    song.read(&track.title, &track.artist);
    let query = [("track_name", &*song.bare), ("artist_name", &song.first)];
    let found = get(http, SEARCH, &query).await?;
    let found = found.iter().flat_map(|found| found.root().items().iter());
    let records = found.map(Record::read).chain(exact);
    Ok(pick(records, &song, length).map(String::from))
}

async fn get(http: &reqwest::Client, url: &str, query: &[(&str, &str)]) -> Result<Option<Answer>> {
    let request = || {
        http.get(url)
            .header(header::USER_AGENT, CLIENT)
            .query(query)
            .timeout(Duration::from_secs(12))
    };
    let response = send(request).await.context("request lyrics")?;
    // The service also rejects what it cannot look up, like a length of zero.
    if matches!(
        response.status(),
        StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST
    ) {
        return Ok(None);
    }
    let response = response.error_for_status().context("lyrics service")?;
    let answer = response.bytes().await.context("receive lyrics")?;
    Ok(Some(Answer::read(answer).context("decode lyrics")?))
}

/// The service limits how often an address may ask, and a mobile network puts
/// many people behind the same one. Wait for the next turn, but only once.
async fn send(request: impl Fn() -> RequestBuilder) -> Result<Response> {
    let response = request().send().await?;
    if response.status() != StatusCode::TOO_MANY_REQUESTS {
        return Ok(response);
    }
    let wait = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|seconds| seconds.to_str().ok()?.parse().ok())
        .unwrap_or(2);
    tokio::time::sleep(Duration::from_secs(wait.min(10))).await;
    Ok(request().send().await?)
}

/// Prefer lyrics that keep in step with the audio, then the closest title.
fn pick<'a>(
    records: impl Iterator<Item = Record<'a>>,
    song: &Name,
    length: u32,
) -> Option<&'a str> {
    let mut name = Name::default();
    let fitting = records.filter_map(|record| {
        name.read(record.title, record.artist);
        if !phrase(&name.artists, &song.first) || name.bare != song.bare {
            return None;
        }
        let drift = (record.duration? - f64::from(length)).abs();
        let in_step = drift <= MAX_DRIFT;
        let rank = (
            !(in_step && record.synced.is_some()),
            name.title != song.title,
            (drift * 100.0) as u32,
        );
        Some((rank, record.text(in_step)?))
    });
    fitting.min_by_key(|(rank, _)| *rank).map(|(_, text)| text)
}

/// What a song goes by, in words to compare. The next name to read takes the
/// memory of the last one.
#[derive(Default)]
struct Name {
    title: String,
    /// Without versions, credits and the artist, as in
    /// "Artist - Title (Official Video) [feat. Guest]".
    bare: String,
    artists: String,
    /// The first of several artists. A duo is found by the name of either.
    first: String,
    draft: String,
    part: String,
}

impl Name {
    fn read(&mut self, title: &str, artists: &str) {
        normalize_into(title.chars(), &mut self.title);
        normalize_into(artists.chars(), &mut self.artists);
        let first = artists.split([',', '&', '/']).next();
        normalize_into(first.unwrap_or_default().chars(), &mut self.first);
        cut(&mut self.first, &[" e ", " and ", " feat ", " ft ", " x "]);

        let mut depth = 0u32;
        self.draft.clear();
        self.draft.extend(title.chars().filter(|c| match c {
            '(' | '[' => {
                depth += 1;
                false
            }
            ')' | ']' => {
                depth = depth.saturating_sub(1);
                false
            }
            _ => depth == 0,
        }));
        self.bare.clear();
        for part in self.draft.split('|').flat_map(|part| part.split(" - ")) {
            // "Part 2" is something else.
            let guest = places(part, " part. ").next().unwrap_or(part.len());
            normalize_into(part[..guest].chars(), &mut self.part);
            if self.part.is_empty() {
                continue;
            }
            let after_artist = !self.bare.is_empty();
            std::mem::swap(&mut self.bare, &mut self.part);
            if after_artist || !self.bare.starts_with(&self.first) {
                break;
            }
        }
        if self.bare.is_empty() {
            self.bare.push_str(&self.title);
        }
        cut(&mut self.bare, &[" feat ", " ft "]);
    }
}

/// Leave out these words and what follows them.
fn cut(text: &mut String, words: &[&str]) {
    let end = words.iter().filter_map(|words| text.find(words)).min();
    text.truncate(end.unwrap_or(text.len()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn name(artist: &str, title: &str) -> Name {
        let mut name = Name::default();
        // Nothing may be left of what was there before.
        name.read("Another (Live) - Title", "Some, Body");
        name.read(title, artist);
        name
    }

    fn record(artist: &str, title: &str, duration: f64, synced: bool) -> Value {
        let words = format!("{title} {duration}");
        json!({
            "trackName": title,
            "artistName": artist,
            "duration": duration,
            "instrumental": false,
            "syncedLyrics": synced.then(|| format!("[00:01.00] {words}")),
            "plainLyrics": words,
        })
    }

    #[test]
    fn follows_the_song_and_marks_only_long_breaks() {
        let text = "[ar:Artist]\n[00:10.50] First\n[00:12.00] \n[00:13.00] Second\n\
                    [00:20.00]\n[01:02.03] Third\n[01:10.00] \n";
        let Lyrics::Synced(lines) = Lyrics::parse(text.into()) else {
            panic!("expected timed lyrics");
        };
        let words: Vec<_> = lines.iter().map(|(_, words)| words).collect();
        assert_eq!(words, ["First", "Second", "", "Third"]);
        let at = |ms| lines.at(Duration::from_millis(ms));
        assert_eq!(at(0), None);
        assert_eq!(at(10_499), None);
        assert_eq!(at(10_500), Some(0));
        assert_eq!(at(19_999), Some(1));
        assert_eq!(at(30_000), Some(2));
        assert_eq!(at(600_000), Some(3));
    }

    #[test]
    fn text_without_times_is_shown_as_it_is() {
        let words = |lyrics| match lyrics {
            Lyrics::Plain(lines) => lines.iter().map(|(_, words)| words.to_owned()).collect(),
            _ => Vec::new(),
        };
        let plain = Lyrics::parse("\n One\r\n\n Two [live] \n".into());
        assert_eq!(words(plain), ["One", "", "Two [live]"]);
        let notes = Lyrics::plain("[00:12] Começo".into());
        assert_eq!(words(notes), ["[00:12] Começo"]);
        assert_eq!(Lyrics::parse(" \n".into()), Lyrics::Instrumental);
    }

    #[test]
    fn finds_the_song_behind_credits_and_guests() {
        for (artist, title) in [
            ("The Kid LAROI e Justin Bieber", "STAY (Official Video)"),
            ("The Kid LAROI, Justin Bieber", "The Kid LAROI - Stay [HD]"),
            ("The Kid LAROI & Justin Bieber", "Stay feat. Justin Bieber"),
        ] {
            let name = name(artist, title);
            assert_eq!((&*name.first, &*name.bare), ("the kid laroi", "stay"));
        }
        let bare = |title, artist| name(artist, title).bare;
        assert_eq!(bare("(Intro)", "Artist"), "intro");
        let version = "Killer Queen - Remastered 2011";
        assert_eq!(bare(version, "Queen"), "killer queen");
        let live = "Jorge & Mateus, @Convidado - Seu Astral | Ao Vivo Em Goiânia";
        assert_eq!(bare(live, "Jorge & Mateus"), "seu astral");
        let guest = "Amor a Três Part. Belo | DVD Londres Ao Vivo";
        assert_eq!(bare(guest, "Príncipe"), "amor a tres");
        assert_eq!(bare("Money, Part 2", "Artist"), "money part 2");
        // It is all there is.
        assert_eq!(bare("Artist - ", "Artist"), "artist");
        assert_eq!(bare("ΕΛΛΑΣ", ""), bare("Ελλάς", ""));
        assert_eq!(name("Jorge & Mateus", "").first, "jorge");
        assert_eq!(name("Danilo e Davi", "").first, "danilo");
    }

    #[test]
    fn times_are_only_used_for_a_recording_of_the_same_length() {
        let answer = Answer::from(json!([
            record("Someone Else", "Stay", 141.0, true),
            record("The Kid LAROI", "Stay With Me", 141.0, true),
            record("The Kid LAROI, Justin Bieber", "Stay (Remix)", 142.0, true),
            record("The Kid LAROI & Justin Bieber", "STAY", 143.0, true),
            record("The Kid LAROI", "Stay", 141.0, false),
        ]));
        let records = || answer.root().items().iter().map(Record::read);
        let song = name("The Kid LAROI e Justin Bieber", "STAY");
        let found = |length| pick(records(), &song, length).unwrap();
        // The title decides between two versions that both fit.
        assert_eq!(found(141), "[00:01.00] STAY 143");
        // Another cut of the song has the words, but not the times.
        assert_eq!(found(180), "STAY 143");
        assert_eq!(pick(records(), &name("Loi", "Stay"), 141), None);
        let mut instrumental = record("Artist", "Song", 60.0, false);
        instrumental["plainLyrics"] = Value::Null;
        instrumental["instrumental"] = true.into();
        let instrumental = Answer::from(instrumental);
        let record = Record::read(instrumental.root());
        let found = pick([record].into_iter(), &name("Artist", "Song"), 60).unwrap();
        assert_eq!(Lyrics::parse(found.into()), Lyrics::Instrumental);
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
        let answer = send(|| http.get(&url)).await.unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        answers.await.unwrap();
    }

    #[tokio::test]
    async fn a_downloaded_song_reads_the_lyrics_beside_it() {
        let dir = std::env::temp_dir().join(format!("esound-lyrics-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let audio = dir.join("7.webm");
        std::fs::write(&audio, "audio").unwrap();
        std::fs::write(audio.with_extension("lrc"), "[00:01.00] Offline").unwrap();
        let song = SavedTrack {
            title: "Song".into(),
            artist: "Artist".into(),
            local_path: Some(audio.to_str().unwrap().into()),
            ..Default::default()
        };
        // No request may leave.
        let http = crate::http::nowhere().unwrap();
        let yt = Innertube::new(http.clone());
        let found = load(&http, &yt, &song, song.file(), 60).await;
        // Without the song, its lyrics are looked up like any other.
        std::fs::remove_file(&audio).unwrap();
        let deleted = load(&http, &yt, &song, song.file(), 60).await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(deleted.is_err());
        let Some(Lyrics::Synced(lines)) = found.unwrap() else {
            panic!("expected timed lyrics");
        };
        let line = (Duration::from_secs(1), "Offline");
        assert!(lines.iter().eq([line]));
    }
}
