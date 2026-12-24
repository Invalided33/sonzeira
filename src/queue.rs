//! What plays next.
//!
//! The UI, notification and decoder all advance the same queue.
use crate::{models::SavedTrack, youtube::Recommendation};
use std::{collections::HashSet, sync::Arc};

#[derive(Clone, Default)]
pub struct QueueSnapshot {
    pub tracks: Arc<[SavedTrack]>,
    pub pos: usize,
    pub radio: bool,
    pub fetching: bool,
    /// Taken out by the listener. The radio must not suggest them again.
    removed: Arc<Vec<SavedTrack>>,
    /// The track that the recommendations being fetched start from.
    seed: u64,
    generation: u64,
    advance_pending: bool,
}

impl QueueSnapshot {
    pub fn replace(&mut self, mut tracks: Vec<SavedTrack>, pos: usize, radio: bool) {
        let pos = pos.min(tracks.len().saturating_sub(1));
        // A search page is a catalog of alternatives, never a playlist.
        if radio && !tracks.is_empty() {
            let seed = tracks.swap_remove(pos);
            tracks = vec![seed];
        }
        *self = Self {
            generation: self.generation.wrapping_add(1),
            tracks: tracks.into(),
            pos: if radio { 0 } else { pos },
            radio,
            ..Default::default()
        };
    }

    pub fn current(&self) -> Option<&SavedTrack> {
        self.tracks.get(self.pos)
    }

    pub fn next(&self) -> Option<&SavedTrack> {
        self.tracks.get(self.pos + 1)
    }

    /// Continue with a track chosen further down the queue.
    pub fn jump(&mut self, index: usize) -> Option<SavedTrack> {
        let track = self.tracks.get(index)?.clone();
        self.pos = index;
        self.advance_pending = false;
        Some(track)
    }

    /// Put a track right after the current one. If it was going to play
    /// later, it moves up.
    pub fn play_next(&mut self, track: SavedTrack) {
        let next = self.pos + 1;
        let mut tracks = self.tracks.to_vec();
        if let Some(later) = tracks.iter().skip(next).position(|t| t.id == track.id) {
            tracks.remove(next + later);
        }
        tracks.insert(next.min(tracks.len()), track);
        self.tracks = tracks.into();
    }

    /// Take out a track that has not played yet.
    pub fn remove(&mut self, index: usize) {
        if index > self.pos && index < self.tracks.len() {
            let mut tracks = self.tracks.to_vec();
            Arc::make_mut(&mut self.removed).push(tracks.remove(index));
            self.tracks = tracks.into();
        }
    }

    /// At the end of a radio queue a previous refill may have failed, or
    /// contained only duplicates. Retry on Next (or EOF), never in a loop.
    /// Mark the request in flight before step so it remembers the advance.
    pub fn request_step(
        &mut self,
        forward: bool,
    ) -> (Option<SavedTrack>, Option<(u64, SavedTrack)>) {
        let refill = if forward && self.next().is_none() {
            self.request_radio()
        } else {
            None
        };
        (self.step(forward), refill)
    }

    pub fn step(&mut self, forward: bool) -> Option<SavedTrack> {
        self.advance_pending = false;
        if forward {
            if self.next().is_none() {
                self.advance_pending = self.fetching;
                return None;
            }
            self.pos += 1;
        } else {
            self.pos = self.pos.checked_sub(1)?;
        }
        self.current().cloned()
    }

    /// Initially use the selected recording. Refill from the last video
    /// when fewer than three unplayed recommendations remain.
    pub fn request_radio(&mut self) -> Option<(u64, SavedTrack)> {
        if !self.radio || self.fetching || self.tracks.len() > self.pos + 3 {
            return None;
        }
        let seed = self.tracks.last()?.clone();
        self.fetching = true;
        self.seed = seed.id;
        Some((self.generation, seed))
    }

    pub fn complete_radio(
        &mut self,
        generation: u64,
        seed: Option<String>,
        items: Vec<Recommendation>,
    ) -> Option<SavedTrack> {
        if generation != self.generation || !self.fetching {
            return None;
        }
        self.fetching = false;
        let mut tracks = self.tracks.to_vec();
        if let (Some(track), Some(video)) = (tracks.iter_mut().find(|t| t.id == self.seed), seed) {
            track.youtube_id = Some(video);
        }
        let known = || tracks.iter().chain(self.removed.iter());
        let mut ids: HashSet<_> = known().filter_map(|t| t.youtube_id.clone()).collect();
        let mut titles: HashSet<_> = known().map(|t| t.title.trim().to_lowercase()).collect();
        for item in items {
            // Skip alternate uploads and same-title covers, including the
            // original search hit. Keep the provider's order otherwise.
            if !ids.insert(item.video_id.clone())
                || !titles.insert(item.title.trim().to_lowercase())
            {
                continue;
            }
            tracks.push(item.into());
        }
        self.tracks = tracks.into();
        if std::mem::take(&mut self.advance_pending) {
            return self.step(true);
        }
        None
    }
}

impl From<Recommendation> for SavedTrack {
    fn from(item: Recommendation) -> Self {
        // Stable local key for favorites and downloads. Reserve the high
        // bit to keep radio recordings separate from Deezer identifiers.
        let key = item.video_id.bytes().fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
        });
        Self {
            id: key | (1u64 << 63),
            title: item.title,
            artist: item.artist,
            cover: item.cover,
            duration: item.duration_secs,
            youtube_id: Some(item.video_id),
            album: item.album,
            album_id: 0,
            artist_id: 0,
            explicit: false,
            local_path: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rec(title: &str, artist: &str, id: &str) -> Recommendation {
        Recommendation {
            title: title.into(),
            artist: artist.into(),
            video_id: id.into(),
            album: String::new(),
            cover: None,
            duration_secs: 200,
        }
    }
    fn search() -> Vec<SavedTrack> {
        vec![
            rec("Blinding Lights", "The Weeknd", "J7p4bzqLvCw").into(),
            rec("Blinding Lights", "Loi", "abcdefghijk").into(),
        ]
    }
    #[test]
    fn search_uses_radio_even_if_next_is_tapped_during_loading() {
        let mut q = QueueSnapshot::default();
        q.replace(search(), 0, true);
        let (generation, seed) = q.request_radio().unwrap();
        assert!(q.step(true).is_none());
        let next = q
            .complete_radio(
                generation,
                seed.youtube_id,
                vec![
                    rec("Blinding Lights", "Loi", "abcdefghijk"),
                    rec("Starboy", "The Weeknd", "12345678901"),
                    rec("Duplicate", "Other", "12345678901"),
                    rec("Save Your Tears", "The Weeknd", "12345678902"),
                ],
            )
            .unwrap();
        assert_eq!(next.title, "Starboy");
        assert_eq!(next.youtube_id.as_deref(), Some("12345678901"));
        assert_eq!(q.next().unwrap().title, "Save Your Tears");
        assert_eq!(q.step(false).unwrap().artist, "The Weeknd");
    }

    #[test]
    fn explicit_queues_ignore_old_radio_results_and_keep_order() {
        let mut q = QueueSnapshot::default();
        q.replace(search(), 1, true);
        let (generation, seed) = q.request_radio().unwrap();
        assert_eq!(seed.artist, "Loi");
        q.replace(search(), 0, false);
        q.complete_radio(generation, None, vec![rec("Stale", "A", "12345678901")]);
        assert!(q.request_radio().is_none());
        assert_eq!(q.step(true).unwrap().artist, "Loi");
        assert!(q.step(true).is_none());
    }

    #[test]
    fn choosing_a_track_skips_the_ones_before_it() {
        let mut q = QueueSnapshot::default();
        q.replace(search(), 0, true);
        let (generation, seed) = q.request_radio().unwrap();
        // Waiting for the first recommendations when the listener chooses.
        assert!(q.step(true).is_none());
        assert_eq!(q.jump(0).unwrap().title, "Blinding Lights");
        let songs = ["Starboy", "Save Your Tears", "After Hours"];
        let songs = (0..)
            .zip(songs)
            .map(|(i, title)| rec(title, "The Weeknd", &format!("{i:011}")));
        let advance = q.complete_radio(generation, seed.youtube_id, songs.collect());
        assert!(advance.is_none(), "a choice cancels a pending Next");
        assert_eq!(q.jump(2).unwrap().title, "Save Your Tears");
        assert_eq!(q.next().unwrap().title, "After Hours");
        assert_eq!(q.step(false).unwrap().title, "Starboy");
        assert!(q.jump(4).is_none());
        assert_eq!(q.pos, 1);
    }

    #[test]
    fn a_track_put_next_keeps_the_rest_of_the_queue() {
        let mut q = QueueSnapshot::default();
        q.replace(search(), 0, true);
        let (generation, seed) = q.request_radio().unwrap();
        // The queue changes while its recommendations are on the way.
        let chosen: SavedTrack = rec("Evidências", "Chitãozinho & Xororó", "abcdefghij0").into();
        let chosen = SavedTrack {
            youtube_id: None,
            ..chosen
        };
        q.play_next(chosen.clone());
        q.complete_radio(
            generation,
            seed.youtube_id.clone(),
            vec![
                rec("Starboy", "The Weeknd", "12345678901"),
                rec("Save Your Tears", "The Weeknd", "12345678902"),
            ],
        );
        assert_eq!(q.tracks[0].youtube_id, seed.youtube_id);
        assert_eq!(q.next(), Some(&chosen), "not the recording of the seed");
        q.play_next(q.tracks[3].clone());
        let titles: Vec<_> = q.tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Blinding Lights",
                "Save Your Tears",
                "Evidências",
                "Starboy"
            ]
        );
        assert_eq!(q.pos, 0);
    }

    #[test]
    fn a_removed_track_does_not_come_back_with_the_radio() {
        let mut q = QueueSnapshot::default();
        q.replace(search(), 0, true);
        let songs = |range: std::ops::Range<u32>| {
            range
                .map(|i| rec(&format!("Song {i}"), "The Weeknd", &format!("{i:011}")))
                .collect::<Vec<_>>()
        };
        let (generation, seed) = q.request_radio().unwrap();
        q.complete_radio(generation, seed.youtube_id, songs(1..5));
        // What plays or already played stays.
        q.step(true);
        for index in [0, 1, 9] {
            q.remove(index);
        }
        assert_eq!(q.tracks.len(), 5);
        assert!(q.request_radio().is_none(), "three songs are enough");
        q.remove(3);
        let (generation, seed) = q.request_radio().unwrap();
        assert_eq!(seed.title, "Song 4");
        q.remove(3);
        q.complete_radio(generation, seed.youtube_id, songs(2..7));
        let titles: Vec<_> = q.tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Blinding Lights", "Song 1", "Song 2", "Song 5", "Song 6"]
        );
        assert_eq!(q.current().unwrap().title, "Song 1");
        // A new choice of the listener starts from nothing.
        q.replace(search(), 0, true);
        let (generation, seed) = q.request_radio().unwrap();
        q.complete_radio(generation, seed.youtube_id, songs(3..4));
        assert_eq!(q.next().unwrap().title, "Song 3");
    }

    #[test]
    fn unavailable_radio_stops_instead_of_playing_search_results() {
        let mut q = QueueSnapshot::default();
        q.replace(search(), 0, true);
        let (generation, _) = q.request_radio().unwrap();
        q.complete_radio(generation, None, vec![]);
        assert!(!q.fetching && q.step(true).is_none());
        assert_eq!(q.tracks.len(), 1);
    }

    #[test]
    fn next_retries_a_failed_radio_request_once_and_uses_the_same_seed() {
        let mut q = QueueSnapshot::default();
        q.replace(search(), 0, true);
        let (generation, _) = q.request_radio().unwrap();
        q.complete_radio(generation, None, vec![]);
        let (track, retry) = q.request_step(true);
        assert!(track.is_none());
        let (generation, seed) = retry.unwrap();
        assert_eq!(seed.youtube_id.as_deref(), Some("J7p4bzqLvCw"));
        let (track, duplicate) = q.request_step(true);
        assert!(track.is_none() && duplicate.is_none());
        let next = q
            .complete_radio(
                generation,
                seed.youtube_id,
                vec![
                    rec("Save Your Tears", "The Weeknd", "12345678902"),
                    rec("Starboy", "The Weeknd", "12345678901"),
                ],
            )
            .unwrap();
        assert_eq!(next.title, "Save Your Tears");
        assert_eq!(q.pos, 1);
        assert!(!q.fetching);
    }

    #[test]
    fn previous_cancels_an_advance_while_waiting_for_refill() {
        let mut q = QueueSnapshot::default();
        q.replace(search(), 0, true);
        let (generation, seed) = q.request_radio().unwrap();
        q.complete_radio(
            generation,
            seed.youtube_id,
            vec![rec("Starboy", "The Weeknd", "12345678901")],
        );
        assert!(q.request_step(true).0.is_some());
        let (generation, seed) = q.request_step(true).1.unwrap();
        assert_eq!(q.request_step(false).0.unwrap().title, "Blinding Lights");
        assert!(
            q.complete_radio(
                generation,
                seed.youtube_id,
                vec![rec("Save Your Tears", "The Weeknd", "12345678902")]
            )
            .is_none()
        );
        assert_eq!(q.pos, 0);
        assert_eq!(q.next().unwrap().title, "Starboy");
        q.replace(search(), 1, false);
        assert!(q.request_step(true).1.is_none());
        assert!(!q.fetching);
    }
}
