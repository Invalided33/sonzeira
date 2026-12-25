//! Finds songs in a list of the library while the listener types.

use crate::models::SavedTrack;
use crate::youtube::normalize;
use std::sync::Arc;

#[derive(Default)]
pub(super) struct Filter {
    /// As typed.
    pub(super) text: String,
    /// The songs of the list by id, and the words that each one is found by.
    /// Folding accents takes longer than searching, so it happens only once.
    list: Vec<(u64, String)>,
}

impl Filter {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Whether the list shows only some of its songs.
    pub(super) fn is_active(&self) -> bool {
        !self.text.is_empty()
    }

    /// The places of the songs that have every typed word in their title,
    /// artist or album. `None` without anything to look for.
    pub(super) fn find(&mut self, tracks: &[Arc<SavedTrack>]) -> Option<Vec<usize>> {
        let text = normalize(&self.text);
        if text.is_empty() {
            return None;
        }
        if !self
            .list
            .iter()
            .map(|song| song.0)
            .eq(tracks.iter().map(|t| t.id))
        {
            let words = |t: &SavedTrack| normalize(&[&*t.title, &t.artist, &t.album].join(" "));
            self.list = tracks.iter().map(|t| (t.id, words(t))).collect();
        }
        let found = |song: &str| text.split(' ').all(|word| song.contains(word));
        let places = self.list.iter().enumerate();
        Some(
            places
                .filter(|(_, song)| found(&song.1))
                .map(|(i, _)| i)
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut songs = vec![
            song(1, "Ressaca De Frieza (Ao Vivo)", "Bruno & Marrone", "Bar"),
            song(2, "Coração Bobo", "Alceu Valença", "Vivo!"),
            song(3, "Halo", "Beyoncé", "I Am... Sasha Fierce"),
            song(4, "夜に駆ける", "YOASOBI", "THE BOOK"),
        ];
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
            assert_eq!(filter.find(&songs), Some(expected), "{text}");
        }
        // Nothing but signs is nothing to look for.
        filter.text = " !".into();
        assert_eq!(filter.find(&songs), None);
        // The list changes while it is on the screen.
        filter.text = "vivo".into();
        songs.remove(0);
        assert_eq!(filter.find(&songs), Some(vec![0]));
    }
}
