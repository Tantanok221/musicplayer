//! Production paused actor, with no audio-device or OS media-control adapters.
use proptest::prelude::*;
use sonora::{
    model::{PlaybackSnapshot, Preferences, Track},
    playback::{
        Placement, PlayerCommand, QueueEdit,
        test_support::{ListeningPlayer, OutputPlayer, PausedPlayer},
    },
};
use std::{sync::Arc, time::Duration};

const WAIT: Duration = Duration::from_secs(5);

#[test]
fn late_previous_listen_progress_does_not_duplicate_scrobbles() {
    let mut player = ListeningPlayer::start(WAIT).unwrap();
    for _ in 0..20 {
        let previous = player
            .restart(PlayerCommand::Replace(tracks(&["previous"]), 0), WAIT)
            .unwrap();
        assert_eq!(player.progress(50., WAIT).unwrap().len(), 1);
        let current = player
            .restart(PlayerCommand::Replace(tracks(&["current"]), 0), WAIT)
            .unwrap();
        assert_eq!(player.progress(60., WAIT).unwrap().len(), 2);
        let reports = player.previous_progress(10., WAIT).unwrap();
        assert_eq!(reports.len(), 1);
        assert!(reports[0].submission);
        assert_eq!(reports[0].id, previous);
        assert!(player.previous_progress(60., WAIT).unwrap().is_empty());
        assert!(player.progress(60., WAIT).unwrap().is_empty());
        assert_ne!(previous, current);
    }
}

#[test]
fn previous_after_restore_uses_saved_position() {
    for account in [false, true] {
        for (position, expected) in [(60., 1), (3., 0), (0., 0)] {
            let mut player = PausedPlayer::start(WAIT).unwrap();
            let queue = tracks(&["first", "current"]);
            let command = if account {
                PlayerCommand::RestoreAccount {
                    namespace: "fixture".into(),
                    tracks: queue,
                    index: 1,
                    position,
                    listen: None,
                    shuffle_positions: None,
                }
            } else {
                PlayerCommand::Restore(queue, 1, position, None)
            };
            let restored = player.command(command, WAIT).unwrap();
            assert_eq!(restored.position, position);
            assert!(!restored.playing);
            let state = player.command(PlayerCommand::Previous, WAIT).unwrap();
            assert_eq!(state.index, Some(expected));
            assert_eq!(
                state.queue[expected].id,
                if expected == 1 { "current" } else { "first" }
            );
            assert_eq!(state.position, 0.);
            player.shutdown(WAIT).unwrap();
        }
    }
}

fn occurrences(queue: &[Arc<Track>]) -> Vec<String> {
    queue.iter().map(|track| track.title.clone()).collect()
}

fn queue_property_config() -> ProptestConfig {
    let config = ProptestConfig {
        cases: 256,
        failure_persistence: Some(Box::new(
            proptest::test_runner::FileFailurePersistence::Direct(
                "tests/player_queue.proptest-regressions",
            ),
        )),
        ..ProptestConfig::default()
    };
    eprintln!("Queue property: {} generated cases", config.cases);
    config
}

#[derive(Clone, Debug)]
enum Op {
    Insert { count: usize, placement: Placement },
    Move { from: usize, to: usize },
    Remove(usize),
    EditRemove(Vec<usize>),
    EditMove { indices: Vec<usize>, before: usize },
    ClearUpcoming,
    StaleEdit,
    Undo,
    Shuffle(bool),
    JumpTo(usize),
    Previous,
    Next,
    SaveRestore { account: bool },
    Replace { count: usize, index: usize },
}

fn queue_op() -> impl Strategy<Value = Op> {
    let placement = prop_oneof![
        Just(Placement::Next),
        Just(Placement::Last),
        Just(Placement::AfterAlbum),
    ];
    prop_oneof![
        3 => (0usize..4, placement)
            .prop_map(|(count, placement)| Op::Insert { count, placement }),
        1 => (0usize..24, 0usize..24).prop_map(|(from, to)| Op::Move { from, to }),
        1 => (0usize..24).prop_map(Op::Remove),
        1 => prop::collection::vec(0usize..24, 2).prop_map(Op::EditRemove),
        1 => (prop::collection::vec(0usize..24, 1), 0usize..24)
            .prop_map(|(indices, before)| Op::EditMove { indices, before }),
        1 => Just(Op::ClearUpcoming),
        1 => Just(Op::StaleEdit),
        1 => Just(Op::Undo),
        2 => any::<bool>().prop_map(Op::Shuffle),
        1 => (0usize..24).prop_map(Op::JumpTo),
        1 => Just(Op::Previous),
        1 => Just(Op::Next),
        1 => any::<bool>().prop_map(|account| Op::SaveRestore { account }),
        1 => (0usize..5, 0usize..24).prop_map(|(count, index)| Op::Replace { count, index }),
    ]
}

fn track_occurrence(serial: usize) -> Arc<Track> {
    // Titles identify occurrences; track IDs deliberately repeat.
    Arc::new(Track {
        id: format!("track-{}", serial % 3),
        title: format!("occurrence-{serial}"),
        album_id: "album".into(),
        duration: 120.,
        ..Default::default()
    })
}

struct QueueModelUndo {
    queue: Vec<Arc<Track>>,
    original: Option<Vec<String>>,
}

#[derive(Default)]
struct QueueModel {
    queue: Vec<Arc<Track>>,
    current: Option<usize>,
    original: Option<Vec<String>>,
    undo: Option<QueueModelUndo>,
    shuffled: bool,
    serial: usize,
    reconcile_shuffle: bool,
    preserved_selection: Option<Option<String>>,
}

impl QueueModel {
    fn selected(&self) -> Option<String> {
        self.current.map(|i| self.queue[i].title.clone())
    }

    fn select_occurrence(&mut self, selected: Option<String>) {
        self.current = selected.and_then(|id| self.queue.iter().position(|t| t.title == id));
    }

    fn new_tracks(&mut self, count: usize) -> Vec<Arc<Track>> {
        (0..count)
            .map(|_| {
                self.serial += 1;
                track_occurrence(self.serial)
            })
            .collect()
    }

    fn command(
        &mut self,
        op: Op,
        state: &PlaybackSnapshot,
        player: &PausedPlayer,
    ) -> PlayerCommand {
        self.preserved_selection = Some(self.selected());
        match op {
            Op::Insert { count, placement } => self.insert(count, placement),
            Op::Move { from, to } => self.move_entry(from, to),
            Op::Remove(at) => self.remove(at),
            Op::EditRemove(indices) => self.edit_remove(indices, state.queue_revision),
            Op::EditMove { indices, before } => {
                self.edit_move(indices, before, state.queue_revision)
            }
            Op::ClearUpcoming => self.clear_upcoming(state.queue_revision),
            Op::StaleEdit => self.stale_edit(state.queue_revision),
            Op::Undo => self.undo(),
            Op::Shuffle(value) => self.shuffle(value),
            Op::JumpTo(at) => self.jump_to(at),
            Op::Previous => self.previous(),
            Op::Next => self.next(),
            Op::SaveRestore { account } => self.save_restore(account, player),
            Op::Replace { count, index } => self.replace(count, index),
        }
    }

    fn insert(&mut self, count: usize, placement: Placement) -> PlayerCommand {
        let added = self.new_tracks(count);
        let at = match (placement, self.current) {
            (Placement::Last, _) | (Placement::AfterAlbum, Some(_)) => self.queue.len(),
            (_, Some(i)) => i + 1,
            (_, None) => 0,
        };
        if let Some(order) = self.original.as_mut() {
            let destination = if placement == Placement::Last {
                order.len()
            } else if at == 0 {
                0
            } else {
                order
                    .iter()
                    .position(|id| *id == self.queue[at - 1].title)
                    .unwrap()
                    + 1
            };
            order.splice(destination..destination, occurrences(&added));
        }
        self.queue.splice(at..at, added.clone());
        self.undo = None;
        PlayerCommand::Insert(added, placement)
    }

    fn move_entry(&mut self, from: usize, to: usize) -> PlayerCommand {
        let selected = self.selected();
        if from < self.queue.len() && to < self.queue.len() {
            let entry = self.queue.remove(from);
            self.queue.insert(to, entry);
            self.select_occurrence(selected);
        }
        self.undo = None;
        PlayerCommand::Move(from, to)
    }

    fn remove(&mut self, at: usize) -> PlayerCommand {
        if at < self.queue.len() {
            let removed = self.queue.remove(at);
            if let Some(order) = self.original.as_mut() {
                order.retain(|id| id != &removed.title);
            }
            if let Some(i) = self.current {
                if at == i {
                    self.preserved_selection = None;
                    self.current = (!self.queue.is_empty())
                        .then_some(i.min(self.queue.len().saturating_sub(1)));
                } else if at < i {
                    self.current = Some(i - 1);
                }
            }
        }
        self.undo = None;
        PlayerCommand::Remove(at)
    }

    fn apply_edit(&mut self, mut indices: Vec<usize>, before: Option<usize>) {
        let start = self.current.map_or(0, |i| i + 1);
        indices.sort_unstable();
        indices.dedup();
        if indices.is_empty()
            || indices.iter().any(|i| *i < start || *i >= self.queue.len())
            || before.is_some_and(|at| at < start || at > self.queue.len())
        {
            return;
        }
        let mut result = self
            .queue
            .iter()
            .enumerate()
            .filter(|(i, _)| !indices.contains(i))
            .map(|(_, track)| track.clone())
            .collect::<Vec<_>>();
        if let Some(before) = before {
            let moving = indices.iter().map(|i| self.queue[*i].clone());
            let destination = (0..before).filter(|i| !indices.contains(i)).count();
            result.splice(destination..destination, moving);
        }
        if occurrences(&result) == occurrences(&self.queue) {
            return;
        }
        self.undo = Some(QueueModelUndo {
            queue: self.queue.clone(),
            original: self.original.clone(),
        });
        if let Some(order) = self.original.as_mut() {
            order.retain(|id| result.iter().any(|track| &track.title == id));
        }
        self.queue = result;
    }

    fn edit_remove(&mut self, indices: Vec<usize>, revision: u64) -> PlayerCommand {
        self.apply_edit(indices.clone(), None);
        PlayerCommand::EditQueue(revision, QueueEdit::Remove(indices))
    }

    fn edit_move(&mut self, indices: Vec<usize>, before: usize, revision: u64) -> PlayerCommand {
        self.apply_edit(indices.clone(), Some(before));
        PlayerCommand::EditQueue(revision, QueueEdit::Move { indices, before })
    }

    fn clear_upcoming(&mut self, revision: u64) -> PlayerCommand {
        let start = self.current.map_or(0, |i| i + 1);
        self.apply_edit((start..self.queue.len()).collect(), None);
        PlayerCommand::EditQueue(revision, QueueEdit::ClearUpcoming)
    }

    fn stale_edit(&mut self, revision: u64) -> PlayerCommand {
        PlayerCommand::EditQueue(revision.wrapping_add(1), QueueEdit::ClearUpcoming)
    }

    fn undo(&mut self) -> PlayerCommand {
        let selected = self.selected();
        if let Some(undo) = self.undo.take() {
            self.queue = undo.queue;
            self.original = undo.original;
            self.select_occurrence(selected);
        }
        PlayerCommand::UndoQueue
    }

    fn shuffle(&mut self, value: bool) -> PlayerCommand {
        let selected = self.selected();
        if value && !self.shuffled {
            if self.current.is_some() {
                self.original = Some(occurrences(&self.queue));
                self.reconcile_shuffle = true;
            }
            self.undo = None;
        }
        if !value
            && self.shuffled
            && let Some(order) = self.original.take()
        {
            self.queue
                .sort_by_key(|track| order.iter().position(|id| id == &track.title).unwrap());
            self.select_occurrence(selected);
            self.undo = None;
        }
        self.shuffled = value;
        PlayerCommand::Preferences(Box::new(Preferences {
            shuffle: value,
            ..Default::default()
        }))
    }

    fn jump_to(&mut self, at: usize) -> PlayerCommand {
        self.preserved_selection = None;
        if at < self.queue.len() {
            self.current = Some(at);
        }
        PlayerCommand::JumpTo(at)
    }

    fn previous(&mut self) -> PlayerCommand {
        self.preserved_selection = None;
        self.current = self.current.map(|i| i.saturating_sub(1));
        PlayerCommand::Previous
    }

    fn next(&mut self) -> PlayerCommand {
        self.preserved_selection = None;
        self.current = self
            .current
            .and_then(|i| (i + 1 < self.queue.len()).then_some(i + 1));
        PlayerCommand::Next
    }

    fn save_restore(&mut self, account: bool, player: &PausedPlayer) -> PlayerCommand {
        let (tx, rx) = flume::bounded(1);
        player.command(PlayerCommand::SaveQueue(tx), WAIT).unwrap();
        let saved = rx.recv_timeout(WAIT).unwrap();
        let saved: sonora::model::SavedQueue =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert_eq!(
            saved.ids,
            self.queue.iter().map(|t| t.id.clone()).collect::<Vec<_>>()
        );
        assert_eq!(saved.index, self.current);
        self.original = None;
        self.undo = None;
        // Restore selects slot zero when persistence has no selection.
        if self.current.is_none() && !self.queue.is_empty() {
            self.current = Some(0);
            self.preserved_selection = None;
        }
        if account {
            PlayerCommand::RestoreAccount {
                namespace: "test-account".into(),
                tracks: self.queue.clone(),
                index: saved.index.unwrap_or(0),
                position: saved.position,
                listen: saved.listen,
                shuffle_positions: None,
            }
        } else {
            PlayerCommand::Restore(
                self.queue.clone(),
                saved.index.unwrap_or(0),
                saved.position,
                saved.listen,
            )
        }
    }

    fn replace(&mut self, count: usize, index: usize) -> PlayerCommand {
        self.preserved_selection = None;
        self.queue = self.new_tracks(count);
        self.current =
            (!self.queue.is_empty()).then_some(index.min(self.queue.len().saturating_sub(1)));
        self.original = self
            .shuffled
            .then(|| occurrences(&self.queue))
            .filter(|order| !order.is_empty());
        self.undo = None;
        let command = PlayerCommand::Replace(self.queue.clone(), index);
        if self.shuffled
            && let Some(i) = self.current
        {
            let track = self.queue.remove(i);
            self.queue.insert(0, track);
            self.current = Some(0);
            self.reconcile_shuffle = true;
        }
        command
    }

    fn check(&mut self, state: &PlaybackSnapshot) {
        if self.reconcile_shuffle {
            // Accept any suffix permutation, but keep the fixed prefix and original order model.
            let mut actual = state
                .queue
                .iter()
                .map(|track| (&track.title, &track.id))
                .collect::<Vec<_>>();
            let mut expected = self
                .queue
                .iter()
                .map(|track| (&track.title, &track.id))
                .collect::<Vec<_>>();
            actual.sort();
            expected.sort();
            assert_eq!(actual, expected);
            if let Some(i) = self.current {
                assert_eq!(
                    occurrences(&state.queue[..=i]),
                    occurrences(&self.queue[..=i])
                );
            }
            self.queue = state.queue.as_ref().clone();
            self.reconcile_shuffle = false;
        }
        assert_eq!(occurrences(&state.queue), occurrences(&self.queue));
        assert_eq!(
            state
                .queue
                .iter()
                .map(|track| &track.id)
                .collect::<Vec<_>>(),
            self.queue.iter().map(|track| &track.id).collect::<Vec<_>>(),
        );
        assert_eq!(state.index, self.current);
        assert!(state.index.is_none_or(|i| i < state.queue.len()));
        assert_eq!(state.queue_ids.len(), state.queue.len());
        let mut ids = state.queue_ids.as_ref().clone();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), state.queue.len());
        if let Some(selected) = &self.preserved_selection {
            assert_eq!(&state.index.map(|i| state.queue[i].title.clone()), selected);
        }
    }
}

fn check_metadata_refresh(len: usize, chosen: usize, moves: Vec<(usize, usize)>) {
    let mut player = PausedPlayer::start(WAIT).unwrap();
    let shared = tracks(&["same"]).remove(0);
    let mut current = chosen % len;
    let mut order = (0..len).collect::<Vec<_>>();
    let mut state = player
        .command(
            PlayerCommand::Restore(vec![shared; len], current, 17., None),
            WAIT,
        )
        .unwrap();
    assert_eq!(state.index, Some(current));
    for (from, to) in moves {
        if from < len && to < len {
            let entry = order.remove(from);
            order.insert(to, entry);
        }
        current = order.iter().position(|i| *i == chosen % len).unwrap();
        state = player.command(PlayerCommand::Move(from, to), WAIT).unwrap();
        assert_eq!(state.index, Some(current));
    }
    player
        .command(
            PlayerCommand::Preferences(Box::new(Preferences {
                shuffle: true,
                ..Default::default()
            })),
            WAIT,
        )
        .unwrap();
    state = player
        .command(
            PlayerCommand::UpdateTrack(Arc::new(Track {
                id: "same".into(),
                title: "Updated".into(),
                duration: 120.,
                ..Default::default()
            })),
            WAIT,
        )
        .unwrap();
    assert_eq!(state.index, Some(current));
    assert!(state.queue.iter().all(|t| t.title == "Updated"));
    state = player
        .command(PlayerCommand::Preferences(Box::default()), WAIT)
        .unwrap();
    assert_eq!(state.index, Some(current));
    assert!(state.queue.iter().all(|t| t.title == "Updated"));
    assert_eq!(state.position, 17.);
    player.shutdown(WAIT).unwrap();
}

proptest! {
    #![proptest_config(queue_property_config())]

    #[test]
    fn queue_operation_sequences(ops in prop::collection::vec(queue_op(), 1..80)) {
        let mut player = PausedPlayer::start(WAIT).unwrap();
        let mut state = player.command(PlayerCommand::ClearError, WAIT).unwrap();
        let mut model = QueueModel::default();
        for op in ops {
            let command = model.command(op, &state, &player);
            state = player.command(command, WAIT).unwrap();
            model.check(&state);
        }
        player.shutdown(WAIT).unwrap();
    }

    #[test]
    fn queue_metadata_refresh_keeps_duplicate_occurrence(
        len in 2usize..24,
        chosen in any::<usize>(),
        moves in prop::collection::vec((0usize..24, 0usize..24), 0..30),
    ) {
        check_metadata_refresh(len, chosen, moves);
    }
}

#[test]
fn play_after_enqueue_empty_starts_first_track() {
    for placement in [Placement::Next, Placement::Last] {
        for play in [PlayerCommand::Play, PlayerCommand::Toggle] {
            let mut player = ListeningPlayer::start(WAIT).unwrap();
            player
                .command(PlayerCommand::Insert(
                    tracks(&["first", "second"]),
                    placement,
                ))
                .unwrap();
            let queued = player.snapshot(WAIT).unwrap();
            assert_eq!(queued.index, None);
            assert!(!queued.playing);
            player.restart(play, WAIT).expect("queued track must start");
            let playing = player.snapshot(WAIT).unwrap();
            assert_eq!(playing.index, Some(0));
            assert_eq!(playing.track.as_ref().unwrap().id, "first");
            assert!(playing.playing);
        }
    }
}

#[test]
fn play_after_enqueue_empty_guards_empty_queue_and_paused_selection() {
    for play in [PlayerCommand::Play, PlayerCommand::Toggle] {
        let player = ListeningPlayer::start(WAIT).unwrap();
        player.command(play).unwrap();
        let empty = player.snapshot(WAIT).unwrap();
        assert_eq!(empty.index, None);
        assert!(empty.track.is_none());
        assert!(!empty.playing);
    }
    for play in [PlayerCommand::Play, PlayerCommand::Toggle] {
        let mut player = ListeningPlayer::start(WAIT).unwrap();
        player
            .command(PlayerCommand::Restore(
                tracks(&["first", "selected"]),
                1,
                17.,
                None,
            ))
            .unwrap();
        let paused = player.snapshot(WAIT).unwrap();
        assert!(!paused.playing);
        player.restart(play, WAIT).unwrap();
        let resumed = player.snapshot(WAIT).unwrap();
        assert_eq!(resumed.index, Some(1));
        assert_eq!(resumed.track.as_ref().unwrap().id, "selected");
        assert_eq!(resumed.position, 17.);
        assert!(resumed.playing);
    }
}

#[test]
fn play_after_queue_end_starts_a_fresh_listen_and_scrobble_cycle() {
    for replay in [PlayerCommand::Play, PlayerCommand::Toggle] {
        let mut player = ListeningPlayer::start(WAIT).unwrap();
        let first = player
            .restart(PlayerCommand::Replace(tracks(&["last"]), 0), WAIT)
            .unwrap();
        let reports = player.progress(60., WAIT).unwrap();
        assert_eq!(reports.len(), 2);
        assert!(!reports[0].submission);
        assert!(reports[1].submission);
        assert!(player.progress(60., WAIT).unwrap().is_empty());
        let ended = player.finish(WAIT).unwrap();
        assert!(!ended.playing);
        assert_eq!(ended.index, Some(0));
        assert_eq!(ended.position, 0.);
        let second = player.restart(replay, WAIT).unwrap();
        assert_ne!(first, second, "replay must not reuse the completed listen");
        let reports = player.progress(60., WAIT).unwrap();
        assert_eq!(reports.len(), 2);
        assert!(!reports[0].submission);
        assert!(reports[1].submission);
        assert!(reports.iter().all(|report| report.id == second));
        assert!(player.progress(60., WAIT).unwrap().is_empty());
    }
}

#[test]
fn pause_and_retry_preserve_the_current_listen() {
    let mut player = ListeningPlayer::start(WAIT).unwrap();
    let first = player
        .restart(PlayerCommand::Replace(tracks(&["current"]), 0), WAIT)
        .unwrap();
    assert_eq!(player.progress(30., WAIT).unwrap().len(), 1);
    player.command(PlayerCommand::Pause).unwrap();
    player.command(PlayerCommand::Play).unwrap();
    assert_eq!(player.restart(PlayerCommand::Retry, WAIT).unwrap(), first);
    let reports = player.progress(30., WAIT).unwrap();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].submission);
    assert_eq!(reports[0].id, first);
}

fn tracks(ids: &[&str]) -> Vec<Arc<Track>> {
    ids.iter()
        .map(|id| {
            Arc::new(Track {
                id: id.to_string(),
                album_id: "album".into(),
                duration: 120.,
                ..Default::default()
            })
        })
        .collect()
}

fn ids(snapshot: &PlaybackSnapshot) -> Vec<&str> {
    snapshot
        .queue
        .iter()
        .map(|track| track.id.as_str())
        .collect()
}

#[test]
fn legacy_moves_preserve_the_current_duplicate_occurrence() {
    let mut player = PausedPlayer::start(WAIT).unwrap();
    for (current, from, to, expected, expected_ids) in [
        (2, 1, 0, 2, ["B", "A", "A"]),
        (2, 2, 1, 1, ["A", "A", "B"]),
        (1, 2, 0, 2, ["A", "A", "B"]),
        (1, 0, 2, 0, ["B", "A", "A"]),
        (2, 1, 1, 2, ["A", "B", "A"]),
        (2, 3, 0, 2, ["A", "B", "A"]),
        (2, 0, 3, 2, ["A", "B", "A"]),
    ] {
        let initial = player
            .command(
                PlayerCommand::Restore(tracks(&["A", "B", "A"]), current, 17., None),
                WAIT,
            )
            .unwrap();
        let moved = player.command(PlayerCommand::Move(from, to), WAIT).unwrap();
        assert_eq!(ids(&moved), expected_ids);
        assert_eq!(
            moved.index,
            Some(expected),
            "current {current}, move {from} to {to}"
        );
        assert!(Arc::ptr_eq(&moved.queue[expected], &initial.queue[current]));
        assert_eq!(moved.position, 17.);
        assert!(!moved.playing);
    }
    player
        .command(PlayerCommand::Restore(vec![], 0, 0., None), WAIT)
        .unwrap();
    let empty = player.command(PlayerCommand::Move(0, 0), WAIT).unwrap();
    assert!(empty.queue.is_empty());
    assert_eq!(empty.index, None);
    player.shutdown(WAIT).unwrap();
}

#[test]
fn unshuffle_after_replace_keeps_selected_duplicate_and_its_next_track() {
    let mut player = PausedPlayer::start(WAIT).unwrap();
    player
        .command(
            PlayerCommand::Preferences(Box::new(Preferences {
                shuffle: true,
                ..Default::default()
            })),
            WAIT,
        )
        .unwrap();
    let shuffled = player
        .command(
            PlayerCommand::Replace(tracks(&["same", "middle", "same", "last"]), 2),
            WAIT,
        )
        .unwrap();
    assert_eq!(shuffled.index, Some(0));
    assert_eq!(shuffled.queue[0].id, "same");
    let restored = player
        .command(PlayerCommand::Preferences(Box::default()), WAIT)
        .unwrap();
    assert_eq!(ids(&restored), ["same", "middle", "same", "last"]);
    assert_eq!(restored.index, Some(2));
    let next = player.command(PlayerCommand::Next, WAIT).unwrap();
    assert_eq!(next.index, Some(3));
    assert_eq!(next.queue[3].id, "last");
    player.shutdown(WAIT).unwrap();
}

#[test]
fn unshuffle_after_track_update_keeps_later_duplicate_current() {
    let mut player = PausedPlayer::start(WAIT).unwrap();
    let initial = player
        .command(
            PlayerCommand::Restore(
                tracks(&["same", "middle", "same", "next", "last"]),
                2,
                17.,
                None,
            ),
            WAIT,
        )
        .unwrap();
    player
        .command(
            PlayerCommand::Preferences(Box::new(Preferences {
                shuffle: true,
                ..Default::default()
            })),
            WAIT,
        )
        .unwrap();
    let updated = player
        .command(
            PlayerCommand::UpdateTrack(Arc::new(Track {
                id: "same".into(),
                title: "Fresh metadata".into(),
                duration: 120.,
                ..Default::default()
            })),
            WAIT,
        )
        .unwrap();
    assert_eq!(updated.index, Some(2));
    let restored = player
        .command(PlayerCommand::Preferences(Box::default()), WAIT)
        .unwrap();
    assert_eq!(restored.index, Some(2));
    assert_eq!(ids(&restored), ids(&initial));
    assert_eq!(restored.position, 17.);
    assert_eq!(restored.queue[0].title, "Fresh metadata");
    assert_eq!(restored.queue[2].title, "Fresh metadata");
    player.shutdown(WAIT).unwrap();
}

#[test]
fn shuffled_occurrences_survive_insert_remove_undo_and_metadata_refresh() {
    let mut player = PausedPlayer::start(WAIT).unwrap();
    player
        .command(
            PlayerCommand::Preferences(Box::new(Preferences {
                shuffle: true,
                ..Default::default()
            })),
            WAIT,
        )
        .unwrap();
    let mut queue = tracks(&["same", "middle", "same", "last"]);
    Arc::make_mut(&mut queue[0]).title = "Earlier copy".into();
    player
        .command(PlayerCommand::Replace(queue, 2), WAIT)
        .unwrap();
    player
        .command(
            PlayerCommand::Insert(tracks(&["inserted"]), Placement::Next),
            WAIT,
        )
        .unwrap();
    let inserted = player
        .command(
            PlayerCommand::Insert(tracks(&["same"]), Placement::Last),
            WAIT,
        )
        .unwrap();
    let earlier = inserted
        .queue
        .iter()
        .position(|track| track.title == "Earlier copy")
        .unwrap();
    let removed = player
        .command(
            PlayerCommand::EditQueue(inserted.queue_revision, QueueEdit::Remove(vec![earlier])),
            WAIT,
        )
        .unwrap();
    let stale = player
        .command(
            PlayerCommand::EditQueue(inserted.queue_revision, QueueEdit::ClearUpcoming),
            WAIT,
        )
        .unwrap();
    assert_eq!(stale.queue_ids, removed.queue_ids);
    player
        .command(
            PlayerCommand::UpdateTrack(Arc::new(Track {
                id: "same".into(),
                title: "Updated".into(),
                ..Default::default()
            })),
            WAIT,
        )
        .unwrap();
    let undone = player.command(PlayerCommand::UndoQueue, WAIT).unwrap();
    assert_eq!(undone.queue_ids, inserted.queue_ids);
    assert!(
        undone
            .queue
            .iter()
            .filter(|track| track.id == "same")
            .all(|track| track.title == "Updated")
    );
    let removed = player
        .command(
            PlayerCommand::EditQueue(undone.queue_revision, QueueEdit::Remove(vec![earlier])),
            WAIT,
        )
        .unwrap();
    player
        .command(
            PlayerCommand::EditQueue(
                removed.queue_revision,
                QueueEdit::Move {
                    indices: vec![1],
                    before: removed.queue.len(),
                },
            ),
            WAIT,
        )
        .unwrap();
    let restored = player
        .command(PlayerCommand::Preferences(Box::default()), WAIT)
        .unwrap();
    assert_eq!(
        ids(&restored),
        ["middle", "same", "inserted", "last", "same"]
    );
    assert_eq!(restored.index, Some(1));
    let next = player.command(PlayerCommand::Next, WAIT).unwrap();
    assert_eq!(next.index, Some(2));
    assert_eq!(next.queue[2].id, "inserted");
    player.shutdown(WAIT).unwrap();
}

#[test]
fn paused_actor_rejects_stale_edits_and_undo_keeps_the_exact_duplicate_occurrence() {
    let mut player = PausedPlayer::start(WAIT).unwrap();
    let initial = player
        .command(
            PlayerCommand::Restore(
                tracks(&["past", "same", "remove", "same", "last"]),
                1,
                17.,
                None,
            ),
            WAIT,
        )
        .unwrap();
    assert_ne!(initial.queue_ids[1], initial.queue_ids[3]);
    let moved = player
        .command(
            PlayerCommand::EditQueue(
                initial.queue_revision,
                QueueEdit::Move {
                    indices: vec![3],
                    before: 2,
                },
            ),
            WAIT,
        )
        .unwrap();
    assert_eq!(ids(&moved), ["past", "same", "same", "remove", "last"]);
    assert_eq!(
        *moved.queue_ids,
        [
            initial.queue_ids[0],
            initial.queue_ids[1],
            initial.queue_ids[3],
            initial.queue_ids[2],
            initial.queue_ids[4]
        ]
    );
    assert_eq!(moved.index, Some(1));
    assert_eq!(moved.position, 17.);
    assert!(!moved.playing);
    let stale = player
        .command(
            PlayerCommand::EditQueue(initial.queue_revision, QueueEdit::Remove(vec![2])),
            WAIT,
        )
        .unwrap();
    assert_eq!(stale.queue_ids, moved.queue_ids);
    assert_eq!(stale.queue_revision, moved.queue_revision);
    assert!(
        stale.can_undo_queue,
        "a rejected edit preserves the prior Undo"
    );
    for protected in [0, 1] {
        let rejected = player
            .command(
                PlayerCommand::EditQueue(moved.queue_revision, QueueEdit::Remove(vec![protected])),
                WAIT,
            )
            .unwrap();
        assert_eq!(rejected.queue_ids, moved.queue_ids);
        assert_eq!(rejected.queue_revision, moved.queue_revision);
    }
    let undone = player.command(PlayerCommand::UndoQueue, WAIT).unwrap();
    assert_eq!(undone.queue_ids, initial.queue_ids);
    assert_eq!(ids(&undone), ids(&initial));
    assert_eq!(undone.index, Some(1));
    assert_eq!(undone.position, 17.);
    assert!(!undone.can_undo_queue);
    let repeated = player.command(PlayerCommand::UndoQueue, WAIT).unwrap();
    assert_eq!(repeated.queue_ids, undone.queue_ids);
    assert_eq!(repeated.queue_revision, undone.queue_revision);
    player.shutdown(WAIT).unwrap();
}

#[test]
fn paused_actor_insertion_clear_and_undo_preserve_current_position_and_metadata() {
    let mut player = PausedPlayer::start(WAIT).unwrap();
    let initial = player
        .command(
            PlayerCommand::Restore(tracks(&["current", "next", "last"]), 0, 11., None),
            WAIT,
        )
        .unwrap();
    let next = player
        .command(
            PlayerCommand::Insert(tracks(&["insert-next"]), Placement::Next),
            WAIT,
        )
        .unwrap();
    assert_eq!(ids(&next), ["current", "insert-next", "next", "last"]);
    let last = player
        .command(
            PlayerCommand::Insert(tracks(&["insert-last"]), Placement::Last),
            WAIT,
        )
        .unwrap();
    assert_eq!(
        ids(&last),
        ["current", "insert-next", "next", "last", "insert-last"]
    );
    assert_eq!(last.index, initial.index);
    assert_eq!(last.position, initial.position);
    let cleared = player
        .command(
            PlayerCommand::EditQueue(last.queue_revision, QueueEdit::ClearUpcoming),
            WAIT,
        )
        .unwrap();
    assert_eq!(ids(&cleared), ["current"]);
    assert!(cleared.can_undo_queue);
    let updated = Arc::new(Track {
        id: "next".into(),
        title: "Fresh metadata".into(),
        duration: 120.,
        ..Default::default()
    });
    player
        .command(PlayerCommand::UpdateTrack(updated), WAIT)
        .unwrap();
    let undone = player.command(PlayerCommand::UndoQueue, WAIT).unwrap();
    assert_eq!(undone.queue_ids, last.queue_ids);
    assert_eq!(ids(&undone), ids(&last));
    assert_eq!(undone.queue[2].title, "Fresh metadata");
    assert_eq!(undone.position, 11.);
    assert!(!undone.playing);
    assert!(player.command(PlayerCommand::Play, WAIT).is_err());
    assert!(player.command(PlayerCommand::Seek(60.), WAIT).is_err());
    player.shutdown(WAIT).unwrap();
}

#[cfg(target_os = "macos")]
const OUTPUT_INTERRUPTED: &str =
    "Audio output changed or Mac woke from sleep. Press Play to resume.";
#[cfg(not(target_os = "macos"))]
const OUTPUT_INTERRUPTED: &str =
    "Audio output changed or the computer woke from sleep. Press Play to resume.";

#[test]
fn output_change_while_playing_stops_with_this_platforms_wording() {
    let player = OutputPlayer::start("speakers", WAIT).unwrap();
    player.switch_output(Some("headphones"));
    player.stays_clear(Duration::from_millis(1500)).unwrap();

    player.start_audio();
    player.switch_output(Some("speakers"));
    let stopped = player.next_error(WAIT).unwrap();
    assert!(!stopped.playing);
    assert_eq!(stopped.error.as_deref(), Some(OUTPUT_INTERRUPTED));
    #[cfg(not(target_os = "macos"))]
    assert!(!OUTPUT_INTERRUPTED.contains("Mac"));

    assert_eq!(player.clear_error(WAIT).unwrap().error, None);
    player.start_audio();
    player.switch_output(None);
    let disconnected = player.next_error(WAIT).unwrap();
    assert_eq!(
        disconnected.error.as_deref(),
        Some("Audio output disconnected. Connect a device and retry.")
    );
}

// A pause can last longer than the reconnect threshold; only time spent
// waiting for audio while playing counts as a stuck stream.
const PAST_RECONNECT: Duration = Duration::from_millis(4300);

#[test]
fn resume_after_a_long_pause_keeps_the_buffered_stream() {
    let mut player = ListeningPlayer::start(WAIT).unwrap();
    player
        .restart(PlayerCommand::Replace(tracks(&["song"]), 0), WAIT)
        .unwrap();
    // A brief wait for audio, as at the start of a track, then a pause.
    std::thread::sleep(Duration::from_millis(200));
    player.command(PlayerCommand::Pause).unwrap();
    std::thread::sleep(PAST_RECONNECT);
    player.command(PlayerCommand::Toggle).unwrap();
    player.stays_running(Duration::from_millis(600)).unwrap();
    assert!(player.snapshot(WAIT).unwrap().playing);
}

#[test]
fn play_after_pausing_a_stuck_stream_still_reconnects() {
    let mut player = ListeningPlayer::start(WAIT).unwrap();
    player
        .restart(PlayerCommand::Replace(tracks(&["song"]), 0), WAIT)
        .unwrap();
    // Playing with no audio arriving for longer than the reconnect threshold.
    std::thread::sleep(PAST_RECONNECT);
    player.command(PlayerCommand::Pause).unwrap();
    player.restart(PlayerCommand::Toggle, WAIT).unwrap();
}

#[test]
fn output_change_while_paused_keeps_the_buffered_stream() {
    let mut player = ListeningPlayer::start(WAIT).unwrap();
    player
        .restart(PlayerCommand::Replace(tracks(&["song"]), 0), WAIT)
        .unwrap();
    player.command(PlayerCommand::Pause).unwrap();
    player.switch_output(Some("headphones"));
    // The paused actor checks the output device once a second.
    std::thread::sleep(Duration::from_millis(2200));
    player.command(PlayerCommand::Toggle).unwrap();
    player.stays_running(Duration::from_millis(600)).unwrap();
    let resumed = player.snapshot(WAIT).unwrap();
    assert!(resumed.playing);
    assert_eq!(resumed.error, None);
}

mod karaoke_pipeline {
    use super::*;
    use rodio::Source;
    use sonora::{
        karaoke::{KaraokeStatus, SeparatorFactory, VocalSeparator},
        playback::test_support::{KaraokeHarness, KaraokeTrackInput},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeSeparator {
        segment_len: usize,
        calls: Arc<AtomicUsize>,
        delay_fn: Box<dyn Fn(usize) -> Duration + Send>,
        fail_on_call: Option<usize>,
    }

    impl FakeSeparator {
        fn factory(segment_len: usize) -> (SeparatorFactory, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            let c = calls.clone();
            let factory: SeparatorFactory = Arc::new(move || {
                Ok(Box::new(FakeSeparator {
                    segment_len,
                    calls: c.clone(),
                    delay_fn: Box::new(|_| Duration::ZERO),
                    fail_on_call: None,
                }))
            });
            (factory, calls)
        }
    }

    impl VocalSeparator for FakeSeparator {
        fn segment_len(&self) -> usize {
            self.segment_len
        }

        fn vocals(&mut self, stereo_44k: &[f32]) -> anyhow::Result<Vec<f32>> {
            assert_eq!(stereo_44k.len(), self.segment_len * 2);
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let delay = (self.delay_fn)(call);
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            if self.fail_on_call == Some(call) {
                anyhow::bail!("simulated separator failure");
            }
            // Deterministic vocal estimate: 0.5 * left channel on both L and R.
            let mut out = Vec::with_capacity(stereo_44k.len());
            for frame in stereo_44k.as_chunks::<2>().0 {
                let v = 0.5 * frame[0];
                out.push(v);
                out.push(v);
            }
            Ok(out)
        }
    }

    fn stereo_sine(rate: u32, frames: usize, freq_l: f64, freq_r: f64) -> KaraokeTrackInput {
        let mut samples = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f64 / f64::from(rate);
            let l = (std::f64::consts::TAU * freq_l * t).sin() as f32 * 0.6;
            let r = (std::f64::consts::TAU * freq_r * t).sin() as f32 * 0.4;
            samples.push(l);
            samples.push(r);
        }
        KaraokeTrackInput {
            rate,
            channels: 2,
            samples,
        }
    }

    fn decode_fixture(path: &str) -> KaraokeTrackInput {
        let file = std::fs::File::open(path).unwrap();
        let decoded = rodio::Decoder::try_from(file).unwrap();
        let rate = decoded.sample_rate().get();
        let channels = decoded.channels().get();
        let samples = decoded.collect::<Vec<_>>();
        KaraokeTrackInput {
            rate,
            channels,
            samples,
        }
    }

    #[test]
    fn karaoke_vocal_gain_one_is_bit_identical_to_off() {
        let track = stereo_sine(44_100, 44_100, 440.0, 660.0);
        let (factory_off, _) = FakeSeparator::factory(8_192);
        let mut off = KaraokeHarness::new(factory_off);
        off.set_karaoke(false);
        let baseline = off.render_tracks(vec![track.clone()], None);

        let (factory_on, calls) = FakeSeparator::factory(8_192);
        let mut on = KaraokeHarness::new(factory_on);
        on.set_karaoke(true);
        on.set_vocal_gain(1.0);
        let result = on.render_tracks(vec![track], None);

        assert!(
            calls.load(Ordering::SeqCst) > 0,
            "separator should have run"
        );
        assert_eq!(
            result.tracks[0].samples.len(),
            baseline.tracks[0].samples.len()
        );
        for (i, (a, b)) in result.tracks[0]
            .samples
            .iter()
            .zip(baseline.tracks[0].samples.iter())
            .enumerate()
        {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "sample {i} diverged at vocal_gain=1.0"
            );
        }
    }

    #[test]
    fn karaoke_vocal_gain_zero_subtracts_estimate_with_clean_overlap_add() {
        let seg = 8_192;
        let hop = seg - seg / 4;
        let frames = 44_100; // 1.0 s -> spans > 7 hops; 300ms ramp finishes at ~13,230 frames
        let track = stereo_sine(44_100, frames, 440.0, 660.0);
        let (factory, calls) = FakeSeparator::factory(seg);
        let mut harness = KaraokeHarness::new(factory);
        harness.set_karaoke(true);
        harness.set_vocal_gain(0.0);
        let result = harness.render_tracks(vec![track.clone()], None);

        assert!(calls.load(Ordering::SeqCst) >= 5);
        let out = &result.tracks[0].samples;
        assert_eq!(out.len(), track.samples.len());
        // After the 300ms ramp (frame 15_000 onward), output must equal original - 0.5*L.
        for frame in 15_000..frames {
            let l = track.samples[frame * 2];
            let r = track.samples[frame * 2 + 1];
            let est = 0.5 * l;
            let expected_l = l - est;
            let expected_r = r - est;
            assert!(
                (out[frame * 2] - expected_l).abs() < 1e-4,
                "left mismatch at frame {frame} (hop {hop}): got {}, expected {expected_l}",
                out[frame * 2]
            );
            assert!(
                (out[frame * 2 + 1] - expected_r).abs() < 1e-4,
                "right mismatch at frame {frame} (hop {hop}): got {}, expected {expected_r}",
                out[frame * 2 + 1]
            );
        }
    }

    #[test]
    fn karaoke_native_high_rate_fixtures_keep_rate_and_exact_length() {
        for path in [
            "tests/fixtures/tone-96k.flac",
            "tests/fixtures/tone-192k.wav",
        ] {
            let track = decode_fixture(path);
            let orig_rate = track.rate;
            let orig_channels = track.channels;
            let orig_len = track.samples.len();

            let (factory, calls) = FakeSeparator::factory(4_096);
            let mut harness = KaraokeHarness::new(factory);
            harness.set_karaoke(true);
            harness.set_vocal_gain(0.0);
            let result = harness.render_tracks(vec![track.clone()], None);

            assert!(
                calls.load(Ordering::SeqCst) > 0,
                "{path}: separator must run"
            );
            let out = &result.tracks[0];
            assert_eq!(out.rate, orig_rate, "{path}: native rate must be preserved");
            assert_eq!(
                out.channels, orig_channels,
                "{path}: channels must be preserved"
            );
            assert_eq!(
                out.samples.len(),
                orig_len,
                "{path}: exact length must match"
            );
            assert!(
                out.samples.iter().all(|s| s.is_finite()),
                "{path}: finite samples"
            );
            let max_diff = out
                .samples
                .iter()
                .zip(track.samples.iter())
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(
                max_diff > 0.01,
                "{path}: karaoke subtraction must be applied"
            );
        }
    }

    #[test]
    fn karaoke_seek_and_skip_discard_stale_windows() {
        let seg = 4_096;
        // Track A is strictly positive (+0.8), Track B is strictly negative (-0.6).
        let track_a = KaraokeTrackInput {
            rate: 44_100,
            channels: 2,
            samples: vec![0.8; 44_100 * 2],
        };
        let track_b = KaraokeTrackInput {
            rate: 44_100,
            channels: 2,
            samples: vec![-0.6; 44_100 * 2],
        };
        let c = Arc::new(AtomicUsize::new(0));
        let factory: SeparatorFactory = Arc::new(move || {
            Ok(Box::new(FakeSeparator {
                segment_len: seg,
                calls: c.clone(),
                delay_fn: Box::new(|call| {
                    if call == 0 {
                        Duration::from_millis(60)
                    } else {
                        Duration::ZERO
                    }
                }),
                fail_on_call: None,
            }))
        });
        let mut harness = KaraokeHarness::new(factory);
        harness.set_karaoke(true);
        harness.set_vocal_gain(0.0);

        let after_skip = harness.interrupt_and_render(track_a, track_b, 4_096);
        assert_eq!(after_skip.samples.len(), 44_100 * 2);
        // No positive samples from Track A may leak into Track B.
        assert!(
            after_skip.samples.iter().all(|&s| s <= 0.0),
            "stale audio from old epoch leaked into new track"
        );
        // After the 300ms ramp, Track B (-0.6) minus estimate (-0.3) = -0.3.
        let tail = &after_skip.samples[35_000 * 2..];
        assert!(
            tail.iter().all(|&s| (s - (-0.3)).abs() < 1e-3),
            "expected Track B separated to -0.3 after ramp, got sample {}",
            tail[0]
        );
    }

    #[test]
    fn karaoke_slow_separator_triggers_underrun_fallback_and_recovers() {
        let seg = 4_096;
        // 4 seconds of audio at 44.1 kHz (~172 packets of 1024 frames).
        let track = stereo_sine(44_100, 176_400, 440.0, 660.0);
        let c = Arc::new(AtomicUsize::new(0));
        let factory: SeparatorFactory = Arc::new(move || {
            Ok(Box::new(FakeSeparator {
                segment_len: seg,
                calls: c.clone(),
                delay_fn: Box::new(|call| {
                    // Window 0..1 are fast so karaoke becomes Active; window 2 stalls long
                    // enough for playback to overtake it (Paused) even with macOS timer slack;
                    // subsequent windows are fast so karaoke recovers (Active) before track end.
                    if call == 2 {
                        Duration::from_millis(250)
                    } else {
                        Duration::ZERO
                    }
                }),
                fail_on_call: None,
            }))
        });
        let mut harness = KaraokeHarness::new(factory);
        harness.set_karaoke(true);
        harness.set_vocal_gain(0.0);
        let result = harness.render_tracks(vec![track.clone()], Some(Duration::from_millis(3)));

        assert_eq!(result.tracks[0].samples.len(), track.samples.len());
        let saw_paused = result
            .events
            .iter()
            .any(|e| matches!(e, KaraokeStatus::Paused));
        assert!(
            saw_paused,
            "expected KaraokeStatus::Paused on underrun, got {:?}",
            result.events
        );
        let paused_idx = result
            .events
            .iter()
            .position(|e| matches!(e, KaraokeStatus::Paused))
            .unwrap();
        let recovered = result.events[paused_idx + 1..]
            .iter()
            .any(|e| matches!(e, KaraokeStatus::Active));
        assert!(
            recovered,
            "expected KaraokeStatus::Active recovery after Paused, got {:?}",
            result.events
        );
    }

    #[test]
    fn karaoke_gapless_next_track_pre_separates_first_window() {
        let seg = 4_096;
        let track1 = stereo_sine(44_100, 44_100, 440.0, 660.0);
        let track2 = stereo_sine(44_100, 44_100, 523.25, 783.99);
        let (factory, _) = FakeSeparator::factory(seg);
        let mut harness = KaraokeHarness::new(factory);
        harness.set_karaoke(true);
        harness.set_vocal_gain(0.0);
        let result = harness.render_tracks(
            vec![track1.clone(), track2.clone()],
            Some(Duration::from_millis(1)),
        );

        assert_eq!(result.tracks.len(), 2);
        assert_eq!(result.tracks[0].samples.len(), track1.samples.len());
        assert_eq!(result.tracks[1].samples.len(), track2.samples.len());
        assert!(
            result.tracks[1].first_packet_had_vocals,
            "next track's first window must be pre-separated for gapless transition"
        );
    }

    #[test]
    fn karaoke_separator_error_falls_back_to_original_and_reports_once() {
        let seg = 4_096;
        let track = stereo_sine(44_100, 44_100, 440.0, 660.0);
        let c = Arc::new(AtomicUsize::new(0));
        let factory: SeparatorFactory = Arc::new(move || {
            Ok(Box::new(FakeSeparator {
                segment_len: seg,
                calls: c.clone(),
                delay_fn: Box::new(|_| Duration::ZERO),
                fail_on_call: Some(0),
            }))
        });
        let mut harness = KaraokeHarness::new(factory);
        harness.set_karaoke(true);
        harness.set_vocal_gain(0.0);
        let result = harness.render_tracks(vec![track.clone()], None);

        assert_eq!(result.tracks[0].samples.len(), track.samples.len());
        for (i, (a, b)) in result.tracks[0]
            .samples
            .iter()
            .zip(track.samples.iter())
            .enumerate()
        {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "sample {i} should fall back to original on separator error"
            );
        }
        let unavailable_count = result
            .events
            .iter()
            .filter(|e| matches!(e, KaraokeStatus::Unavailable(_)))
            .count();
        assert_eq!(
            unavailable_count, 1,
            "separator failure must be reported exactly once, got {:?}",
            result.events
        );
    }

    #[test]
    fn karaoke_decode_queue_reaches_active_mid_track_with_large_segment() {
        // 20 seconds of 44.1 kHz stereo audio with the real HTDemucs 7.8 s (343,980-frame) window.
        // flume::bounded(96) holds only ~2.2 s at 44.1 kHz, so without lookahead the decoder blocks
        // well short of a full window + hop ahead of playback, leaving steady-state packets without
        // vocals (never staying Active through the middle of the track).
        let rate = 44_100u32;
        let frames = rate as usize * 20;
        let seg = sonora::karaoke::DEFAULT_SEGMENT_LEN;
        let track = stereo_sine(rate, frames, 440.0, 660.0);
        let c = Arc::new(AtomicUsize::new(0));
        let factory: SeparatorFactory = Arc::new(move || {
            Ok(Box::new(FakeSeparator {
                segment_len: seg,
                calls: c.clone(),
                delay_fn: Box::new(|_| Duration::ZERO),
                fail_on_call: None,
            }))
        });

        let result = sonora::playback::test_support::run_decode_queue_karaoke(
            rate,
            2,
            &track.samples,
            factory,
        )
        .expect("decode_queue karaoke run");

        assert!(
            result
                .mid_track_events
                .iter()
                .any(|e| matches!(e, KaraokeStatus::Active)),
            "status must reach Active in the middle of the track with HTDemucs segment ({seg} frames); mid_track_events={:?}, all_events={:?}",
            result.mid_track_events,
            result.all_events,
        );
        assert!(
            !result
                .mid_track_events
                .iter()
                .any(|e| matches!(e, KaraokeStatus::Paused)),
            "instant separator must not underrun (Paused) mid-track; mid_track_events={:?}, all_events={:?}",
            result.mid_track_events,
            result.all_events,
        );

        // Verify vocals were actually subtracted throughout steady-state middle of the track (6s..14s).
        for sec in [7usize, 9, 11, 13] {
            let start = rate as usize * sec * 2;
            let end = start + rate as usize * 2;
            let mut max_diff = 0.0f32;
            for (&orig, &out) in track.samples[start..end]
                .iter()
                .zip(result.samples[start..end].iter())
            {
                max_diff = max_diff.max((orig - out).abs());
            }
            assert!(
                max_diff > 0.05,
                "second {sec} should have vocals subtracted in steady state (max_diff={max_diff})"
            );
        }
    }
}
