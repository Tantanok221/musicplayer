//! Karaoke toggle, vocal-level slider, and status indicator in Now Playing.
use crate::common::ui::{Fixture, start};
use gpui_kit::{AnyWindowHandle, AppContext, TestAppContext, Window, px, test::TestWindowExt};
use sonora::{
    karaoke::KaraokeStatus,
    model::{PlaybackSnapshot, Preferences, Track},
    service::Event,
};
use std::sync::Arc;

#[gpui_kit::test]
fn karaoke_icon_opens_its_vocal_slider_on_hover_and_shows_problems_above_it(
    cx: &mut TestAppContext,
) {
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

    // Karaoke is a small icon; with it off, hovering shows no vocal slider.
    cx.update_window(window, |_, window, cx| {
        let toggle = window.find("karaoke-toggle");
        assert_eq!(toggle.selected(), Some(false));
        assert!(
            toggle.bounds().size.width <= px(32.),
            "an icon, not a text button"
        );
        window.hover("karaoke-toggle", cx);
    })
    .unwrap();
    fixture.settle(window, cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("karaoke-vocal-level").is_none());
        assert!(window.try_find("karaoke-notice").is_none());
    })
    .unwrap();

    // Turning it on saves the preference; the slider waits for a hover.
    fixture.click(window, "karaoke-toggle", cx);
    let prefs: Preferences = fixture.catalog.state("preferences").unwrap();
    assert!(prefs.karaoke, "clicking karaoke toggle must enable karaoke");
    away(&mut fixture, window, cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(window.find("karaoke-toggle").selected(), Some(true));
        assert!(window.try_find("karaoke-vocal-level").is_none());
        assert!(
            window.try_find("karaoke-notice").is_none(),
            "preparing is quiet"
        );
    })
    .unwrap();

    // Hovering the icon opens the vocal slider above it, and it stays open
    // while the pointer moves into it.
    hover(&mut fixture, window, "karaoke-toggle", cx);
    cx.update_window(window, |_, window, _| {
        let level = window.find("karaoke-vocal-level");
        assert_eq!(level.label(), Some("Vocals 0%"));
        assert_above(window, "karaoke-panel");
        assert_eq!(
            window.find("karaoke-status").label(),
            Some("Preparing karaoke…")
        );
    })
    .unwrap();
    hover(&mut fixture, window, "karaoke-vocal-level", cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.find("karaoke-vocal-level").visible())
    })
    .unwrap();
    away(&mut fixture, window, cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("karaoke-vocal-level").is_none())
    })
    .unwrap();

    // Things to know show above the icon without a hover.
    for (status, label) in [
        (
            KaraokeStatus::Downloading {
                downloaded: 50,
                total: Some(100),
            },
            "Downloading karaoke model (50%)…",
        ),
        (KaraokeStatus::Paused, "Karaoke paused — device too slow"),
    ] {
        fixture.backend.emit(Event::KaraokeStatus(status));
        fixture.settle(window, cx);
        cx.update_window(window, |_, window, _| {
            assert_eq!(window.find("karaoke-notice").label(), Some(label));
            assert_above(window, "karaoke-notice");
            assert!(window.try_find("karaoke-retry").is_none());
        })
        .unwrap();
    }
    fixture
        .backend
        .emit(Event::KaraokeStatus(KaraokeStatus::Active));
    fixture.settle(window, cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("karaoke-notice").is_none())
    })
    .unwrap();

    // An error shows above the icon with Retry; there is no slider to open.
    fixture
        .backend
        .emit(Event::KaraokeStatus(KaraokeStatus::Unavailable(
            "checksum mismatch".into(),
        )));
    fixture.settle(window, cx);
    hover(&mut fixture, window, "karaoke-toggle", cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find("karaoke-notice").label(),
            Some("Karaoke unavailable: checksum mismatch")
        );
        assert_above(window, "karaoke-notice");
        assert!(window.find("karaoke-retry").visible());
        assert!(window.try_find("karaoke-vocal-level").is_none());
    })
    .unwrap();

    // Retry asks the worker again and clears the error.
    fixture.expect("RetryKaraoke", |cmd, _| {
        assert!(matches!(cmd, sonora::service::Command::RetryKaraoke));
        vec![]
    });
    fixture.click(window, "karaoke-retry", cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("karaoke-notice").is_none());
        assert!(window.try_find("karaoke-retry").is_none());
    })
    .unwrap();

    // Turning it off saves the preference and closes everything.
    fixture.click(window, "karaoke-toggle", cx);
    let prefs: Preferences = fixture.catalog.state("preferences").unwrap();
    assert!(!prefs.karaoke, "second click must disable karaoke");
    cx.update_window(window, |_, window, _| {
        assert_eq!(window.find("karaoke-toggle").selected(), Some(false));
        assert!(window.try_find("karaoke-vocal-level").is_none());
        assert!(window.try_find("karaoke-notice").is_none());
    })
    .unwrap();
}

fn hover(
    fixture: &mut Fixture,
    window: AnyWindowHandle,
    id: &'static str,
    cx: &mut TestAppContext,
) {
    cx.update_window(window, |_, window, cx| window.hover(id, cx))
        .unwrap();
    fixture.settle(window, cx);
}

/// Moves the pointer off the karaoke controls, onto the workspace tabs.
fn away(fixture: &mut Fixture, window: AnyWindowHandle, cx: &mut TestAppContext) {
    cx.update_window(window, |_, window, cx| {
        window.hover(("workspace-tab", 4_u64), cx)
    })
    .unwrap();
    fixture.settle(window, cx);
}

/// `id` floats directly above the karaoke icon.
fn assert_above(window: &mut Window, id: &'static str) {
    let toggle = window.find("karaoke-toggle").bounds();
    let above = window.find(id).bounds();
    assert!(
        above.origin.y + above.size.height <= toggle.origin.y + px(1.),
        "{id} {above:?} is not above the icon {toggle:?}"
    );
    assert!(above.origin.x <= toggle.origin.x + toggle.size.width);
    assert!(above.origin.x + above.size.width >= toggle.origin.x);
}
