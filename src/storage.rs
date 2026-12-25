//! Local library persistence (no account required).
//!
//! Favorites, user playlists and the download index live as a single JSON file
//! in the platform config directory. Another one has the places in episodes,
//! which change all the time, and a third one the episodes that were heard.
//! Downloaded audio files live in a sibling `downloads/` directory. Everything
//! stays on the device.

use crate::models::{Card, Link, PageLink, Playlist, SavedTrack};
use crate::tunnel::Profile;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

/// Writes files one after the other. Nobody has to wait for the disk, which
/// takes long enough to be seen.
#[derive(Clone)]
pub(crate) struct Saver(mpsc::Sender<Job>);

enum Job {
    Save(PathBuf, Vec<u8>),
    /// Tell when everything before this is done.
    Report(mpsc::Sender<()>),
}

impl Saver {
    fn start() -> Self {
        let (jobs, queue) = mpsc::channel();
        let work = move || {
            for job in queue {
                match job {
                    Job::Save(path, bytes) => {
                        if let Err(e) = replace(&path, &bytes) {
                            log::warn!("save {}: {e}", path.display());
                        }
                    }
                    Job::Report(done) => drop(done.send(())),
                }
            }
        };
        let thread = thread::Builder::new().name("esound-save".into());
        if let Err(e) = thread.spawn(work) {
            log::warn!("nothing can be saved: {e}");
        }
        Self(jobs)
    }

    pub fn save(&self, path: PathBuf, bytes: Vec<u8>) {
        let _ = self.0.send(Job::Save(path, bytes));
    }

    /// Wait until everything is on the disk, unless the disk hangs.
    fn finish(&self) {
        let (done, finished) = mpsc::channel();
        if self.0.send(Job::Report(done)).is_ok() {
            let _ = finished.recv_timeout(Duration::from_secs(5));
        }
    }
}

/// Replace a file completely or not at all. If the power failed while the old
/// one was written over, there would be neither of them.
fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let new = path.with_extension("new");
    let mut file = File::create(&new)?;
    file.write_all(bytes)?;
    // Otherwise the new name can reach the disk before the contents do.
    file.sync_all()?;
    drop(file);
    // On Windows, a virus scanner can hold on to either of them for a moment.
    let mut tries = 1..=20;
    while let Err(e) = std::fs::rename(&new, path) {
        if e.kind() != io::ErrorKind::PermissionDenied || tries.next().is_none() {
            return Err(e);
        }
        thread::sleep(Duration::from_millis(50));
    }
    // Windows has no such thing, and keeps names by itself.
    #[cfg(unix)]
    File::open(path.parent().unwrap_or(path))?.sync_all()?;
    Ok(())
}

/// An episode that the listener has not heard to its end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Begun {
    pub track: Arc<SavedTrack>,
    /// Where to go on, in seconds.
    pub position: u32,
    /// The listener does not want to be reminded of it. Its place is still
    /// there, in case they play it again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

const PLACES_FILE: &str = "episodes.json";
/// Apart from the places, which are written again every few seconds.
const HEARD_FILE: &str = "heard.json";

/// Where the listener is in each episode, starting with the last one heard,
/// and the ids of those that they have heard to the end. The engine keeps
/// them, because episodes also play while the UI sleeps.
#[derive(Default)]
pub(crate) struct Places {
    begun: Arc<Vec<Begun>>,
    heard: Arc<BTreeSet<u64>>,
    folder: Option<(PathBuf, Saver)>,
}

impl Places {
    pub fn begun(&self) -> Arc<Vec<Begun>> {
        Arc::clone(&self.begun)
    }

    pub fn heard(&self) -> Arc<BTreeSet<u64>> {
        Arc::clone(&self.heard)
    }

    fn find(&self, id: u64) -> Option<usize> {
        self.begun.iter().position(|begun| begun.track.id == id)
    }

    /// The listener plays an episode. Returns where to go on, which is the
    /// beginning of one that is new.
    pub fn open(&mut self, id: u64) -> Duration {
        self.set_hidden(id, false);
        let position = self.find(id).map_or(0, |i| self.begun[i].position);
        Duration::from_secs(position.into())
    }

    pub fn keep(&mut self, track: &Arc<SavedTrack>, position: Duration) {
        let known = self.find(track.id);
        let begun = Begun {
            track: Arc::clone(track),
            position: position.as_secs() as u32,
            hidden: known.is_some_and(|i| self.begun[i].hidden),
        };
        if begun.position == 0 || self.begun.first() == Some(&begun) {
            return;
        }
        let list = Arc::make_mut(&mut self.begun);
        if let Some(i) = known {
            list.remove(i);
        }
        list.insert(0, begun);
        self.save(PLACES_FILE, &*self.begun);
    }

    /// See [`Begun::hidden`].
    pub fn set_hidden(&mut self, id: u64, hidden: bool) {
        let found = self.find(id);
        if let Some(i) = found.filter(|i| self.begun[*i].hidden != hidden) {
            Arc::make_mut(&mut self.begun)[i].hidden = hidden;
            self.save(PLACES_FILE, &*self.begun);
        }
    }

    /// The listener is through with an episode, or takes that back.
    pub fn set_heard(&mut self, id: u64, heard: bool) {
        if self.heard.contains(&id) != heard {
            let list = Arc::make_mut(&mut self.heard);
            if heard {
                list.insert(id);
            } else {
                list.remove(&id);
            }
            self.save(HEARD_FILE, &*self.heard);
        }
        if let Some(i) = self.find(id).filter(|_| heard) {
            Arc::make_mut(&mut self.begun).remove(i);
            self.save(PLACES_FILE, &*self.begun);
        }
    }

    fn save(&self, name: &str, contents: &impl Serialize) {
        let Some((folder, saver)) = &self.folder else {
            return;
        };
        match serde_json::to_vec(contents) {
            Ok(json) => saver.save(folder.join(name), json),
            Err(e) => log::warn!("{name} cannot be saved: {e}"),
        }
    }
}

/// What is on this device, to find the audio of a track that starts to play. It
/// shares the tracks with the library, and also has those that arrived while the
/// UI sleeps.
///
/// Only files accepted by restore_downloads or fully written by the downloader
/// are in here. They are looked through once for each song, outside the UI, so
/// an index would cost more than it saves.
#[derive(Default)]
pub(crate) struct Downloads(Vec<Arc<SavedTrack>>);

impl Downloads {
    pub fn of(tracks: &[Arc<SavedTrack>]) -> Self {
        Self(tracks.to_vec())
    }

    pub fn insert(&mut self, track: Arc<SavedTrack>) {
        self.0.retain(|saved| saved.id != track.id);
        self.0.push(track);
    }

    /// The download of a track, which knows the file, or the track itself if
    /// there is none. The lists do not know the file, so that a download changes
    /// none of them.
    pub fn find(&self, track: &Arc<SavedTrack>) -> Arc<SavedTrack> {
        let mut saved = self.0.iter().find(|saved| saved.id == track.id);
        if saved.is_none() && track.local_path.is_none() {
            saved = self.for_radio(track);
        }
        Arc::clone(saved.unwrap_or(track))
    }

    /// The catalog and radio use different track IDs for the same recording.
    fn for_radio(&self, track: &SavedTrack) -> Option<&Arc<SavedTrack>> {
        let video = track.youtube_id.as_deref().filter(|v| !v.is_empty())?;
        let mut downloads = self.0.iter();
        let same = downloads.find(|saved| saved.youtube_id.as_deref() == Some(video));
        if same.is_some() {
            return same;
        }
        // A different known video ID is never a metadata match. Only older
        // downloads without an ID can qualify, within a few seconds of the
        // expected running time.
        let key = legacy_key(track)?;
        let apart = |saved: &SavedTrack| saved.duration.abs_diff(track.duration);
        let legacy = self.0.iter().filter(|saved| {
            let unknown = saved.youtube_id.as_deref().is_none_or(str::is_empty);
            unknown && apart(saved) <= 3 && legacy_key(saved).as_ref() == Some(&key)
        });
        legacy.min_by_key(|saved| apart(saved))
    }
}

fn legacy_key(track: &SavedTrack) -> Option<(String, String)> {
    let artist = track.artist.trim().to_lowercase();
    let title = track.title.trim().to_lowercase();
    if artist.is_empty() || title.is_empty() || track.duration == 0 {
        return None;
    }
    // An otherwise identical catalog title may only identify a concert or
    // cover on its album. Keep version words in titles intact as well.
    let album = track.album.to_lowercase();
    if album.split(|c: char| !c.is_alphanumeric()).any(|word| {
        matches!(
            word,
            "live"
                | "vivo"
                | "unplugged"
                | "cover"
                | "covers"
                | "karaoke"
                | "tribute"
                | "remix"
                | "remixes"
        )
    }) {
        return None;
    }
    let title = [
        " (official audio)",
        " (official video)",
        " (official music video)",
    ]
    .into_iter()
    .find_map(|suffix| title.strip_suffix(suffix))
    .map(str::to_owned)
    .unwrap_or(title);
    Some((artist, title))
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Library {
    /// Favorited tracks, most-recent first.
    #[serde(default)]
    pub favorites: Vec<Arc<SavedTrack>>,
    /// User-created playlists.
    #[serde(default)]
    pub playlists: Vec<Playlist>,
    /// Downloads are independent of favorites and playlists. Sorted by
    /// track id so a visible row can look up its local file without I/O.
    #[serde(default)]
    pub downloads: Vec<Arc<SavedTrack>>,
    /// Artists, channels and podcasts, most-recent first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub followed: Vec<Card>,
    /// Present while the user wants the tunnel. Holds its private key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<Profile>,
    /// From 0 to 1, once the user has moved the slider of the desktop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<f32>,
    /// On a computer, without the frame of a window.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full_screen: bool,
    /// Next playlist id to hand out.
    #[serde(default)]
    next_playlist_id: u64,
}

impl Library {
    // ---- favorites -------------------------------------------------------

    pub fn is_favorite(&self, id: u64) -> bool {
        self.favorites.iter().any(|t| t.id == id)
    }

    /// Toggle a favorite. Returns the new state (`true` = now favorited).
    pub fn toggle_favorite(&mut self, track: &Arc<SavedTrack>) -> bool {
        if let Some(pos) = self.favorites.iter().position(|t| t.id == track.id) {
            self.favorites.remove(pos);
            false
        } else {
            self.favorites.insert(0, Arc::clone(track));
            true
        }
    }

    // ---- followed pages --------------------------------------------------

    pub fn is_followed(&self, page: &PageLink) -> bool {
        self.followed.iter().any(|card| leads_to(card, page))
    }

    /// Follow a page or stop it. Returns the new state.
    pub fn toggle_followed(&mut self, page: &PageLink, card: impl FnOnce() -> Card) -> bool {
        let before = self.followed.len();
        self.followed.retain(|card| !leads_to(card, page));
        let new = self.followed.len() == before;
        if new {
            self.followed.insert(0, card());
        }
        new
    }

    // ---- playlists -------------------------------------------------------

    pub fn create_playlist(&mut self, name: &str) -> u64 {
        self.next_playlist_id += 1;
        let id = self.next_playlist_id;
        self.playlists.push(Playlist {
            id,
            name: name.trim().to_string(),
            tracks: Vec::new(),
        });
        id
    }

    pub fn delete_playlist(&mut self, id: u64) {
        self.playlists.retain(|p| p.id != id);
    }

    pub fn playlist_mut(&mut self, id: u64) -> Option<&mut Playlist> {
        self.playlists.iter_mut().find(|p| p.id == id)
    }

    /// Add a track to a playlist (ignores duplicates).
    pub fn add_to_playlist(&mut self, playlist_id: u64, track: &Arc<SavedTrack>) -> bool {
        if let Some(p) = self.playlist_mut(playlist_id)
            && !p.tracks.iter().any(|t| t.id == track.id)
        {
            p.tracks.push(Arc::clone(track));
            return true;
        }
        false
    }

    pub fn remove_from_playlist(&mut self, playlist_id: u64, track_id: u64) {
        if let Some(p) = self.playlist_mut(playlist_id) {
            p.tracks.retain(|t| t.id != track_id);
        }
    }

    // ---- downloads -------------------------------------------------------

    /// Keep a track that knows its file.
    pub fn mark_downloaded(&mut self, track: Arc<SavedTrack>) {
        match self.downloads.binary_search_by_key(&track.id, |t| t.id) {
            Ok(index) => self.downloads[index] = track,
            Err(index) => self.downloads.insert(index, track),
        }
    }

    pub fn local_path(&self, id: u64) -> Option<&str> {
        let index = self.downloads.binary_search_by_key(&id, |t| t.id).ok()?;
        self.downloads[index].local_path.as_deref()
    }

    /// Forget a download. The caller deletes the file.
    pub fn remove_download(&mut self, id: u64) -> Option<Arc<SavedTrack>> {
        let index = self.downloads.binary_search_by_key(&id, |t| t.id).ok()?;
        Some(self.downloads.remove(index))
    }

    /// Import the old index once. Earlier builds only stored a local
    /// path inside each playlist or favorite and could save a 30 s sample
    /// under exactly the same filename as a full download.
    fn restore_downloads(&mut self, dir: &Path) {
        // Some older builds imported clips into the standalone index.
        // Forget those entries too, leaving the user's files untouched.
        self.downloads.retain(|track| {
            track.local_path.as_deref().is_some_and(|path| {
                let path = Path::new(path);
                path.is_file() && !is_legacy_preview(path, dir, track)
            })
        });
        self.downloads.sort_unstable_by_key(|t| t.id);
        self.downloads.dedup_by_key(|t| t.id);
        for track in self
            .favorites
            .iter_mut()
            .chain(self.playlists.iter_mut().flat_map(|list| &mut list.tracks))
        {
            let Some(path) = track.local_path.as_deref().map(Path::new) else {
                continue;
            };
            if let Err(index) = self.downloads.binary_search_by_key(&track.id, |t| t.id)
                && path.is_file()
                && !is_legacy_preview(path, dir, track)
            {
                self.downloads.insert(index, Arc::clone(track));
            }
            // From now on, only the download knows the file.
            Arc::make_mut(track).local_path = None;
        }
    }
}

/// The same page can have other names, in other languages.
fn leads_to(card: &Card, page: &PageLink) -> bool {
    matches!(&card.link, Link::Page(link) if link.id == page.id)
}

fn is_legacy_preview(path: &Path, dir: &Path, track: &SavedTrack) -> bool {
    // Avoid treating a short song or an imported file as a preview.
    if (1..=31).contains(&track.duration) || path != dir.join(format!("{}.mp3", track.id)) {
        return false;
    }
    // Skip large files and inspect only plausible legacy preview sizes.
    // Reuse the player decoder so empty ID3 headers work here too.
    if !path.metadata().is_ok_and(|m| m.len() <= 1024 * 1024) {
        return false;
    }
    crate::audio::file_duration(path).is_some_and(|d| (29.0..=31.0).contains(&d.as_secs_f32()))
}

/// Resolves app directories and loads/saves the [`Library`].
pub struct Store {
    config_file: PathBuf,
    downloads_dir: PathBuf,
    saver: Saver,
}

impl Drop for Store {
    fn drop(&mut self) {
        self.saver.finish();
    }
}

impl Store {
    pub fn new() -> Result<Self> {
        Ok(Self::at(&Self::base_dir()))
    }

    /// Keep the library and the downloads in this folder.
    pub(crate) fn at(base: &Path) -> Self {
        let downloads_dir = base.join("downloads");
        std::fs::create_dir_all(&downloads_dir).ok();
        Self {
            config_file: base.join("library.json"),
            downloads_dir,
            saver: Saver::start(),
        }
    }

    /// Resolve a writable base directory across platforms:
    /// 1. `ESOUND_DATA_DIR` (set on Android to the app's internal data path),
    /// 2. the platform project data dir (desktop),
    /// 3. a temp-dir fallback.
    fn base_dir() -> PathBuf {
        if let Some(dir) = std::env::var_os("ESOUND_DATA_DIR") {
            return PathBuf::from(dir);
        }
        if let Some(proj) = directories::ProjectDirs::from("app", "esound", "esound-rs") {
            return proj.data_dir().to_path_buf();
        }
        std::env::temp_dir().join("esound-rs")
    }

    pub fn downloads_dir(&self) -> &Path {
        &self.downloads_dir
    }

    /// The app's own folder.
    pub fn dir(&self) -> &Path {
        self.config_file.parent().unwrap_or(&self.config_file)
    }

    /// Target path for a downloaded track's audio.
    pub fn download_path(&self, track_id: u64) -> PathBuf {
        self.downloads_dir.join(format!("{track_id}.webm"))
    }

    /// Delete a song and its lyrics. A file from anywhere else is the user's
    /// and stays.
    pub fn delete_download(&self, track: &SavedTrack) {
        let Some(path) = track.local_path.as_deref().map(Path::new) else {
            return;
        };
        if path.parent() != Some(&self.downloads_dir) {
            return;
        }
        if let Err(e) = std::fs::remove_file(path) {
            log::warn!("delete {}: {e}", path.display());
        }
        // Not every song has lyrics.
        let _ = std::fs::remove_file(path.with_extension("lrc"));
    }

    pub fn load(&self) -> Library {
        let mut lib: Library = read(&self.config_file);
        lib.restore_downloads(&self.downloads_dir);
        lib
    }

    /// Where the listener is in each episode.
    pub(crate) fn places(&self) -> Places {
        let folder = self.dir();
        Places {
            begun: Arc::new(read(&folder.join(PLACES_FILE))),
            heard: Arc::new(read(&folder.join(HEARD_FILE))),
            folder: Some((folder.to_owned(), self.saver.clone())),
        }
    }

    pub fn save(&self, lib: &Library) {
        match serde_json::to_vec_pretty(lib) {
            Ok(json) => self.saver.save(self.config_file.clone(), json),
            Err(e) => log::warn!("the library cannot be saved: {e}"),
        }
    }
}

/// What a file says, or the default if there is none. One that nobody can read
/// is put aside. The next save would otherwise finish what is left of it.
fn read<T: Default + serde::de::DeserializeOwned>(path: &Path) -> T {
    let result = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::from),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return T::default(),
        Err(e) => Err(e),
    };
    result.unwrap_or_else(|e| {
        let aside = path.with_extension("damaged.json");
        log::warn!("{} is kept as {}: {e}", path.display(), aside.display());
        if let Err(e) = std::fs::rename(path, &aside) {
            log::warn!("put it aside: {e}");
        }
        T::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{DzTrack, PageKind, Shape};

    fn song(id: u64) -> Arc<SavedTrack> {
        let song = DzTrack {
            id,
            duration: 192,
            ..Default::default()
        };
        Arc::new(song.into())
    }

    /// The same song, with its audio here.
    fn at(path: &Path, id: u64) -> Arc<SavedTrack> {
        let mut song = song(id);
        Arc::make_mut(&mut song).local_path = path.to_str().map(str::to_owned);
        song
    }

    fn studio_track() -> SavedTrack {
        SavedTrack {
            artist: "The Weeknd".into(),
            title: "Blinding Lights".into(),
            album: "After Hours".into(),
            local_path: Some("studio.webm".into()),
            ..Arc::unwrap_or_clone(song(42))
        }
    }

    /// Where the audio of a track from a radio is, as far as this knows.
    fn found<'a>(downloads: &'a Downloads, radio: &SavedTrack) -> Option<&'a str> {
        downloads.for_radio(radio)?.local_path.as_deref()
    }

    #[test]
    fn radio_prefers_exact_video_and_never_confuses_known_recordings() {
        let mut downloads = Downloads::default();
        let video = Some("fHI8X4OXluQ".to_owned());
        let mut saved = studio_track();
        saved.youtube_id.clone_from(&video);
        downloads.insert(saved.into());
        let mut radio = SavedTrack {
            id: u64::MAX,
            local_path: None,
            youtube_id: Some("J7p4bzqLvCw".into()),
            ..studio_track()
        };
        assert_eq!(found(&downloads, &radio), None);

        let mut old = studio_track();
        old.id = 43;
        old.local_path = Some("legacy.m4a".into());
        downloads.insert(old.into());
        assert_eq!(found(&downloads, &radio), Some("legacy.m4a"));
        radio.youtube_id = video;
        assert_eq!(found(&downloads, &radio), Some("studio.webm"));
    }

    #[test]
    fn legacy_radio_matching_requires_artist_version_and_duration() {
        let mut downloads = Downloads::default();
        let mut radio = SavedTrack {
            youtube_id: Some("fHI8X4OXluQ".into()),
            local_path: None,
            album: String::new(),
            ..studio_track()
        };
        for (id, album) in (1..).zip(["Ao Vivo", "Live at Wembley", "Acoustic Covers"]) {
            let album = album.into();
            let other = SavedTrack {
                id,
                album,
                ..studio_track()
            };
            downloads.insert(other.into());
        }
        assert_eq!(found(&downloads, &radio), None);
        let saved = studio_track();
        downloads.insert(studio_track().into());
        radio.title = "Blinding Lights (Official Audio)".into();
        radio.artist = "THE WEEKND".into();
        radio.duration += 3;
        assert_eq!(found(&downloads, &radio), Some("studio.webm"));
        radio.duration += 1;
        assert_eq!(found(&downloads, &radio), None);
        radio.duration = saved.duration;
        radio.artist = "Loi".into();
        assert_eq!(found(&downloads, &radio), None);
        radio.artist = saved.artist;
        radio.title = "Blinding Lights (Live)".into();
        assert_eq!(found(&downloads, &radio), None);
        radio.title = "Blinding Lights (Cover)".into();
        assert_eq!(found(&downloads, &radio), None);
    }

    #[test]
    fn a_track_finds_its_download_and_nothing_is_copied() {
        let saved = [1, 2].map(|id| at(Path::new("saved.webm"), id));
        let mut downloads = Downloads::of(&saved[..1]);
        downloads.insert(Arc::clone(&saved[1]));
        for saved in &saved {
            assert!(Arc::ptr_eq(&downloads.find(&song(saved.id)), saved));
        }
        // One that has a file of its own, and one that has none.
        for other in [at(Path::new("own.webm"), 3), song(3)] {
            assert!(Arc::ptr_eq(&downloads.find(&other), &other));
        }
    }

    #[test]
    fn downloads_survive_without_favorites_and_are_deduplicated() {
        let mut lib = Library::default();
        let file = std::env::current_exe().unwrap();
        for id in [52, 3, 52] {
            lib.mark_downloaded(at(&file, id));
        }
        let mut restored: Library =
            serde_json::from_slice(&serde_json::to_vec(&lib).unwrap()).unwrap();
        restored.restore_downloads(Path::new("downloads"));
        assert!(restored.favorites.is_empty() && restored.playlists.is_empty());
        assert_eq!(restored.downloads.len(), 2);
        assert_eq!(restored.local_path(52), file.to_str());
        assert_eq!(restored.local_path(3), file.to_str());
    }

    /// A folder that is gone when the test ends, whatever its outcome.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let name = format!("sonzeira-{name}-{}", std::process::id());
            let folder = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&folder);
            std::fs::create_dir(&folder).unwrap();
            Self(folder)
        }

        fn files(&self) -> Vec<String> {
            let files = std::fs::read_dir(&self.0).unwrap();
            let files = files.map(|file| file.unwrap().file_name().into_string().unwrap());
            let mut files: Vec<_> = files.collect();
            files.sort();
            files
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_library_is_complete_on_the_disk_at_any_moment() {
        let folder = Folder::new("safe");
        let favorites = |path: &Path| {
            let lib: Library = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            lib.favorites.len() as u64
        };
        let store = Store::at(&folder.0);
        let file = store.config_file.clone();
        let mut lib = Library::default();
        lib.toggle_favorite(&song(1));
        store.save(&lib);
        store.saver.finish();
        // The power can fail whenever this looks.
        let done = std::sync::atomic::AtomicBool::new(false);
        let looks = thread::scope(|threads| {
            let watcher = threads.spawn(|| {
                let (mut looks, mut last) = (0, 0);
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let count = favorites(&file);
                    assert!(count >= last, "an older one came back");
                    (looks, last) = (looks + 1, count);
                }
                looks
            });
            for id in 2..=60 {
                lib.toggle_favorite(&song(id));
                store.save(&lib);
            }
            // The app ends with the last ones still on their way.
            drop(store);
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            watcher.join().unwrap()
        });
        assert!(looks > 0);
        assert_eq!(favorites(&file), 60);
        assert_eq!(folder.files(), ["downloads", "library.json"]);
    }

    #[cfg(windows)]
    #[test]
    fn a_program_that_looks_into_the_library_delays_its_save() {
        use std::os::windows::fs::OpenOptionsExt;
        let folder = Folder::new("held");
        let store = Store::at(&folder.0);
        std::fs::write(&store.config_file, "{}").unwrap();
        let mut held = File::options();
        // Others may read, but neither write nor rename.
        let held = held.read(true).share_mode(1).open(&store.config_file);
        let mut lib = Library::default();
        lib.toggle_favorite(&song(7));
        store.save(&lib);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(std::fs::read(&store.config_file).unwrap(), b"{}");
        drop(held.unwrap());
        store.saver.finish();
        assert_eq!(store.load().favorites.len(), 1);
    }

    #[test]
    fn a_library_nobody_can_read_is_kept() {
        let folder = Folder::new("damaged");
        let mut lib = Library::default();
        lib.toggle_favorite(&song(7));
        let whole = serde_json::to_vec(&lib).unwrap();
        // This is what a power cut left behind before.
        for damaged in [&whole[..whole.len() / 2], b""] {
            let store = Store::at(&folder.0);
            std::fs::write(&store.config_file, damaged).unwrap();
            assert!(store.load().favorites.is_empty());
            store.save(&lib);
            drop(store);
            let kept = std::fs::read(folder.0.join("library.damaged.json")).unwrap();
            assert_eq!(kept, damaged);
            assert_eq!(Store::at(&folder.0).load().favorites.len(), 1);
        }
        // One that was not finished is none.
        std::fs::write(folder.0.join("library.new"), &whole[..9]).unwrap();
        assert_eq!(Store::at(&folder.0).load().favorites.len(), 1);
    }

    #[test]
    fn an_episode_goes_on_where_the_listener_was() {
        let folder = Folder::new("places");
        let store = Store::at(&folder.0);
        let mut places = store.places();
        let at = Duration::from_millis;
        // Opened by mistake, or so it seems.
        places.keep(&song(1), at(900));
        assert!(places.begun().is_empty() && places.open(1).is_zero());
        places.keep(&song(1), at(61_900));
        places.keep(&song(2), at(5_000));
        places.keep(&song(2), at(8_000));
        drop(store);
        let mut places = Store::at(&folder.0).places();
        let begun = places.begun();
        let begun = begun.iter().map(|b| (&*b.track, b.position));
        assert!(begun.eq([(&*song(2), 8), (&*song(1), 61)]));
        assert_eq!(places.open(1), at(61_000));
        assert_eq!(folder.files(), ["downloads", "episodes.json"]);
    }

    #[test]
    fn an_episode_is_hidden_until_it_plays_again() {
        let folder = Folder::new("hidden");
        let at = Duration::from_secs;
        let store = Store::at(&folder.0);
        let mut places = store.places();
        let shown = |places: &Places| {
            let begun = places.begun();
            let shown = begun.iter().filter(|begun| !begun.hidden);
            shown.map(|begun| begun.track.id).collect::<Vec<_>>()
        };
        places.keep(&song(1), at(61));
        places.keep(&song(2), at(8));
        places.set_hidden(2, true);
        // It may still be playing at that moment.
        places.keep(&song(2), at(18));
        assert_eq!(shown(&places), [1]);
        drop(store);
        let store = Store::at(&folder.0);
        let mut places = store.places();
        assert_eq!(shown(&places), [1]);
        assert_eq!(places.open(2), at(18), "nothing is lost");
        assert_eq!(shown(&places), [2, 1]);
        // Nobody asked for one that is not there.
        places.set_hidden(3, true);
        assert_eq!(places.begun().len(), 2);
    }

    #[test]
    fn an_episode_stays_heard_until_the_listener_takes_it_back() {
        let folder = Folder::new("heard");
        let store = Store::at(&folder.0);
        let mut places = store.places();
        let at = Duration::from_secs;
        let heard = |places: &Places| places.heard().iter().copied().collect::<Vec<_>>();
        places.keep(&song(7), at(80));
        for id in [u64::MAX, 7, 3] {
            places.set_heard(id, true);
        }
        assert!(places.begun().is_empty() && places.open(7).is_zero());
        // Again, but not all of it.
        places.keep(&song(7), at(20));
        places.set_heard(3, false);
        places.set_heard(4, false);
        drop(store);
        let places = Store::at(&folder.0).places();
        assert_eq!(heard(&places), [7, u64::MAX]);
        assert_eq!(places.begun().len(), 1);
        assert_eq!(folder.files(), ["downloads", "episodes.json", "heard.json"]);
    }

    #[test]
    fn the_places_of_the_first_version_with_podcasts_are_known() {
        let folder = Folder::new("places-0.4");
        let track = serde_json::to_value(song(1)).unwrap();
        let old = serde_json::json!([{ "track": track, "position": 61 }]);
        std::fs::write(folder.0.join(PLACES_FILE), old.to_string()).unwrap();
        let places = Store::at(&folder.0).places();
        let begun = Begun {
            track: song(1),
            position: 61,
            hidden: false,
        };
        assert_eq!(*places.begun(), [begun]);
        assert!(places.heard().is_empty());
    }

    #[test]
    fn a_followed_page_is_known_by_any_name() {
        let page = |name: &str, id: &str| PageLink {
            kind: PageKind::Podcast,
            name: name.into(),
            id: id.into(),
            params: String::new(),
        };
        let card = |page: &PageLink| Card {
            title: page.name.clone(),
            subtitle: String::new(),
            cover: None,
            shape: Shape::Square,
            link: Link::Page(page.clone()),
        };
        let mut lib = Library::default();
        let (news, talk) = (page("Notícias", "MPSP1"), page("Conversa", "MPSP2"));
        for page in [&news, &talk] {
            assert!(lib.toggle_followed(page, || card(page)));
        }
        let mut lib: Library = serde_json::from_slice(&serde_json::to_vec(&lib).unwrap()).unwrap();
        assert_eq!(lib.followed, [card(&talk), card(&news)]);
        let news = page("The news", "MPSP1");
        assert!(lib.is_followed(&news));
        assert!(!lib.toggle_followed(&news, || unreachable!()));
        assert!(!lib.is_followed(&news) && lib.is_followed(&talk));
    }

    #[test]
    fn deleting_a_download_only_touches_its_own_files() {
        let base = std::env::temp_dir().join(format!("esound-delete-{}", std::process::id()));
        let store = Store::at(&base);
        let imported = base.join("mine.mp3");
        let mut lib = Library::default();
        for (id, path) in [
            (3, store.download_path(3)),
            (4, store.download_path(4)),
            (5, imported.clone()),
        ] {
            std::fs::write(&path, "audio").unwrap();
            std::fs::write(path.with_extension("lrc"), "words").unwrap();
            lib.mark_downloaded(at(&path, id));
        }
        for id in [3, 5] {
            store.delete_download(&lib.remove_download(id).unwrap());
        }
        assert!(lib.remove_download(3).is_none());
        let left = |path: PathBuf| path.is_file() && path.with_extension("lrc").is_file();
        let (deleted, kept) = (store.download_path(3), store.download_path(4));
        let gone = !deleted.exists() && !deleted.with_extension("lrc").exists();
        let rest = left(kept) && left(imported);
        std::fs::remove_dir_all(&base).unwrap();
        assert!(gone && rest);
        assert_eq!(lib.downloads.len(), 1);
        assert!(lib.local_path(4).is_some());
    }

    #[test]
    fn legacy_library_imports_local_files_once_and_ignores_missing_files() {
        let file = std::env::current_exe().unwrap();
        let downloaded = at(&file, 13);
        let missing = at(&file.join("missing"), 14);
        let mut lib: Library = serde_json::from_value(serde_json::json!({
            "favorites": [downloaded, missing],
            "playlists": [{"id": 1, "name": "mix", "tracks": [downloaded]}]
        }))
        .unwrap();
        lib.restore_downloads(Path::new("downloads"));
        assert_eq!(lib.downloads.len(), 1);
        assert_eq!(lib.local_path(13), file.to_str());
        assert!(lib.local_path(14).is_none());
        lib.toggle_favorite(&downloaded);
        lib.delete_playlist(1);
        assert_eq!(lib.local_path(13), file.to_str());
    }

    #[test]
    fn legacy_preview_is_not_used_instead_of_a_full_song() {
        let dir = std::env::temp_dir().join(format!("esound-legacy-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("77.mp3");
        // About 30 seconds of silent 44.1 kHz MPEG-1 Layer III frames.
        let mut frame = [0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
        let mut bytes = b"ID3\x04\0\0\0\0\0\0".to_vec();
        bytes.extend(frame.repeat(1149));
        std::fs::write(&path, bytes).unwrap();
        let mut track = at(&path, 77);
        let mut lib = Library::default();
        lib.toggle_favorite(&track);
        lib.restore_downloads(&dir);
        let still_saved = lib.local_path(77).is_some();
        lib.mark_downloaded(Arc::clone(&track));
        lib.restore_downloads(&dir);
        assert!(lib.local_path(77).is_none());
        assert!(path.exists(), "migration must not delete audio files");
        Arc::make_mut(&mut track).duration = 30;
        let short_song = is_legacy_preview(&path, &dir, &track);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        assert!(!still_saved && !short_song);
        assert!(lib.favorites[0].local_path.is_none());
    }
}
