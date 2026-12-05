//! Other spellings of Japanese and Chinese artist names, looked up after a sync.
use crate::fixture::{Fixture, Library, Request, WAIT, album, event, song, synced};
use sonora::{
    model::{Album, LibraryQuery, Track},
    service::{Command, Event, test_support::Worker},
};
use std::time::Instant;

fn credited(id: &str, artist: &str) -> (Track, Album) {
    let album_id = format!("{id}-album");
    let track = Track {
        artist: artist.into(),
        album_artist: artist.into(),
        ..song(id, &album_id)
    };
    let album = Album {
        artist: artist.into(),
        ..album(&album_id)
    };
    (track, album)
}

fn library(artists: &[(&str, &str)]) -> Library {
    let (tracks, albums) = artists
        .iter()
        .map(|(id, artist)| credited(id, artist))
        .unzip();
    Library {
        tracks,
        albums,
        ..Library::default()
    }
}

/// The IDs of the tracks a search finds.
fn search(worker: &Worker, text: &str) -> Vec<String> {
    let request = worker.service().query(LibraryQuery {
        text: text.into(),
        ..Default::default()
    });
    let Event::View(_, view) = event(
        worker,
        |event| matches!(event, Event::View(id, _) if *id == request),
    ) else {
        unreachable!()
    };
    view.tracks.iter().map(|track| track.id.clone()).collect()
}

/// Searches until `text` finds `id`, as lookups finish in the background.
fn wait_until_found(worker: &Worker, text: &str, id: &str) {
    let deadline = Instant::now() + WAIT;
    while !search(worker, text).contains(&id.to_string()) {
        assert!(Instant::now() < deadline, "{text:?} never found {id}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn lookups(fixture: &Fixture) -> Vec<Request> {
    fixture
        .requests()
        .into_iter()
        .filter(|request| request.endpoint.starts_with("names/"))
        .collect()
}

#[test]
fn synced_japanese_artists_get_searchable_spellings_from_wikidata_then_vocadb() {
    let fixture = Fixture::new(Library {
        wikidata_names: vec![("米津玄師", vec!["Kenshi Yonezu", "Hachi Vocaloid"])],
        vocadb_names: vec![("可不", vec!["KAFU", "Artificial Singing Synthesizer"])],
        ..library(&[
            ("lemon", "米津玄師"),
            ("phony", "ツミキ feat. 可不"),
            ("gone", "coldrain"),
        ])
    });
    let mut worker = fixture.start();
    worker.wait_ready(WAIT).unwrap();
    synced(&worker);
    assert!(
        search(&worker, "vocaloid").is_empty(),
        "nothing is known before the lookup"
    );

    wait_until_found(&worker, "vocaloid", "lemon");
    wait_until_found(&worker, "synthesizer", "phony");
    // One Wikidata request for every name, then VocaDB for those it didn't know.
    // Latin names such as coldrain are never looked up.
    assert_eq!(
        lookups(&fixture),
        [
            Request::new("names/wikidata", &[("names", "ツミキ,可不,米津玄師")]),
            Request::new(
                "names/vocadb",
                &[("query", "ツミキ"), ("nameMatchMode", "Exact")]
            ),
            Request::new(
                "names/vocadb",
                &[("query", "可不"), ("nameMatchMode", "Exact")]
            ),
        ]
    );

    // A later sync asks about nothing it already checked.
    worker.service().send(Command::Refresh);
    synced(&worker);
    assert_eq!(search(&worker, "synthesizer"), ["phony"]);
    assert_eq!(lookups(&fixture).len(), 3);
    worker.shutdown(WAIT).unwrap();
    fixture.finish();
}

#[test]
fn a_failed_name_lookup_is_retried_on_the_next_sync() {
    let fixture = Fixture::new(Library {
        wikidata_names: vec![("米津玄師", vec!["Hachi Vocaloid"])],
        vocadb_names: vec![("可不", vec!["Artificial Singing Synthesizer"])],
        vocadb_busy: 1,
        ..library(&[("lemon", "米津玄師"), ("phony", "可不")])
    });
    let mut worker = fixture.start();
    worker.wait_ready(WAIT).unwrap();
    synced(&worker);
    wait_until_found(&worker, "vocaloid", "lemon");
    fixture.wait_request(&Request::new(
        "names/vocadb",
        &[("query", "可不"), ("nameMatchMode", "Exact")],
    ));
    assert!(search(&worker, "synthesizer").is_empty(), "VocaDB was busy");

    worker.service().send(Command::Refresh);
    synced(&worker);
    wait_until_found(&worker, "synthesizer", "phony");
    // The retry asks only about the name the failed lookup never answered.
    assert_eq!(
        lookups(&fixture),
        [
            Request::new("names/wikidata", &[("names", "可不,米津玄師")]),
            Request::new(
                "names/vocadb",
                &[("query", "可不"), ("nameMatchMode", "Exact")]
            ),
            Request::new("names/wikidata", &[("names", "可不")]),
            Request::new(
                "names/vocadb",
                &[("query", "可不"), ("nameMatchMode", "Exact")]
            ),
        ]
    );
    worker.shutdown(WAIT).unwrap();
    fixture.finish();
}
