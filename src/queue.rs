//! What plays next.
//!
//! The UI, notification and decoder all advance the same queue. The UI also
//! draws it. For that, it gets a copy in every frame, which shares all there is
//! and only counts references.
use crate::models::{Follow, Kind, Rest, SavedTrack};
use std::{collections::HashSet, sync::Arc};

#[derive(Clone, Default)]
pub struct QueueSnapshot {
    pub tracks: Arc<Vec<Arc<SavedTrack>>>,
    pub pos: usize,
    /// Where more of them come from.
    pub follow: Follow,
    pub fetching: bool,
    /// Taken out by the listener. They must not come back by themselves.
    removed: Arc<Vec<Arc<SavedTrack>>>,
    /// The track that the ones being fetched come after.
    seed: u64,
    /// The last track known of the playlist that the queue follows. It may be
    /// gone from the queue, and others may have been put after it.
    end: Option<Arc<SavedTrack>>,
    generation: u64,
    advance_pending: bool,
}

/// Look for tracks that come after another one.
pub struct Request {
    pub generation: u64,
    pub seed: Arc<SavedTrack>,
    pub follow: Follow,
}

/// What a request has found.
#[derive(Default)]
pub struct Found {
    /// The video that the seed turned out to be.
    pub video: Option<String>,
    pub tracks: Vec<Arc<SavedTrack>>,
    /// Where the page goes on after them.
    pub rest: Option<Rest>,
}

impl QueueSnapshot {
    pub fn replace(&mut self, mut tracks: Vec<Arc<SavedTrack>>, pos: usize, follow: Follow) {
        let mut pos = pos.min(tracks.len().saturating_sub(1));
        // A search page is a catalog of alternatives, never a playlist.
        if follow == Follow::Radio && !tracks.is_empty() {
            tracks = vec![tracks.swap_remove(pos)];
            pos = 0;
        }
        *self = Self {
            generation: self.generation.wrapping_add(1),
            end: tracks.last().map(Arc::clone),
            tracks: tracks.into(),
            pos,
            follow,
            ..Default::default()
        };
    }

    /// Whether anything can come after the current track.
    pub fn goes_on(&self) -> bool {
        self.next().is_some() || self.follow != Follow::Nothing
    }

    pub fn current(&self) -> Option<&Arc<SavedTrack>> {
        self.tracks.get(self.pos)
    }

    pub fn next(&self) -> Option<&Arc<SavedTrack>> {
        self.tracks.get(self.pos + 1)
    }

    /// Continue with a track chosen further down the queue.
    pub fn jump(&mut self, index: usize) -> Option<Arc<SavedTrack>> {
        let track = Arc::clone(self.tracks.get(index)?);
        self.pos = index;
        self.advance_pending = false;
        Some(track)
    }

    /// Put a track right after the current one. If it was going to play
    /// later, it moves up.
    pub fn play_next(&mut self, track: Arc<SavedTrack>) {
        let next = self.pos + 1;
        let tracks = Arc::make_mut(&mut self.tracks);
        if let Some(later) = tracks.iter().skip(next).position(|t| t.id == track.id) {
            tracks.remove(next + later);
        }
        tracks.insert(next.min(tracks.len()), track);
    }

    /// Take out a track that has not played yet.
    pub fn remove(&mut self, index: usize) {
        if index > self.pos && index < self.tracks.len() {
            let track = Arc::make_mut(&mut self.tracks).remove(index);
            Arc::make_mut(&mut self.removed).push(track);
        }
    }

    /// At the end of the queue a previous refill may have failed, or
    /// contained only duplicates. Retry on Next (or EOF), never in a loop.
    /// Mark the request in flight before step so it remembers the advance.
    pub fn request_step(&mut self, forward: bool) -> (Option<Arc<SavedTrack>>, Option<Request>) {
        let refill = if forward && self.next().is_none() {
            self.request_more()
        } else {
            None
        };
        (self.step(forward), refill)
    }

    pub fn step(&mut self, forward: bool) -> Option<Arc<SavedTrack>> {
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
        self.current().map(Arc::clone)
    }

    /// Refill the queue when fewer than three tracks are left. A radio goes on
    /// from the last one, and a page or a playlist from where it was.
    pub fn request_more(&mut self) -> Option<Request> {
        if self.fetching || self.tracks.len() > self.pos + 3 {
            return None;
        }
        let seed = match self.follow {
            Follow::Nothing => return None,
            Follow::List(_) | Follow::Page { .. } => self.end.as_ref()?,
            Follow::Radio => self.tracks.last()?,
        };
        self.fetching = true;
        self.seed = seed.id;
        Some(Request {
            generation: self.generation,
            seed: Arc::clone(seed),
            follow: self.follow.clone(),
        })
    }

    /// Add what has been found, or nothing if the search failed. Returns the
    /// track to go on with, if the queue was waiting for one.
    pub fn complete(&mut self, generation: u64, found: Option<Found>) -> Option<Arc<SavedTrack>> {
        if generation != self.generation || !self.fetching {
            return None;
        }
        self.fetching = false;
        let advance = std::mem::take(&mut self.advance_pending);
        let Found {
            video,
            tracks: found,
            rest,
        } = found?;
        let tracks = Arc::make_mut(&mut self.tracks);
        // Most of them had it from the start.
        if video.is_some()
            && let Some(track) = tracks.iter_mut().find(|t| t.id == self.seed)
            && track.youtube_id != video
        {
            Arc::make_mut(track).youtube_id = video;
        }
        let last = found.last();
        if let Follow::Page { .. } = self.follow {
            self.follow.advance(rest.as_ref());
        } else if last.is_none_or(|last| last.id == self.seed) {
            // That was all of it.
            self.follow = Follow::Nothing;
        }
        if let Some(last) = last {
            self.end = Some(Arc::clone(last));
        }
        // A radio of songs has other uploads and covers with the same title,
        // including the original search hit. Episodes and the songs of a
        // playlist are all wanted. Keep the provider's order.
        let radio = self.follow == Follow::Radio;
        let title = |track: &SavedTrack| track.title.trim().to_lowercase();
        let known = || tracks.iter().chain(self.removed.iter());
        let mut ids: HashSet<_> = known().filter_map(|t| t.youtube_id.as_deref()).collect();
        let mut titles = HashSet::new();
        if radio {
            titles.extend(known().map(|t| title(t)));
        }
        let new = found.iter().filter(|track| {
            let id = track.youtube_id.as_deref();
            id.is_some_and(|id| ids.insert(id))
                && (!radio || titles.insert(title(track)) || track.kind == Kind::Episode)
        });
        let new: Vec<_> = new.map(Arc::clone).collect();
        tracks.extend(new);
        if advance { self.step(true) } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::video_key;
    fn rec(title: &str, artist: &str, id: &str) -> Arc<SavedTrack> {
        Arc::new(SavedTrack {
            id: video_key(id),
            title: title.into(),
            artist: artist.into(),
            youtube_id: Some(id.into()),
            duration: 200,
            ..Default::default()
        })
    }
    fn search() -> Vec<Arc<SavedTrack>> {
        vec![
            rec("Blinding Lights", "The Weeknd", "J7p4bzqLvCw"),
            rec("Blinding Lights", "Loi", "abcdefghijk"),
        ]
    }

    fn answer(
        q: &mut QueueSnapshot,
        request: &Request,
        items: Vec<Arc<SavedTrack>>,
    ) -> Option<Arc<SavedTrack>> {
        let video = request.seed.youtube_id.clone();
        let found = Found {
            video: video.or(Some("foundvideo0".into())),
            tracks: items,
            rest: None,
        };
        q.complete(request.generation, Some(found))
    }

    #[test]
    fn search_uses_radio_even_if_next_is_tapped_during_loading() {
        let mut q = QueueSnapshot::default();
        q.replace(search(), 0, Follow::Radio);
        let request = q.request_more().unwrap();
        assert!(q.step(true).is_none());
        let next = answer(
            &mut q,
            &request,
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
        q.replace(search(), 1, Follow::Radio);
        let request = q.request_more().unwrap();
        assert_eq!(request.seed.artist, "Loi");
        q.replace(search(), 0, Follow::Nothing);
        answer(&mut q, &request, vec![rec("Stale", "A", "12345678901")]);
        assert!(q.request_more().is_none());
        assert_eq!(q.step(true).unwrap().artist, "Loi");
        assert!(q.step(true).is_none());
    }

    #[test]
    fn choosing_a_track_skips_the_ones_before_it() {
        let mut q = QueueSnapshot::default();
        q.replace(search(), 0, Follow::Radio);
        let request = q.request_more().unwrap();
        // Waiting for the first recommendations when the listener chooses.
        assert!(q.step(true).is_none());
        assert_eq!(q.jump(0).unwrap().title, "Blinding Lights");
        let songs = ["Starboy", "Save Your Tears", "After Hours"];
        let songs = (0..)
            .zip(songs)
            .map(|(i, title)| rec(title, "The Weeknd", &format!("{i:011}")));
        let advance = answer(&mut q, &request, songs.collect());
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
        q.replace(search(), 0, Follow::Radio);
        let request = q.request_more().unwrap();
        // The queue changes while its recommendations are on the way.
        let mut chosen = rec("Evidências", "Chitãozinho & Xororó", "abcdefghij0");
        Arc::make_mut(&mut chosen).youtube_id = None;
        q.play_next(Arc::clone(&chosen));
        answer(
            &mut q,
            &request,
            vec![
                rec("Starboy", "The Weeknd", "12345678901"),
                rec("Save Your Tears", "The Weeknd", "12345678902"),
            ],
        );
        assert_eq!(q.tracks[0].youtube_id, request.seed.youtube_id);
        assert_eq!(q.next(), Some(&chosen), "not the recording of the seed");
        q.play_next(Arc::clone(&q.tracks[3]));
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
        q.replace(search(), 0, Follow::Radio);
        let songs = |range: std::ops::Range<u32>| {
            range
                .map(|i| rec(&format!("Song {i}"), "The Weeknd", &format!("{i:011}")))
                .collect::<Vec<_>>()
        };
        let request = q.request_more().unwrap();
        answer(&mut q, &request, songs(1..5));
        // What plays or already played stays.
        q.step(true);
        for index in [0, 1, 9] {
            q.remove(index);
        }
        assert_eq!(q.tracks.len(), 5);
        assert!(q.request_more().is_none(), "three songs are enough");
        q.remove(3);
        let request = q.request_more().unwrap();
        assert_eq!(request.seed.title, "Song 4");
        q.remove(3);
        answer(&mut q, &request, songs(2..7));
        let titles: Vec<_> = q.tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Blinding Lights", "Song 1", "Song 2", "Song 5", "Song 6"]
        );
        assert_eq!(q.current().unwrap().title, "Song 1");
        // A new choice of the listener starts from nothing.
        q.replace(search(), 0, Follow::Radio);
        let request = q.request_more().unwrap();
        answer(&mut q, &request, songs(3..4));
        assert_eq!(q.next().unwrap().title, "Song 3");
    }

    #[test]
    fn unavailable_radio_stops_instead_of_playing_search_results() {
        let mut q = QueueSnapshot::default();
        q.replace(search(), 0, Follow::Radio);
        let request = q.request_more().unwrap();
        q.complete(request.generation, None);
        assert!(!q.fetching && q.step(true).is_none());
        assert_eq!(q.tracks.len(), 1);
    }

    #[test]
    fn next_retries_a_failed_radio_request_once_and_uses_the_same_seed() {
        let mut q = QueueSnapshot::default();
        q.replace(search(), 0, Follow::Radio);
        let request = q.request_more().unwrap();
        q.complete(request.generation, None);
        let (track, retry) = q.request_step(true);
        assert!(track.is_none());
        let request = retry.unwrap();
        assert_eq!(request.seed.youtube_id.as_deref(), Some("J7p4bzqLvCw"));
        let (track, duplicate) = q.request_step(true);
        assert!(track.is_none() && duplicate.is_none());
        let next = answer(
            &mut q,
            &request,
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
        q.replace(search(), 0, Follow::Radio);
        let request = q.request_more().unwrap();
        answer(
            &mut q,
            &request,
            vec![rec("Starboy", "The Weeknd", "12345678901")],
        );
        assert!(q.request_step(true).0.is_some());
        let request = q.request_step(true).1.unwrap();
        assert_eq!(q.request_step(false).0.unwrap().title, "Blinding Lights");
        assert!(
            answer(
                &mut q,
                &request,
                vec![rec("Save Your Tears", "The Weeknd", "12345678902")]
            )
            .is_none()
        );
        assert_eq!(q.pos, 0);
        assert_eq!(q.next().unwrap().title, "Starboy");
        q.replace(search(), 1, Follow::Nothing);
        assert!(q.request_step(true).1.is_none());
        assert!(!q.fetching);
    }

    #[test]
    fn a_playlist_goes_on_to_its_end() {
        let episode = |i: u32| {
            // Some have the same name every week.
            let mut episode = rec("Notícias da semana", "Podcast", &format!("{i:011}"));
            Arc::make_mut(&mut episode).kind = Kind::Episode;
            episode
        };
        let episodes = |range: std::ops::Range<u32>| range.map(episode).collect::<Vec<_>>();
        let list = Follow::List("PLepisodes".into());
        let mut q = QueueSnapshot::default();
        q.replace(episodes(1..11), 2, list.clone());
        assert_eq!(q.tracks.len(), 10, "the ones before it are still there");
        assert!(q.request_more().is_none() && q.goes_on());
        q.jump(8);
        // Neither a song that the listener adds nor the loss of the last
        // episode changes where the playlist goes on.
        q.play_next(rec("Evidências", "Chitãozinho & Xororó", "abcdefghij0"));
        q.remove(10);
        let request = q.request_more().unwrap();
        assert_eq!((request.seed.id, &request.follow), (episode(10).id, &list));
        // Without a connection it is only late.
        q.complete(request.generation, None);
        assert_eq!(q.request_step(true).0.unwrap().title, "Evidências");
        assert!(q.step(true).is_none() && q.goes_on());
        let request = q.request_step(true).1.unwrap();
        let next = answer(&mut q, &request, episodes(11..13));
        assert_eq!(next.unwrap().id, episode(11).id);
        let request = q.request_more().unwrap();
        assert_eq!(request.seed.id, episode(12).id);
        answer(&mut q, &request, Vec::new());
        assert_eq!(q.step(true).unwrap().id, episode(12).id);
        assert!(!q.goes_on() && q.request_step(true).1.is_none());
    }

    #[test]
    fn a_podcast_goes_on_in_the_order_of_its_page() {
        let episodes = |range: std::ops::Range<u32>| {
            let episode = |i| rec("Conversa", "Podcast", &format!("{i:011}"));
            range.map(episode).collect::<Vec<_>>()
        };
        let rest = |token: &str| Rest {
            service: "browse",
            token: token.into(),
        };
        let page = |token| Follow::Page {
            rest: rest(token),
            common: Arc::default(),
        };
        let mut q = QueueSnapshot::default();
        q.replace(episodes(1..21), 19, page("a"));
        for (token, range, next) in [("a", 21..41, Some(rest("b"))), ("b", 41..42, None)] {
            let (none, request) = q.request_step(true);
            let request = request.unwrap();
            assert!(none.is_none() && request.follow == page(token));
            let first = range.start;
            let found = Found {
                tracks: episodes(range),
                rest: next,
                ..Default::default()
            };
            let next = q.complete(request.generation, Some(found)).unwrap();
            assert_eq!(next.id, episodes(first..first + 1)[0].id);
            q.jump(q.tracks.len() - 1);
        }
        assert_eq!(q.tracks.len(), 41);
        assert!(!q.goes_on());
    }

    #[test]
    fn nothing_comes_after_the_last_episode_of_a_podcast() {
        let mut q = QueueSnapshot::default();
        q.replace(search(), 0, Follow::Radio);
        let (_, request) = q.request_step(true);
        assert!(q.goes_on());
        assert!(answer(&mut q, &request.unwrap(), Vec::new()).is_none());
        assert!(!q.goes_on() && q.request_step(true).1.is_none());
    }
}
