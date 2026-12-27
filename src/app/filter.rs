//! Finds songs in a list of the library while the listener types.

use crate::models::{Seen, Tracks};
use crate::youtube::{add_normalized, normalize_into};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct Filter {
    /// As typed.
    pub(super) text: String,
    /// The same as it is looked for.
    wanted: String,
    draft: String,
    /// The list that was looked through. Everything below is about this one.
    tracks: Seen,
    /// What its songs are found by, one behind another. Folding accents takes
    /// longer than searching, so it happens only once.
    words: String,
    /// Where the words of each song end.
    ends: Vec<usize>,
    /// Those that were found, by their places in the list.
    places: Arc<Vec<usize>>,
}

impl Filter {
    /// The words of the list stay, for the next search in it.
    pub(super) fn clear(&mut self) {
        self.text.clear();
    }

    /// Whether the list shows only some of its songs.
    pub(super) fn is_active(&self) -> bool {
        !self.text.is_empty()
    }

    /// The places of the songs that have every typed word in their title,
    /// artist or album. `None` without anything to look for. It looks again
    /// only for other words or in another list.
    pub(super) fn find(&mut self, tracks: &Tracks) -> Option<Arc<Vec<usize>>> {
        normalize_into(self.text.chars(), &mut self.draft);
        if self.draft.is_empty() {
            return None;
        }
        let is_new = self.tracks.is_new(tracks);
        if is_new {
            self.words.clear();
            self.ends.clear();
            for track in tracks.iter() {
                let [title, artist, album] =
                    [&track.title, &track.artist, &track.album].map(|text| text.chars());
                let words = title.chain([' ']).chain(artist).chain([' ']).chain(album);
                add_normalized(words, &mut self.words);
                self.ends.push(self.words.len());
            }
        }
        if is_new || self.draft != self.wanted {
            std::mem::swap(&mut self.draft, &mut self.wanted);
            let mut start = 0;
            let songs = self.ends.iter().map(|end| {
                let song = &self.words[start..*end];
                start = *end;
                song
            });
            let wanted = self.wanted.split(' ');
            let fits = |song: &str| wanted.clone().all(|word| song.contains(word));
            let places = Arc::make_mut(&mut self.places);
            places.clear();
            places.extend(
                songs
                    .enumerate()
                    .filter(|(_, song)| fits(song))
                    .map(|(i, _)| i),
            );
        }
        Some(Arc::clone(&self.places))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{SavedTrack, own};

    fn song(id: u64, title: &str, artist: &str, album: &str) -> Arc<SavedTrack> {
        Arc::new(SavedTrack {
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            ..crate::models::DzTrack {
                id,
                ..Default::default()
            }
            .into()
        })
    }

    #[test]
    fn finds_what_a_listener_would_type() {
        let mut songs = Arc::new(vec![
            song(1, "Ressaca De Frieza (Ao Vivo)", "Bruno & Marrone", "Bar"),
            song(2, "Coração Bobo", "Alceu Valença", "Vivo!"),
            song(3, "Halo", "Beyoncé", "I Am... Sasha Fierce"),
            song(4, "夜に駆ける", "YOASOBI", "THE BOOK"),
        ]);
        let mut filter = Filter::default();
        assert_eq!(filter.find(&songs), None);
        for (text, expected) in [
            ("coracao", vec![1]),
            ("CORAÇÃO", vec![1]),
            // Words from anywhere, in any order, the last one incomplete.
            ("marrone fri", vec![0]),
            ("vivo", vec![0, 1]),
            ("  beyonce,  halo ", vec![2]),
            ("駆ける", vec![3]),
            ("vivo halo", vec![]),
        ] {
            filter.text = text.into();
            assert_eq!(filter.find(&songs), Some(expected.into()), "{text}");
        }
        // Nothing but signs is nothing to look for.
        filter.text = " !".into();
        assert_eq!(filter.find(&songs), None);
        // The list changes while it is on the screen, and nobody copies it.
        filter.text = "vivo".into();
        assert_eq!(filter.find(&songs), Some(vec![0, 1].into()));
        let first = songs.as_ptr();
        own(&mut songs, 0).remove(0);
        assert_eq!(songs.as_ptr(), first);
        assert_eq!(filter.find(&songs), Some(vec![0].into()));
        // What was found is still there for the next frame.
        let found = filter.find(&songs).unwrap();
        assert!(Arc::ptr_eq(&found, &filter.find(&songs).unwrap()));
        filter.text = "VIVO ".into();
        assert!(Arc::ptr_eq(&found, &filter.find(&songs).unwrap()));
        // Whoever has it keeps it as it was.
        filter.text = "halo".into();
        assert_eq!(filter.find(&songs), Some(vec![1].into()));
        assert_eq!(*found, [0]);
    }
}
