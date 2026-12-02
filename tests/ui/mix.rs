//! Instant Mix from a song's menu, Shuffle and Artist Radio on the artist page,
//! and the setting that continues a queue with similar songs.
use crate::common::ui::{ARTIST, ARTIST_TARGET, start};
use crate::settings::page;
use gpui_kit::{AppContext, TestAppContext, test::TestWindowExt};
use sonora::{model::Preferences, platform::shortcut, service::Command};

#[gpui_kit::test]
fn a_song_menu_starts_an_instant_mix_from_that_song(cx: &mut TestAppContext) {
    let (_dir, mut f, window, _) = start(cx);
    f.click(window, ("workspace-tab", 1_u64), cx);
    f.click(window, "main-view-menu", cx);
    f.menu_item(window, "Tracks", cx);
    cx.update_window(window, |_, window, cx| {
        window.right_click("row-flat-track-2", cx)
    })
    .unwrap();
    f.settle(window, cx);
    f.expect("instant mix", |command, _| {
        assert!(
            matches!(&command, Command::InstantMix(id) if id == "track-2"),
            "Instant Mix starts from the clicked song"
        );
        vec![]
    });
    f.menu_item(window, "Instant Mix", cx);
    f.assert_script_finished();
}

#[gpui_kit::test]
fn the_artist_page_shuffles_the_artist_and_starts_artist_radio(cx: &mut TestAppContext) {
    let (_dir, mut f, window, _) = start(cx);
    f.click(window, "new-tab", cx);
    f.click(window, ARTIST_TARGET, cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(window.find("artist-shuffle").label(), Some("Shuffle"));
        assert_eq!(window.find("artist-radio").label(), Some("Artist Radio"));
    })
    .unwrap();
    f.expect("shuffle artist", |command, _| {
        assert!(
            matches!(&command, Command::ShuffleArtist(name, id) if name == ARTIST && id == "artist-1")
        );
        vec![]
    });
    f.click(window, "artist-shuffle", cx);
    f.expect("artist radio", |command, _| {
        assert!(
            matches!(&command, Command::ArtistRadio(name, id) if name == ARTIST && id == "artist-1")
        );
        vec![]
    });
    f.click(window, "artist-radio", cx);
    f.assert_script_finished();
}

#[gpui_kit::test]
fn continuing_with_similar_songs_is_on_until_turned_off(cx: &mut TestAppContext) {
    let (_dir, mut f, window, _) = start(cx);
    let saved = |f: &crate::common::ui::Fixture| {
        f.catalog
            .state::<Preferences>("preferences")
            .unwrap()
            .auto_mix
    };
    let checked = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, _| window.find("auto-mix").checked())
            .unwrap()
    };
    f.press(window, shortcut("cmd-,", "ctrl-,"), cx);
    page(&mut f, window, "Playback", cx);
    assert_eq!(checked(cx), Some(true));
    f.click(window, "auto-mix", cx);
    assert_eq!(checked(cx), Some(false));
    assert!(!saved(&f), "turning it off is saved");
    f.click(window, "auto-mix", cx);
    assert_eq!(checked(cx), Some(true));
    assert!(saved(&f));
    f.assert_script_finished();
}
