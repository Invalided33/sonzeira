//! Local library persistence (no account required).
//!
//! Favorites, user playlists and the download index live as a single JSON file
//! in the platform config directory. Downloaded audio files live in a sibling
//! `downloads/` directory. Everything stays on
//! the device.

use crate::models::{Playlist, SavedTrack};
use crate::tunnel::Profile;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The catalog and radio use different track IDs for the same recording.
/// Only index files accepted by restore_downloads or fully written by the
/// downloader. Lookup is performed on each track change, outside the UI.
#[derive(Default)]
pub(crate) struct DownloadIndex {
    by_video: HashMap<String, String>,
    legacy: HashMap<(String, String), Vec<(u32, String)>>,
}

impl DownloadIndex {
    pub(crate) fn insert(&mut self, track: &SavedTrack) {
        let Some(path) = &track.local_path else {
            return;
        };
        if let Some(video) = track.youtube_id.as_ref().filter(|v| !v.is_empty()) {
            self.by_video.insert(video.clone(), path.clone());
        } else if let Some(key) = legacy_key(track) {
            self.legacy
                .entry(key)
                .or_default()
                .push((track.duration, path.clone()));
        }
    }

    pub(crate) fn for_radio(&self, track: &SavedTrack) -> Option<&str> {
        let video = track.youtube_id.as_deref().filter(|v| !v.is_empty())?;
        if let Some(path) = self.by_video.get(video) {
            return Some(path);
        }
        // A different known video ID is never a metadata match. Only older
        // downloads without an ID can qualify, within a few seconds of the
        // expected running time.
        if self.legacy.is_empty() {
            return None;
        }
        self.legacy
            .get(&legacy_key(track)?)?
            .iter()
            .min_by_key(|(seconds, _)| seconds.abs_diff(track.duration))
            .filter(|(seconds, _)| seconds.abs_diff(track.duration) <= 3)
            .map(|(_, path)| path.as_str())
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Library {
    /// Favorited tracks, most-recent first.
    #[serde(default)]
    pub favorites: Vec<SavedTrack>,
    /// User-created playlists.
    #[serde(default)]
    pub playlists: Vec<Playlist>,
    /// Downloads are independent of favorites and playlists. Sorted by
    /// track id so a visible row can look up its local file without I/O.
    #[serde(default)]
    pub downloads: Vec<SavedTrack>,
    /// Present while the user wants the tunnel. Holds its private key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<Profile>,
    /// From 0 to 1, once the user has moved the slider of the desktop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<f32>,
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
    pub fn toggle_favorite(&mut self, track: &SavedTrack) -> bool {
        if let Some(pos) = self.favorites.iter().position(|t| t.id == track.id) {
            self.favorites.remove(pos);
            false
        } else {
            self.favorites.insert(0, track.clone());
            true
        }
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
    pub fn add_to_playlist(&mut self, playlist_id: u64, track: &SavedTrack) -> bool {
        if let Some(p) = self.playlist_mut(playlist_id)
            && !p.tracks.iter().any(|t| t.id == track.id)
        {
            p.tracks.push(track.clone());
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

    pub fn mark_downloaded(&mut self, mut track: SavedTrack, path: &Path) {
        track.local_path = Some(path.to_string_lossy().into_owned());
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
    pub fn remove_download(&mut self, id: u64) -> Option<SavedTrack> {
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
            let Some(path) = track.local_path.take() else {
                continue;
            };
            let Err(index) = self.downloads.binary_search_by_key(&track.id, |t| t.id) else {
                continue;
            };
            let file = Path::new(&path);
            if !file.is_file() || is_legacy_preview(file, dir, track) {
                continue;
            }
            let mut saved = track.clone();
            saved.local_path = Some(path);
            self.downloads.insert(index, saved);
        }
    }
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
        let mut lib: Library = match std::fs::read(&self.config_file) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => Library::default(),
        };
        lib.restore_downloads(&self.downloads_dir);
        lib
    }

    pub fn save(&self, lib: &Library) {
        if let Ok(json) = serde_json::to_vec_pretty(lib)
            && let Err(e) = std::fs::write(&self.config_file, json)
        {
            log::warn!("failed to save library: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::DzTrack;

    fn song(id: u64) -> SavedTrack {
        DzTrack {
            id,
            duration: 192,
            ..Default::default()
        }
        .into()
    }

    fn studio_track() -> SavedTrack {
        let mut track = song(42);
        track.artist = "The Weeknd".into();
        track.title = "Blinding Lights".into();
        track.album = "After Hours".into();
        track.local_path = Some("studio.webm".into());
        track
    }

    #[test]
    fn radio_prefers_exact_video_and_never_confuses_known_recordings() {
        let mut index = DownloadIndex::default();
        let mut saved = studio_track();
        saved.youtube_id = Some("fHI8X4OXluQ".into());
        index.insert(&saved);
        let mut radio = saved.clone();
        radio.id = u64::MAX;
        radio.local_path = None;
        radio.youtube_id = Some("J7p4bzqLvCw".into());
        assert_eq!(index.for_radio(&radio), None);

        let mut old = studio_track();
        old.local_path = Some("legacy.m4a".into());
        index.insert(&old);
        assert_eq!(index.for_radio(&radio), Some("legacy.m4a"));
        radio.youtube_id = saved.youtube_id;
        assert_eq!(index.for_radio(&radio), Some("studio.webm"));
    }

    #[test]
    fn legacy_radio_matching_requires_artist_version_and_duration() {
        let mut index = DownloadIndex::default();
        let mut saved = studio_track();
        let mut radio = saved.clone();
        radio.youtube_id = Some("fHI8X4OXluQ".into());
        radio.local_path = None;
        radio.album.clear();
        for album in ["Ao Vivo", "Live at Wembley", "Acoustic Covers"] {
            saved.album = album.into();
            index.insert(&saved);
        }
        assert_eq!(index.for_radio(&radio), None);
        index.insert(&studio_track());
        radio.title = "Blinding Lights (Official Audio)".into();
        radio.artist = "THE WEEKND".into();
        radio.duration += 3;
        assert_eq!(index.for_radio(&radio), Some("studio.webm"));
        radio.duration += 1;
        assert_eq!(index.for_radio(&radio), None);
        radio.duration = saved.duration;
        radio.artist = "Loi".into();
        assert_eq!(index.for_radio(&radio), None);
        radio.artist = saved.artist;
        radio.title = "Blinding Lights (Live)".into();
        assert_eq!(index.for_radio(&radio), None);
        radio.title = "Blinding Lights (Cover)".into();
        assert_eq!(index.for_radio(&radio), None);
    }

    #[test]
    fn downloads_survive_without_favorites_and_are_deduplicated() {
        let mut lib = Library::default();
        let file = std::env::current_exe().unwrap();
        for id in [52, 3, 52] {
            lib.mark_downloaded(song(id), &file);
        }
        let mut restored: Library =
            serde_json::from_slice(&serde_json::to_vec(&lib).unwrap()).unwrap();
        restored.restore_downloads(Path::new("downloads"));
        assert!(restored.favorites.is_empty() && restored.playlists.is_empty());
        assert_eq!(restored.downloads.len(), 2);
        assert_eq!(restored.local_path(52), file.to_str());
        assert_eq!(restored.local_path(3), file.to_str());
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
            lib.mark_downloaded(song(id), &path);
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
        let mut downloaded = song(13);
        downloaded.local_path = Some(file.to_string_lossy().into_owned());
        let mut missing = song(14);
        missing.local_path = Some(file.join("missing").to_string_lossy().into_owned());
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
        let mut track = song(77);
        track.local_path = Some(path.to_string_lossy().into_owned());
        let mut lib = Library::default();
        lib.toggle_favorite(&track);
        lib.restore_downloads(&dir);
        let still_saved = lib.local_path(77).is_some();
        lib.mark_downloaded(track.clone(), &path);
        lib.restore_downloads(&dir);
        assert!(lib.local_path(77).is_none());
        assert!(path.exists(), "migration must not delete audio files");
        track.duration = 30;
        let short_song = is_legacy_preview(&path, &dir, &track);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        assert!(!still_saved && !short_song);
        assert!(lib.favorites[0].local_path.is_none());
    }
}
