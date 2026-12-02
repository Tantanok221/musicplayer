//! Songs chosen by sound: Instant Mix, Artist Radio, and continuing a queue
//! that is about to run out. The server picks the songs (AudioMuse-AI through
//! Navidrome's plugin, or its usual similar-songs agent); this decides what to
//! play and when to ask.
use crate::model::{PlaybackSnapshot, Track};
use std::{collections::HashSet, sync::Arc};

/// Songs asked for when starting an Instant Mix or Artist Radio.
pub const MIX_SIZE: usize = 50;
/// Songs asked for when the queue is about to run out.
pub const CONTINUATION_SIZE: usize = 25;

/// What a requested mix starts from.
#[derive(Clone, Debug)]
pub enum MixKind {
    /// The song itself, when the library has it, plays first.
    Instant(Option<Arc<Track>>),
    Radio,
}
impl MixKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Instant(_) => "Instant Mix",
            Self::Radio => "Artist Radio",
        }
    }
    /// The queue to play: the seed first, then each similar song once.
    /// Empty when the server found nothing besides the seed.
    pub fn queue(&self, similar: Vec<Arc<Track>>) -> Vec<Arc<Track>> {
        let seed = match self {
            Self::Instant(seed) => seed.clone(),
            Self::Radio => None,
        };
        let mut seen = HashSet::new();
        if let Some(seed) = &seed {
            seen.insert(seed.id.clone());
        }
        let similar = similar
            .into_iter()
            .filter(|track| seen.insert(track.id.clone()))
            .collect::<Vec<_>>();
        if similar.is_empty() {
            return similar;
        }
        seed.into_iter().chain(similar).collect()
    }
}

/// The last queued song started playing: songs like it can follow.
#[derive(Clone, Debug, PartialEq)]
pub struct Ending {
    pub seed: String,
    pub revision: u64,
}
impl Ending {
    /// Whether the queue is still the one that asked: same edit revision, and
    /// the seed is still the last entry and current.
    pub fn current(&self, snapshot: &PlaybackSnapshot) -> bool {
        snapshot.queue_revision == self.revision
            && snapshot
                .index
                .is_some_and(|i| i + 1 == snapshot.queue.len())
            && snapshot.queue.last().is_some_and(|t| t.id == self.seed)
    }
    /// Similar songs not already queued, each once, in the server's order.
    pub fn additions(
        &self,
        similar: Vec<Arc<Track>>,
        snapshot: &PlaybackSnapshot,
    ) -> Vec<Arc<Track>> {
        let mut seen = snapshot
            .queue
            .iter()
            .map(|track| track.id.clone())
            .collect::<HashSet<_>>();
        similar
            .into_iter()
            .filter(|track| seen.insert(track.id.clone()))
            .collect()
    }
}

/// Notices the last queued song starting, once per queue and entry.
#[derive(Default)]
pub struct QueueEnd {
    asked: Option<(u64, u64)>,
}
impl QueueEnd {
    pub fn observe(&mut self, snapshot: &PlaybackSnapshot) -> Option<Ending> {
        let index = snapshot.index?;
        let track = snapshot.track.as_ref()?;
        if !snapshot.playing || index + 1 != snapshot.queue.len() {
            return None;
        }
        let entry = snapshot.queue_ids.get(index).copied().unwrap_or_default();
        let key = (snapshot.queue_revision, entry);
        if self.asked == Some(key) {
            return None;
        }
        self.asked = Some(key);
        Some(Ending {
            seed: track.id.clone(),
            revision: snapshot.queue_revision,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> Arc<Track> {
        Arc::new(Track {
            id: id.into(),
            ..Default::default()
        })
    }

    fn ids(tracks: &[Arc<Track>]) -> Vec<&str> {
        tracks.iter().map(|t| t.id.as_str()).collect()
    }

    fn snapshot(queue: &[&str], index: usize, playing: bool, revision: u64) -> PlaybackSnapshot {
        let queue = queue.iter().map(|id| track(id)).collect::<Vec<_>>();
        PlaybackSnapshot {
            track: queue.get(index).cloned(),
            queue_ids: Arc::new((1..=queue.len() as u64).collect()),
            queue: Arc::new(queue),
            index: Some(index),
            playing,
            queue_revision: revision,
            ..Default::default()
        }
    }

    #[test]
    fn instant_mix_plays_the_seed_once_then_each_match_once() {
        let kind = MixKind::Instant(Some(track("a")));
        let queue = kind.queue(vec![track("b"), track("a"), track("c"), track("b")]);
        assert_eq!(ids(&queue), ["a", "b", "c"]);
    }

    #[test]
    fn a_mix_with_only_the_seed_is_empty() {
        assert!(
            MixKind::Instant(Some(track("a")))
                .queue(vec![track("a")])
                .is_empty()
        );
        assert!(MixKind::Radio.queue(vec![]).is_empty());
        assert_eq!(ids(&MixKind::Instant(None).queue(vec![track("b")])), ["b"]);
    }

    #[test]
    fn the_last_song_starting_asks_once_per_queue() {
        let mut end = QueueEnd::default();
        assert_eq!(end.observe(&snapshot(&["a", "b"], 0, true, 1)), None);
        assert_eq!(end.observe(&snapshot(&["a", "b"], 1, false, 1)), None);
        let ending = end.observe(&snapshot(&["a", "b"], 1, true, 1)).unwrap();
        assert_eq!(
            ending,
            Ending {
                seed: "b".into(),
                revision: 1
            }
        );
        assert_eq!(end.observe(&snapshot(&["a", "b"], 1, true, 1)), None);
        assert!(end.observe(&snapshot(&["a", "b"], 1, true, 2)).is_some());
    }

    #[test]
    fn songs_for_a_changed_queue_are_stale_and_queued_songs_are_skipped() {
        let ending = Ending {
            seed: "b".into(),
            revision: 3,
        };
        assert!(ending.current(&snapshot(&["a", "b"], 1, true, 3)));
        assert!(!ending.current(&snapshot(&["a", "b"], 1, true, 4)));
        assert!(!ending.current(&snapshot(&["a", "b"], 0, true, 3)));
        assert!(!ending.current(&snapshot(&["b", "a"], 1, true, 3)));
        let additions = ending.additions(
            vec![track("a"), track("c"), track("b"), track("c")],
            &snapshot(&["a", "b"], 1, true, 3),
        );
        assert_eq!(ids(&additions), ["c"]);
    }
}
