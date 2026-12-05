//! Real actor → loopback HTTP → SQLite → production events.
#[path = "service_worker/accounts.rs"]
mod accounts;
#[path = "service_worker/artists.rs"]
mod artists;
#[path = "service_worker/artwork.rs"]
mod artwork;
#[path = "service_worker/connection.rs"]
mod connection;
#[path = "service_worker/device_sync.rs"]
mod device_sync;
#[path = "service_worker/feedback.rs"]
mod feedback;
#[path = "service_worker/fixture.rs"]
mod fixture;
#[path = "service_worker/karaoke.rs"]
mod karaoke;
#[path = "service_worker/lifecycle.rs"]
mod lifecycle;
#[path = "service_worker/lyrics.rs"]
mod lyrics;
#[path = "service_worker/metadata.rs"]
mod metadata;
#[path = "service_worker/mix.rs"]
mod mix;
#[path = "service_worker/names.rs"]
mod names;
#[path = "service_worker/playlists.rs"]
mod playlists;
#[path = "service_worker/preferences.rs"]
mod preferences;
#[path = "service_worker/queue.rs"]
mod queue;
#[path = "service_worker/saved_state.rs"]
mod saved_state;
#[path = "service_worker/scrobbles.rs"]
mod scrobbles;
#[path = "service_worker/smart_playlists.rs"]
mod smart_playlists;
#[path = "service_worker/sync.rs"]
mod sync;
#[path = "service_worker/tag_writes.rs"]
mod tag_writes;
#[path = "service_worker/updates.rs"]
mod updates;
