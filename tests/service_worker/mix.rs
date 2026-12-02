//! Instant Mix, Artist Radio, artist shuffle and continuing a queue that runs
//! out, answered by the server's similarity endpoints (AudioMuse-AI through
//! Navidrome's plugin, or plain getSimilarSongs).
use crate::fixture::{Fixture, Library, Request, WAIT, event, song, synced};
use sonora::{
    mix::Ending,
    model::{PlaybackSnapshot, Preferences, RepeatMode},
    playback::{Placement, PlayerCommand},
    service::{Command, Event, test_support::Worker},
};
use std::{sync::Arc, time::Instant};

fn library(sonic: bool) -> Library {
    Library {
        tracks: vec![
            song("song", "album"),
            song("other-song", "other-album"),
            song("third-song", "album"),
        ],
        sonic_similarity: sonic,
        similar: vec![
            // The seed itself comes back too; it must not play twice.
            ("song", vec!["third-song", "song", "other-song"]),
            ("other-song", vec!["song", "third-song"]),
            ("artist", vec!["third-song", "other-song"]),
        ],
        ..Library::default()
    }
}

fn sonic(id: &str, count: &str) -> Request {
    Request::new(
        "getSonicSimilarTracks.view",
        &[("id", id), ("count", count)],
    )
}

fn similarity_requests(fixture: &Fixture) -> Vec<Request> {
    fixture
        .requests()
        .into_iter()
        .filter(|request| {
            matches!(
                request.endpoint.as_str(),
                "getSonicSimilarTracks.view" | "getSimilarSongs.view" | "getSimilarSongs2.view"
            )
        })
        .collect()
}

/// The next queue replacement the worker sends to the controlled player.
fn replaced(worker: &Worker) -> (Vec<String>, usize) {
    let deadline = Instant::now() + WAIT;
    loop {
        let command = worker
            .player_commands()
            .recv_deadline(deadline)
            .expect("a queue replacement before the deadline");
        if let PlayerCommand::Replace(tracks, at) = command {
            return (tracks.iter().map(|track| track.id.clone()).collect(), at);
        }
    }
}

fn no_replacement(worker: &Worker) {
    assert!(
        !worker
            .player_commands()
            .try_iter()
            .any(|command| matches!(command, PlayerCommand::Replace(..))),
        "the queue must stay as it was"
    );
}

#[test]
fn instant_mix_plays_the_song_then_its_sonic_matches() {
    let fixture = Fixture::new(library(true));
    fixture.seed();
    let mut worker = fixture.start();
    synced(&worker);
    worker.service().send(Command::InstantMix("song".into()));
    fixture.wait_request(&sonic("song", "50"));
    assert_eq!(
        replaced(&worker),
        (
            vec!["song".into(), "third-song".into(), "other-song".into()],
            0
        )
    );
    worker.shutdown(WAIT).unwrap();
    fixture.finish();
}

#[test]
fn instant_mix_uses_similar_songs_when_the_server_has_no_sonic_similarity() {
    let fixture = Fixture::new(library(false));
    fixture.seed();
    let mut worker = fixture.start();
    synced(&worker);
    worker
        .service()
        .send(Command::InstantMix("other-song".into()));
    fixture.wait_request(&Request::new(
        "getSimilarSongs.view",
        &[("id", "other-song"), ("count", "50")],
    ));
    assert_eq!(
        replaced(&worker),
        (
            vec!["other-song".into(), "song".into(), "third-song".into()],
            0
        )
    );
    assert!(
        !similarity_requests(&fixture)
            .iter()
            .any(|request| request.endpoint == "getSonicSimilarTracks.view"),
        "an unadvertised extension must not be called"
    );
    worker.shutdown(WAIT).unwrap();
    fixture.finish();
}

#[test]
fn instant_mix_without_matches_or_with_a_failing_server_keeps_the_queue() {
    let fixture = Fixture::new(library(true));
    fixture.seed();
    let mut worker = fixture.start();
    synced(&worker);
    worker
        .service()
        .send(Command::InstantMix("third-song".into()));
    event(
        &worker,
        |event| matches!(event, Event::Status(message) if message.starts_with("No similar songs")),
    );
    no_replacement(&worker);

    fixture.edit_library(|library| library.fail_enrichment = true);
    worker.service().send(Command::InstantMix("song".into()));
    let deadline = Instant::now() + WAIT;
    let error = loop {
        if let Event::Error(message) = worker.events().recv_deadline(deadline).unwrap() {
            break message;
        }
    };
    assert!(
        error.starts_with("Could not start Instant Mix"),
        "error: {error}"
    );
    assert!(!error.contains("t="), "errors must not carry credentials");
    no_replacement(&worker);
    worker.shutdown(WAIT).unwrap();
    fixture.finish();
}

#[test]
fn a_slow_earlier_instant_mix_does_not_replace_a_later_one() {
    let fixture = Fixture::new(Library {
        hold_endpoint: Some("getSonicSimilarTracks.view"),
        ..library(true)
    });
    fixture.seed();
    let mut worker = fixture.start();
    synced(&worker);
    worker.service().send(Command::InstantMix("song".into()));
    fixture.wait_request(&sonic("song", "50"));
    fixture.edit_library(|library| library.hold_endpoint = None);
    worker
        .service()
        .send(Command::InstantMix("other-song".into()));
    assert_eq!(
        replaced(&worker).0,
        ["other-song", "song", "third-song"],
        "the later mix plays"
    );
    fixture.resume_held();
    // A third mix after the stale reply was released: only it may follow.
    worker.service().send(Command::InstantMix("song".into()));
    assert_eq!(replaced(&worker).0, ["song", "third-song", "other-song"]);
    no_replacement(&worker);
    worker.shutdown(WAIT).unwrap();
    fixture.finish();
}

#[test]
fn artist_radio_plays_songs_similar_to_the_artist() {
    let fixture = Fixture::new(library(true));
    fixture.seed();
    let mut worker = fixture.start();
    synced(&worker);
    worker.service().send(Command::ArtistRadio(
        "Fixture Artist".into(),
        "artist".into(),
    ));
    fixture.wait_request(&Request::new(
        "getSimilarSongs2.view",
        &[("id", "artist"), ("count", "50")],
    ));
    assert_eq!(
        replaced(&worker),
        (vec!["third-song".into(), "other-song".into()], 0)
    );

    fixture.edit_library(|library| library.fail_enrichment = true);
    worker.service().send(Command::ArtistRadio(
        "Fixture Artist".into(),
        "artist".into(),
    ));
    let deadline = Instant::now() + WAIT;
    let error = loop {
        if let Event::Error(message) = worker.events().recv_deadline(deadline).unwrap() {
            break message;
        }
    };
    assert!(error.starts_with("Could not start Artist Radio"), "{error}");
    no_replacement(&worker);
    worker.shutdown(WAIT).unwrap();
    fixture.finish();
}

#[test]
fn shuffle_artist_plays_every_library_song_by_the_artist() {
    let fixture = Fixture::new(library(true));
    fixture.seed();
    let mut worker = fixture.start();
    synced(&worker);
    worker.service().send(Command::ShuffleArtist(
        "Fixture Artist".into(),
        "artist".into(),
    ));
    let (mut ids, at) = replaced(&worker);
    ids.sort();
    assert_eq!(
        (ids, at),
        (
            vec!["other-song".into(), "song".into(), "third-song".into()],
            0
        )
    );

    worker
        .service()
        .send(Command::ShuffleArtist("Nobody".into(), "nobody".into()));
    event(
        &worker,
        |event| matches!(event, Event::Status(message) if message == "No songs by Nobody in your library."),
    );
    no_replacement(&worker);
    assert!(similarity_requests(&fixture).is_empty());
    worker.shutdown(WAIT).unwrap();
    fixture.finish();
}

/// The worker's view of this device playing the last song of `ids`. The
/// paused test player has no audio output, so it never reports playing; the
/// snapshot-to-`QueueEnding` step is covered by `mix::QueueEnd` unit tests.
fn ending(fixture: &Fixture, worker: &Worker, ids: &[&str], revision: u64) -> Ending {
    let queue = fixture
        .catalog()
        .by_ids(&ids.iter().map(|id| id.to_string()).collect::<Vec<_>>())
        .unwrap();
    worker.publish_playback(PlaybackSnapshot {
        track: queue.last().cloned(),
        index: Some(queue.len() - 1),
        queue_ids: Arc::new((1..=queue.len() as u64).collect()),
        queue: Arc::new(queue),
        queue_revision: revision,
        playing: true,
        ..PlaybackSnapshot::default()
    });
    let ending = Ending {
        seed: ids.last().unwrap().to_string(),
        revision,
    };
    worker.service().send(Command::QueueEnding(ending.clone()));
    ending
}

/// The next songs the worker appends to the controlled player's queue.
fn appended(worker: &Worker) -> Vec<String> {
    let deadline = Instant::now() + WAIT;
    loop {
        let command = worker
            .player_commands()
            .recv_deadline(deadline)
            .expect("songs appended before the deadline");
        match command {
            PlayerCommand::Insert(tracks, Placement::Last) => {
                return tracks.iter().map(|track| track.id.clone()).collect();
            }
            PlayerCommand::Insert(..) | PlayerCommand::Replace(..) => {
                panic!("auto mix must only append")
            }
            _ => {}
        }
    }
}

#[test]
fn auto_mix_adds_unqueued_similar_songs_when_the_last_song_starts() {
    let fixture = Fixture::new(library(true));
    fixture.seed();
    let mut worker = fixture.start();
    synced(&worker);
    ending(&fixture, &worker, &["third-song", "other-song"], 4);
    fixture.wait_request(&sonic("other-song", "25"));
    assert_eq!(
        appended(&worker),
        ["song"],
        "queued songs are not added again"
    );
    worker.shutdown(WAIT).unwrap();
    fixture.finish();
}

#[test]
fn auto_mix_stays_off_when_disabled_or_repeating() {
    let fixture = Fixture::new(library(true));
    fixture.seed();
    let mut worker = fixture.start();
    synced(&worker);
    for prefs in [
        Preferences {
            auto_mix: false,
            ..Preferences::default()
        },
        Preferences {
            repeat: RepeatMode::All,
            ..Preferences::default()
        },
    ] {
        worker.service().send(Command::Preferences(prefs));
        ending(&fixture, &worker, &["other-song"], 1);
    }
    worker
        .service()
        .send(Command::Preferences(Preferences::default()));
    ending(&fixture, &worker, &["song"], 2);
    assert_eq!(appended(&worker), ["third-song", "other-song"]);
    assert_eq!(
        similarity_requests(&fixture),
        [sonic("song", "25")],
        "only the enabled, non-repeating queue asks for more"
    );
    worker.shutdown(WAIT).unwrap();
    fixture.finish();
}

#[test]
fn auto_mix_drops_songs_for_a_queue_that_changed_meanwhile() {
    let mut library = library(true);
    library.tracks.push(song("stale-song", "other-album"));
    library.similar[0].1 = vec!["stale-song"];
    let fixture = Fixture::new(Library {
        hold_endpoint: Some("getSonicSimilarTracks.view"),
        ..library
    });
    fixture.seed();
    let mut worker = fixture.start();
    synced(&worker);
    ending(&fixture, &worker, &["song"], 1);
    fixture.wait_request(&sonic("song", "25"));
    fixture.edit_library(|library| library.hold_endpoint = None);
    // The queue was replaced while the server answered.
    ending(&fixture, &worker, &["other-song"], 2);
    fixture.wait_request(&sonic("other-song", "25"));
    assert_eq!(appended(&worker), ["song", "third-song"]);
    fixture.resume_held();
    // Another ending after the stale reply was released: only it may append.
    ending(&fixture, &worker, &["third-song", "other-song"], 3);
    assert_eq!(
        appended(&worker),
        ["song"],
        "a reply for an old queue must not add songs"
    );
    worker.shutdown(WAIT).unwrap();
    fixture.finish();
}
