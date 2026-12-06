# Testing guide for agents

## Commands

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --features test-support -- -D warnings
cargo test --locked --features test-support
scripts/test-ui.sh
scripts/test-service.sh
```

`cargo test --locked --features test-support` runs everything: unit tests,
ordinary integration tests, and the feature-gated `ui`, `service_worker` and
`player_queue` targets. Plain `cargo test` skips those three targets and is not
a substitute before pushing.

`scripts/test-ui.sh` and `scripts/test-service.sh` run one target, accept a test
filter (`scripts/test-ui.sh playlists::`, add `--exact` for one scenario), save
`test.log` and `environment.txt` under `target/{ui,service}-test-artifacts/`,
and fail when no test ran. `scripts/test-service-repeat.sh [runs]` repeats the
worker suite to expose flaky timing.

## Feature map

| Feature | UI code (`src/ui/`) | Pure logic | Tests |
| --- | --- | --- | --- |
| Tabs, Back/Forward | `tabs.rs`, `navigation.rs` | `browser::{Tabs, History}` | `tests/ui/tabs.rs`, `tests/browser.rs` |
| Library search (every word in any order, romaji/kana/pinyin readings of Japanese and Chinese names, exact matches ranked first) | `ui.rs` (search box), `library.rs` | `catalog::Search`, `readings::{rank, fold, romaji, search_word}`, `Catalog::credit_names` | `tests/catalog.rs`, `tests/ui/explorer.rs`, `readings` unit tests |
| Other spellings of Japanese and Chinese artist names, looked up after a sync (Wikidata, then VocaDB) | — | `names::NameLookup`, `Catalog::{names_to_look_up, save_name_aliases}` | `tests/service_worker/names.rs`, `tests/catalog.rs`, `names` unit tests |
| Music Explorer, navigator, sorting, cover settling, album panel songs and their featured artists | `library.rs`, `navigator.rs`, `sorting_controls.rs`, `albums.rs`, `tracks.rs` | `catalog`, `sorting`, `browser`, `ui::library::ArtSettle`, `panel_songs::{PanelSongs, featured_artists}` | `tests/ui/{explorer,large_library}.rs`, `tests/ui/artists.rs` (featured artist opening its page), `tests/{sorting,catalog,navigator}.rs`, `ui::library` and `panel_songs` unit tests |
| Album and song favorites/ratings | `feedback.rs`, `album_feedback.rs` | `feedback::{Feedback, optimistic_*}` | `tests/ui/{album_feedback,song_feedback,worker}.rs`, `tests/service_worker/feedback.rs`, `feedback` unit tests |
| Artist pages, albums | `artist_page.rs`, `albums.rs` | `artists`, `discography` | `tests/ui/artists.rs`, `tests/service_worker/{artists,metadata}.rs` |
| Listening history clients (unused since Discover was removed) | — | `history` (`ListeningHistory`, `HistorySources`, `seasons_between`, `stale_seasons`), `listenbrainz`, `lastfm` | unit tests in `src/history.rs` and `src/listenbrainz.rs`, `tests/history.rs`, `tests/platform.rs` |
| Missing releases, downloads | `downloads.rs` | `slskd` | `tests/ui/downloads.rs`, `tests/slskd.rs` |
| Queue and playback controls | `queue_controls.rs`, `tracks.rs`, `player_bar.rs` | `playback`, `playback::queue`, `ui::queue_controls::reorder` | `tests/ui/playback.rs`, `tests/player_queue.rs`, `tests/service_worker/queue.rs`, `ui::queue_controls::reorder` unit tests |
| Similar songs: Instant Mix (song menu), artist Shuffle and Artist Radio, and continuing a queue that runs out (Settings → Playback), using the OpenSubsonic `sonicSimilarity` extension when offered (AudioMuse-AI via Navidrome's plugin) or `getSimilarSongs`/`getSimilarSongs2` | `context_menu.rs`, `artist_page.rs`, `settings.rs` | `mix::{MixKind, QueueEnd, Ending}` (unit tests), `Server::{similar_songs, artist_radio}` | `tests/ui/mix.rs`, `tests/service_worker/mix.rs` (sonic and fallback endpoints, no matches, server failure, a slow earlier mix, shuffle, queue continuation off/repeating, stale replies for a changed queue). The worker's paused player has no audio output and never reports playing, so the snapshot-to-`QueueEnding` step is covered by `mix::QueueEnd` unit tests, not an integration scenario |
| Now Playing, lyrics, backdrop | `now_playing.rs`, `information.rs` | `lyrics`, `backdrop`, `visualizer` | `tests/ui/{lyrics,backdrop}.rs`, `tests/service_worker/{artwork,lyrics}.rs`, `server` artwork-pruning unit tests |
| Real-time karaoke vocal removal (Now Playing icon, hover vocal slider, notices above it; ONNX Runtime packaged by `scripts/onnxruntime.sh`) | `karaoke.rs`, `now_playing.rs`, `events.rs` | `karaoke` (pipeline, overlap-add, resampling, mixer, model download/checksum, `OrtVocalSeparator`), `ui::karaoke::KaraokeUi` | `tests/player_queue.rs` (`karaoke_pipeline::`), `tests/service_worker/karaoke.rs`, `tests/ui/karaoke.rs`, `ui::karaoke` unit tests |
| Metadata Properties tab | `information.rs` | `metadata::properties` | `tests/ui/metadata.rs`, `metadata` unit tests |
| Opt-in album deletion and confirmation | `context_menu.rs` | `tags::resolve` | `tests/ui/tag_editor.rs`, `tests/service_worker/tag_writes.rs` |
| Opt-in tag editing (a dialog), song multi-select, review, MusicBrainz lookup (album, song, several albums, pasted link, busy retries, edition-note and artist-spelling fallbacks, ranking), cover art, genre limit, tags from file names, AcoustID, queued background tag jobs with a progress bar, in-place FLAC tag-area rewrites with a full-copy fallback, journal, interrupted-write restore and cleanup, undo, rescan | `tag_editor.rs`, `tracks.rs`, `settings.rs`, `context_menu.rs` | `tags::{EditorForm, resolve, write, write_keeping, restore_head, staged_path, discard_staged, with_covers, TagProgress, TagJobs}`, `Catalog::keep_tag_head`, `autotag::{match_tracks, parse_link, from_path, album_titles, rank, AlbumBatch}`, `fingerprint::fingerprint`, `selection::TrackSelection`, `MusicBrainz::{search_releases, release, front_cover, identify}`, `Catalog::journal_tag_edit` | `tests/ui/tag_editor.rs`, `tests/service_worker/tag_writes.rs`, `tags`, `autotag`, `fingerprint` and `selection` unit tests |
| Playlists (track/album views, selectable metadata columns and artist/album/genre links, including smart/read-only playlists) | `playlists.rs`, `albums.rs`, `tracks.rs`, `settings.rs`, `navigation.rs`, `navigator.rs`, `context_menu.rs` | `playlists::{Playlists, PlaylistView, PlaylistAlbum, PlaylistColumn, PlaylistColumns, PlaylistEntry, is_smart, refresh_due}` | `tests/ui/{playlists,worker}.rs`, `tests/service_worker/{playlists,preferences,queue}.rs` |
| Playlist creation (manual or smart, including track, album and queue entry points) | `playlist_creation.rs`, `navigator.rs`, `context_menu.rs`, `queue_controls.rs` | `playlists::Creation`, `smart_editor` | `tests/ui/{playlists,smart_playlists,worker}.rs`, `playlists` unit tests |
| Native smart playlist editor, sign-in and background session renewal | `smart_playlists.rs`, `navigator.rs`, `playlists.rs` | `smart_editor`, `smart_rules`, `server::native`, `service::native`, `platform::NativeToken` | `tests/ui/{smart_playlists,worker}.rs`, `tests/service_worker/smart_playlists.rs`, `smart_editor`, `smart_rules` and `service::native` unit tests, `tests/platform.rs` |
| Sign-in, connection summary and saved-server check, accounts | `settings.rs`, `events.rs`, `chrome.rs` | `platform`, `ui::{account_cache,sign_in}` | `tests/ui/{settings,worker}.rs`, `tests/service_worker/{accounts,connection}.rs`, `ui::{account_cache,sign_in}` unit tests |
| slskd setup and connection check | `slskd_settings.rs`, `events.rs` | `slskd`, `platform` | `tests/ui/{settings,worker}.rs`, `tests/service_worker/connection.rs`, `tests/slskd.rs`, `ui::slskd_settings` unit tests |
| Light/dark theme | `settings.rs` | | `tests/ui/appearance.rs` |
| Settings save confirmation and errors | `settings.rs` | `settings_save::SaveFeedback` | `tests/ui/settings.rs`, `tests/service_worker/{discover,preferences}.rs`, `settings_save` unit tests |
| Volume, mute, shuffle, repeat | `player_bar.rs` | | `tests/ui/playback.rs`, `tests/service_worker/preferences.rs` |
| Device sync, shared preferences, remote playback, transfer, and server queue | `devices.rs`, `player_bar.rs`, `settings.rs` | `sync`, `service::device_sync`, `service::play_queue` | `tests/ui/devices.rs`, `tests/ui/appearance.rs`, `tests/service_worker/device_sync.rs`, `crates/sonora-sync/tests/relay.rs` |
| Local network sync: Navidrome trust, published addresses, direct device links, remote control, remote queue edits, transfer, and relay fallback | `settings.rs`, `devices.rs`, `queue_controls.rs` | `sync::lan`, `sync::mesh` (active-device claims, takeover, and a playing device outranking a paused claim on link, transfer, settings; unit tests), `ui::devices` menu choices (unit tests), `sync::lan_security`, `sync::lan_registry`, `sync::transport`, `service::device_sync` | `tests/ui/settings.rs` (reachability labels, port, revoke), `tests/ui/devices.rs` (another device is controlled only once chosen in Devices, remote queue panel and edits, track information and lyrics follow the controlled device), `tests/service_worker/device_sync.rs` (connect through published addresses, remembered port, no automatic following, playing locally takes over, a restarted device that plays straight away stays active, controller commands and queue edits including stale edits, transfer and its failure, saved server queue is never offered for resume, one link per device, untrusted and revoked keys, offline cache, relay fallback), `crates/sonora-sync/tests/relay/settings.rs` |
| Self-update (Linux binary, macOS app bundle) from signed GitHub releases, Settings → About, and the status bar's restart button | `updates.rs`, `chrome.rs`, `settings.rs` | `update` (manifest signature and target, asset names, labels; unit tests incl. an OpenSSL-signed vector), `update::bundle` (where a bundle can update: translocated and read-only folders; folder swap and its failure), `service::updates` | `tests/ui/updates.rs` (labels incl. the reason updates are unavailable), `tests/service_worker/updates.rs` (newer release installs once, unsigned/tampered/older/unknown releases are refused, restart only after an install; the whole bundle is replaced and a stale staging folder is cleared; a bad checksum, failed verification, failed swap, missing executable or other-platform manifest leaves the app alone; unavailable builds report why; on macOS, real `ditto`, `codesign` and `renamex_np` on ad-hoc signed bundles). The relaunch after exit (`update::relaunch_after_exit`, `open -n` on macOS) spawns a real process and is not covered |
| Panel layout, window size and position | `settings.rs`, `window.rs` | `ui::restored_window_bounds` | `tests/ui/layout.rs`, `tests/service_worker/preferences.rs` |
| Service events reaching the view | `events.rs` | | all UI scenarios |
| Saved-state format compatibility | | `model`, `catalog`, `service::restore_queue` | `tests/service_worker/saved_state.rs`, `tests/fixtures/saved_state/` |
| Sync, scrobbles, shutdown | | `service`, `catalog`, `listening` | `tests/service_worker/{sync,scrobbles,lifecycle}.rs` |

`src/ui.rs` holds only the `MusicApp` struct, `new()`, actions and `Render`.

## Test layers

| Layer | Target and root | Modules | Fixture |
| --- | --- | --- | --- |
| Production view, controlled service | `ui`: `tests/ui.rs` | `tests/ui/<feature>.rs` | `tests/common/ui/` |
| Production view, real worker and loopback HTTP | `ui`: `tests/ui.rs` | `tests/ui/worker.rs` | `tests/service_worker/fixture.rs` |
| Real service worker, loopback HTTP, SQLite | `service_worker`: `tests/service_worker.rs` | `tests/service_worker/<feature>.rs` | `tests/service_worker/fixture.rs` |
| Real paused player actor | `player_queue`: `tests/player_queue.rs` | single file | `playback::test_support` |
| Unit and ordinary integration tests | `#[cfg(test)]` modules and `tests/*.rs` | per file | per file |

Rules:

- Target roots only declare modules. Put scenarios in the feature module; add a
  new module (`#[path = "<target>/<feature>.rs"]`) and a feature map row for a
  new feature. Do not add a `[[test]]` target per feature.
- The module name is the filter. Refer to scenarios as `module::name`.
- Pure state and transition logic belongs outside the view, with unit tests that
  include failure and edge cases. Interaction and wiring belong in UI or worker
  scenarios. Use both when a feature has logic and interaction.

## Writing UI scenarios

- Start with `common::ui::start(cx)`. It mounts the production `MusicApp` with a
  `ControlledService`, an isolated SQLite catalog and a small seeded library.
- Drive real input: `fixture.click`, `press`, `search`, `menu_item`, or
  `window.input`/scroll. Never call `MusicApp::event` or click callbacks
  directly, and never assign the model field the feature should update.
- Assert visible state (labels, selected/disabled state, geometry) together with
  the emitted command or persisted result. `tab_state()` is a read-only helper.
- Answer commands with `Fixture::expect(label, |command, catalog| events)` and
  finish with `assert_script_finished()`. Unexpected commands fail the scenario.
  Keep shared defaults in `pump()` minimal.
- Held responses: `hold_queries`/`deliver_query` for stale results,
  `confirm_mutation`/`fail_mutation` for album feedback, `capture_playback` for
  play intents. Emit `Event::Playback` to drive playback snapshots.
- Use the bounded `settle` pump and `cx.executor().advance_clock`, never sleeps.
- Targets use domain IDs (`("workspace-tab", id)`, `album-favorite-{id}`,
  `navigator-facet-{mode}-{id}`), registered with `.test_support()`.

## Writing worker scenarios

- `Fixture::new(Library { .. })` starts a strict loopback HTTP server with
  isolated paths. `seed()` pre-fills the catalog; `start()` or `start_paused()`
  runs the real worker.
- Declare mutations with `expect_mutation(request, succeeds)`, wait with
  `wait_request` and the `event`/`synced`/`view` helpers, and end with
  `worker.shutdown(WAIT)` and `fixture.finish()`, which fails on unexpected or
  unconsumed requests.
- All waits use deadlines on real signals.

## Diagnostics and boundaries

Never Debug-dump `Command` values or authenticated URLs; some carry credentials.
Fixture strings stay synthetic and logged fields stay allowlisted.

These suites run in process. They do not cover the packaged app, native
accessibility, pixels or physical audio. Backdrop scenarios check image-layer
identity, geometry and fallback, not blur or animation. The GPUI test platform
cannot inject native window moves, so window-position coverage starts from a
nonzero origin instead of dragging. Say so in review evidence when a change
depends on those.
