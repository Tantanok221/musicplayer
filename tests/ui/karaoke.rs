//! Karaoke toggle, vocal-level slider, and status indicator in Now Playing.
use crate::common::ui::start;
use gpui_kit::{AppContext, TestAppContext, test::TestWindowExt};
use sonora::{
    karaoke::KaraokeStatus,
    model::{PlaybackSnapshot, Preferences, Track},
    service::Event,
};
use std::sync::Arc;

#[gpui_kit::test]
fn karaoke_toggle_slider_and_status_lifecycle_in_now_playing(cx: &mut TestAppContext) {
    let (_dir, mut fixture, window, _app) = start(cx);
    let playing = Arc::new(Track {
        id: "karaoke-track".into(),
        title: "Karaoke Song".into(),
        artist: "Test Artist".into(),
        ..Default::default()
    });
    fixture
        .backend
        .emit(Event::Lyrics(playing.id.clone(), Err("No lyrics".into())));
    fixture.backend.emit(Event::Playback(PlaybackSnapshot {
        track: Some(playing.clone()),
        queue: Arc::new(vec![playing]),
        queue_ids: Arc::new(vec![1]),
        queue_revision: 1,
        index: Some(0),
        playing: true,
        duration: 180.,
        position: 5.,
        ..Default::default()
    }));
    fixture.settle(window, cx);

    // Open Now Playing via the Now Playing workspace tab.
    fixture.click(window, ("workspace-tab", 4_u64), cx);

    // Initially karaoke is off: toggle is unselected, slider and status are hidden.
    cx.update_window(window, |_, window, _| {
        assert_eq!(window.find("karaoke-toggle").selected(), Some(false));
        assert!(window.try_find("karaoke-vocal-level").is_none());
        assert!(window.try_find("karaoke-status").is_none());
    })
    .unwrap();

    // Click Karaoke toggle -> persists preference, reveals vocal slider.
    fixture.click(window, "karaoke-toggle", cx);
    let prefs: Preferences = fixture.catalog.state("preferences").unwrap();
    assert!(prefs.karaoke, "clicking karaoke toggle must enable karaoke");
    cx.update_window(window, |_, window, _| {
        assert_eq!(window.find("karaoke-toggle").selected(), Some(true));
        assert!(window.find("karaoke-vocal-level").visible());
    })
    .unwrap();

    // Downloading -> Preparing -> Active -> Paused -> Active -> Unavailable status transitions.
    fixture
        .backend
        .emit(Event::KaraokeStatus(KaraokeStatus::Downloading {
            downloaded: 50,
            total: Some(100),
        }));
    fixture.settle(window, cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find("karaoke-status").label(),
            Some("Downloading karaoke model (50%)…")
        );
    })
    .unwrap();

    fixture
        .backend
        .emit(Event::KaraokeStatus(KaraokeStatus::Preparing));
    fixture.settle(window, cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find("karaoke-status").label(),
            Some("Preparing karaoke…")
        );
    })
    .unwrap();

    fixture
        .backend
        .emit(Event::KaraokeStatus(KaraokeStatus::Active));
    fixture.settle(window, cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find("karaoke-status").label(),
            Some("Karaoke active")
        );
    })
    .unwrap();

    fixture
        .backend
        .emit(Event::KaraokeStatus(KaraokeStatus::Paused));
    fixture.settle(window, cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find("karaoke-status").label(),
            Some("Karaoke paused — device too slow")
        );
    })
    .unwrap();

    fixture
        .backend
        .emit(Event::KaraokeStatus(KaraokeStatus::Unavailable(
            "checksum mismatch".into(),
        )));
    fixture.settle(window, cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find("karaoke-status").label(),
            Some("Karaoke unavailable: checksum mismatch")
        );
        assert!(window.find("karaoke-retry").visible());
    })
    .unwrap();

    // Clicking Retry transitions back to Preparing and dispatches RetryKaraoke.
    fixture.expect("RetryKaraoke", |cmd, _| {
        assert!(matches!(cmd, sonora::service::Command::RetryKaraoke));
        vec![]
    });
    fixture.click(window, "karaoke-retry", cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find("karaoke-status").label(),
            Some("Preparing karaoke…")
        );
        assert!(window.try_find("karaoke-retry").is_none());
    })
    .unwrap();

    // Toggle off -> persists karaoke=false, hides slider and status.
    fixture.click(window, "karaoke-toggle", cx);
    let prefs: Preferences = fixture.catalog.state("preferences").unwrap();
    assert!(!prefs.karaoke, "second click must disable karaoke");
    cx.update_window(window, |_, window, _| {
        assert_eq!(window.find("karaoke-toggle").selected(), Some(false));
        assert!(window.try_find("karaoke-vocal-level").is_none());
        assert!(window.try_find("karaoke-status").is_none());
    })
    .unwrap();
}
