use crate::{
    artists::{ArtistPageData, ArtistProfile, TopSongs, cache_key},
    artwork::{ArtworkQueue, Priority},
    backdrop::{self, Backdrop},
    catalog::{Catalog, LibraryView},
    discography::{self, Discography, DiscographyView, ReleaseDetails},
    listening::ListenReport,
    lyrics::Lyrics,
    model::*,
    musicbrainz::MusicBrainz,
    platform::{Account, Paths},
    playback::{Placement, PlayerCommand, PlayerEvent, PlayerHandle},
    server::Server,
    slskd::{
        Candidate, ConnectionStatus as SlskdConnectionStatus, DownloadJob, JobState, Slskd,
        SlskdAuth,
    },
    sorting::{Field as SortField, Scope as SortScope},
    thumbnail,
};
use anyhow::Result;
use flume::{Receiver, Sender};
use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const SIGN_IN_NOTICE: &str =
    "Sign in once to save your login locally. Sonora no longer uses Keychain.";

mod device_sync;
pub mod native;
mod play_queue;
mod updates;

#[derive(Clone)]
pub enum SettingsCredentials {
    Unchanged,
    Slskd(String, String, String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Mutation {
    Favorite(String, bool),
    Rating(String, u8),
    AlbumFavorite(String, bool),
    AlbumRating(String, u8),
    CreatePlaylist(String, Vec<String>),
    ReorderPlaylist {
        id: String,
        original: Vec<String>,
        reordered: Vec<String>,
    },
    RenamePlaylist(String, String),
    DeletePlaylist(String),
    /// Playlist ID and the songs appended to it.
    AddToPlaylist(String, Vec<String>),
    RemoveFromPlaylist {
        id: String,
        index: usize,
        song: String,
        occurrence: usize,
    },
}
pub(crate) const EMPTY_ALBUM_PLAYLIST_ERROR: &str =
    "This album has no songs in the library yet. Refresh and try again.";

/// Where an album's songs go: a new playlist by name, or an existing one by ID.
#[derive(Clone, Debug, PartialEq)]
pub enum PlaylistTarget {
    New(String),
    Existing(String),
}
impl Mutation {
    pub fn album_feedback_id(&self) -> Option<&str> {
        match self {
            Self::AlbumFavorite(id, _) | Self::AlbumRating(id, _) => Some(id),
            _ => None,
        }
    }
}
#[derive(Clone)]
pub enum Command {
    RetryKaraoke,
    CancelSmartPlaylist,
    LoadSmartRules(String),
    SaveSmartPlaylist {
        id: Option<String>,
        name: String,
        rules: crate::smart_rules::SmartRules,
    },
    NativeSignIn(String),
    NativeSessionReady(u64),
    NativeRenewed(
        u64,
        crate::platform::NativeToken,
        Result<crate::platform::NativeToken, crate::server::NativeError>,
    ),
    NativeCompleted(u64, Result<native::Reply, crate::server::NativeError>),
    NativeSignedIn(u64, Result<(), String>),
    NativeRefreshed(u64, Result<(Vec<Playlist>, Playlist), String>),
    Connect(Account, String),
    Refresh,
    Initialize,
    Query(u64, LibraryQuery),
    Page(u64, u64, LibraryQuery, usize),
    Album(String),
    AlbumDetails(String),
    Artist(u64, String, String),
    ArtistProfile(String, String, bool),
    ArtistProfileLoaded(String, String, bool, Result<ArtistProfile, String>),
    TopSongs(String, String),
    TopSongsLoaded(String, String, Result<TopSongs, String>),
    /// Artist name and ID: list the releases the library lacks.
    Discography(String, String),
    /// Look up other spellings of the library's Japanese and Chinese artist
    /// names that are due a lookup.
    LookUpNames,
    /// Names, and the spellings found for each; empty when none were.
    NamesFound(Vec<(String, Vec<String>)>),
    /// A name lookup ended, finished or not.
    NamesLookedUp,
    DiscographyLoaded(String, String, String, String, Result<Discography, String>),
    /// Release group: its track list and listening links.
    ReleaseDetails(String),
    ReleaseDetailsLoaded(String, Result<ReleaseDetails, String>),
    /// Artist name, artist ID, release group: stop offering this release.
    HideRelease(String, String, String),
    SlskdTest(u64),
    /// Release group and search text.
    SoulseekSearch(String, String),
    Download(Box<DownloadRequest>),
    DownloadUpdate(String, DownloadJob),
    DownloadRejected(String, String, String),
    DismissDownload(String),
    ResumeDownloads,
    ScrobbleFinished(String, u64, Result<Option<Arc<Track>>, String>),
    GroupTracks(u64, LibraryQuery, String),
    PlayTrack(String),
    Playlist(String),
    /// Finds a cover in the disk cache; with a priority, downloads it when missing.
    Artwork(String, Option<Priority>),
    ArtworkFinished(String, String, Result<PathBuf, String>),
    ArtworkPrepared(String, String, PathBuf, bool),
    #[cfg(feature = "test-support")]
    ArtworkTime(Duration, Sender<Option<Duration>>),
    Backdrop(String),
    BackdropFinished(String, String, Result<Backdrop, String>),
    Lyrics(Arc<Track>),
    LyricsLoaded(String, String, Result<Lyrics, String>),
    PlayIds(Vec<String>, usize),
    /// Song ID: play it, then songs the server finds similar.
    InstantMix(String),
    /// Artist name and ID: play songs similar to the artist's.
    ArtistRadio(String, String),
    /// Artist name and ID: play the artist's library songs in random order.
    ShuffleArtist(String, String),
    /// A requested mix's songs arrived, for an account epoch and request;
    /// only the latest request for the current account plays.
    MixLoaded(
        u64,
        u64,
        crate::mix::MixKind,
        Result<Vec<Arc<Track>>, String>,
    ),
    /// The last queued song started playing.
    QueueEnding(crate::mix::Ending),
    /// Songs to add after an ending queue, for the account epoch that asked.
    ContinuationLoaded(u64, crate::mix::Ending, Result<Vec<Arc<Track>>, String>),
    PlayAlbum(String),
    /// Plays the album's songs that match the query, as its expanded card lists them.
    PlayAlbumMatching(LibraryQuery, String),
    Enqueue(Vec<String>, Placement),
    EnqueueAlbum(String, Placement),
    /// Loads a playlist by ID and queues its entries in playlist order.
    EnqueuePlaylist(String, Placement),
    /// Album ID: save its songs, in disc/track order, to a playlist.
    AlbumToPlaylist(String, PlaylistTarget),
    Mutate(Mutation),
    /// Writes the edit into the files under the mapped music folder.
    WriteTags(Vec<crate::tags::TagEdit>),
    DeleteAlbum(String),
    AlbumDeletionLoaded(u64, String, String, Result<Vec<Track>, String>),
    AlbumDeletionRescanned(u64),
    /// Puts back the tags the last edit changed.
    UndoTags,
    /// A tag job's thread finished with this report.
    TagJobDone(crate::tags::TagReport),
    /// Searches MusicBrainz for editions of an album.
    FindReleases(crate::autotag::ReleaseQuery),
    /// Release ID: fetches its tracks for matching.
    LoadRelease(String),
    /// Fingerprints the song's file and asks AcoustID which recording it is.
    IdentifyBySound(Box<Track>),
    CheckMusicFolder(PathBuf, Sender<crate::tags::MusicFolderCheck>),
    Preferences(Preferences),
    SaveSettings(Preferences, SettingsCredentials, Sender<bool>),
    Player(PlayerCommand),
    RemotePlayback(sonora_sync_protocol::PlaybackCommand),
    TransferTo(String, bool),
    /// Show and control another device's playback, or `None` for this device's.
    ControlDevice(Option<String>),
    /// Look for a newer release now instead of waiting for the next check.
    CheckForUpdates,
    /// Start the installed update once this process exits; the UI then quits.
    RestartToUpdate,
    TransferPrepared(u64, String, bool),
    TransferExpired(u64, String),
    DeviceSync(u64, crate::sync::RelayEvent),
    LanRevoke(String),
    Persist(String, SavedQueue),
    Scrobble(ListenReport),
    Connected {
        server: Server,
        label: String,
        session: Option<flume::Receiver<()>>,
        reconnect_id: Option<u64>,
    },
    Tracks(i64, Vec<Track>),
    Albums(i64, Vec<Album>),
    Synced(i64, Vec<Playlist>, bool),
    Updated(String, Mutation),
    MutationFailed(String, Mutation, String),
    PlaylistLoaded(String, Playlist),
    PlaylistForQueue(u64, Placement, Option<Playlist>),
    PlaylistsLoaded(String, Vec<Playlist>),
    Error(String),
    SyncFailed(i64, String),
    /// Pings the server when a check is due; `true` checks right away.
    CheckConnection(bool),
    TestSavedConnection(u64),
    SaveWindow(crate::platform::WindowFrame),
    ConnectionChecked(u64, Result<(), String>),
    Shutdown(Sender<()>),
}

/// Whether the saved Navidrome server is reachable, shown in the status bar.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Connection {
    /// No server account is saved or signed in.
    #[default]
    None,
    Connecting,
    Online,
    /// The server did not answer; the reason is for the tooltip.
    Offline(String),
}
impl Connection {
    /// How long to wait between automatic checks in this state.
    fn check_interval(&self) -> Duration {
        match self {
            Self::Online => Duration::from_secs(30),
            _ => Duration::from_secs(10),
        }
    }
}
const CONNECTION_TICK: Duration = Duration::from_secs(5);
/// Library pages requested at once while syncing.
const SYNC_REQUESTS_AHEAD: usize = 4;
#[derive(Clone)]
pub struct DownloadRequest {
    pub artist: String,
    pub artist_id: String,
    pub release: String,
    pub title: String,
    pub expected: Option<u32>,
    pub candidate: Candidate,
}
#[derive(Clone, Debug)]
pub enum SearchUpdate {
    /// Responses received so far.
    Searching(u64),
    /// Folders on offer, best first, and the release's usual track count.
    Results(Arc<Vec<Candidate>>, Option<u32>),
    Failed(String),
}
#[derive(Clone, Debug)]
pub enum Event {
    NativeAvailable(bool),
    SmartRules(String, Option<crate::smart_rules::SmartRules>),
    SmartPlaylistSaved(String),
    NativePasswordRequired,
    Ready(Option<Account>, Preferences),
    SignInRequired(String),
    SignInFailed(String),
    Connected(Account, String, bool),
    View(u64, LibraryView),
    Page(u64, u64, usize, Vec<Arc<Track>>),
    Album(String, Vec<Arc<Track>>),
    AlbumDetails(Arc<Album>),
    Artist(u64, ArtistPageData),
    ArtistProfile(String, Arc<ArtistProfile>),
    TopSongs(String, Arc<TopSongs>),
    Discography(String, Arc<DiscographyView>),
    SoulseekSearch(String, SearchUpdate),
    ReleaseDetails(String, Result<Arc<ReleaseDetails>, String>),
    Downloads(Arc<Vec<DownloadJob>>),
    /// Release ID and why slskd did not accept the download, shown beside the search results.
    DownloadNotStarted(String, String),
    SlskdTested(u64, SlskdConnectionStatus),
    GroupTracks(u64, String, Vec<Arc<Track>>),
    Playlists(Vec<Playlist>),
    Playlist(Playlist),
    /// A cover on disk, and whether its small copies exist beside it.
    Artwork(String, PathBuf, bool),
    ArtworkFailed(String),
    ArtworkRetrying,
    Backdrop(String, Arc<Backdrop>),
    Lyrics(String, Result<Arc<Lyrics>, String>),
    Playback(PlaybackSnapshot),
    DeviceSync(crate::sync::DeviceStatus),
    LocalVolume(f32),
    Update(crate::update::UpdateStatus),
    /// The installed update will start when Sonora quits, which it should do now.
    Relaunching,
    SharedPreferences(crate::sync::SharedPreferences),
    LanStatus(crate::sync::lan::LanStatus),
    Status(String),
    Connection(Connection),
    LibrarySyncing(bool),
    SavedConnectionTested(u64, Result<(), String>),
    Error(String),
    MutationDone(Mutation),
    MutationFailed(Mutation, String),
    AlbumUpdated(Arc<Album>),
    TrackUpdated(Arc<Track>),
    TagsWritten(crate::tags::TagReport),
    /// Sent before each file of a tag job is written.
    TagProgress(crate::tags::TagProgress),
    ReleaseCandidates(
        crate::autotag::ReleaseQuery,
        Result<Vec<crate::autotag::ReleaseCandidate>, String>,
    ),
    ReleaseLoaded(String, Result<Arc<crate::autotag::Release>, String>),
    /// The MusicBrainz recording AcoustID found for a song.
    SoundIdentified(TrackId, Result<String, String>),
    /// Live status of real-time karaoke model download or vocal separation.
    KaraokeStatus(crate::karaoke::KaraokeStatus),
}
#[derive(Clone)]
pub struct Service {
    pub tx: Sender<Command>,
    pub player: PlayerHandle,
    query_epoch: Arc<AtomicU64>,
    playback_sample: tokio::sync::watch::Sender<PlaybackSnapshot>,
}

#[cfg(feature = "test-support")]
pub mod test_support;

/// The outside services the catalog actor calls, and its test hooks.
pub(crate) struct Clients {
    pub musicbrainz: MusicBrainz,
    pub hooks: Hooks,
    /// Replaces this build with newer releases, or why it can't.
    pub updater: Result<crate::update::Updater, Option<String>>,
}

/// Points where tests can hold the worker. Production passes the default.
#[derive(Clone, Default)]
pub(crate) struct Hooks {
    /// Each file of a tag job waits for a message here before it is written.
    #[cfg(feature = "test-support")]
    pub tag_gate: Option<Receiver<()>>,
}

/// Writes an edit into every selected file it can find, journaling each
/// file before it is touched.
fn write_tags(
    catalog: &Catalog,
    edits: &[crate::tags::TagEdit],
    progress: &mut dyn FnMut(crate::tags::TagProgress),
) -> Result<crate::tags::TagReport> {
    use crate::tags::{self, EditState};
    let prefs: Preferences = catalog.state("preferences")?;
    let mut report = tags::TagReport {
        job: chrono::Utc::now().timestamp_micros(),
        ..Default::default()
    };
    let mut tracks = vec![];
    for edit in edits {
        for track in catalog.by_ids(&edit.tracks)? {
            tracks.push((track, &edit.fields));
        }
    }
    if !prefs.metadata.tag_writes_enabled() {
        report.failures = tracks
            .iter()
            .map(|(track, _)| {
                (
                    track.title.clone(),
                    "Turn on Write tags to files in Settings → Metadata first.".into(),
                )
            })
            .collect();
        return Ok(report);
    }
    let root = std::path::PathBuf::from(&prefs.metadata.library_folder);
    // A file written since the last rescan no longer matches the size Navidrome has.
    let unconfirmed = catalog.unconfirmed_tag_edits()?;
    let total = tracks.len();
    for (done, (track, fields)) in tracks.into_iter().enumerate() {
        progress(tags::TagProgress {
            done,
            total,
            current: track.title.clone(),
            undo: false,
        });
        let file = match unconfirmed
            .iter()
            .rev()
            .find(|entry| entry.track_id == track.id)
        {
            Some(entry) => Ok(std::path::PathBuf::from(&entry.file)),
            None => tags::resolve(&root, &track),
        };
        let file = match file {
            Ok(file) => file,
            Err(reason) => {
                report.failures.push((track.title.clone(), reason));
                continue;
            }
        };
        let before = match tags::read(&file) {
            Ok(before) => before,
            Err(error) => {
                report
                    .failures
                    .push((track.title.clone(), format!("{error:#}")));
                continue;
            }
        };
        let id = catalog.journal_tag_edit(report.job, &track, &file, &before)?;
        let mut keep = |backup: &tags::HeadBackup| catalog.keep_tag_head(id, backup);
        match tags::write_keeping(&file, fields, &mut keep) {
            Ok((_, after)) => {
                catalog.finish_tag_edit(id, Some(&after), EditState::Written)?;
                report.written += 1;
            }
            Err(error) => {
                catalog.finish_tag_edit(id, None, EditState::Failed)?;
                report
                    .failures
                    .push((track.title.clone(), format!("{error:#}")));
            }
        }
    }
    Ok(report)
}

/// Puts back what the newest job changed, as a new job so it can be undone too.
fn undo_tags(
    catalog: &Catalog,
    progress: &mut dyn FnMut(crate::tags::TagProgress),
) -> Result<crate::tags::TagReport> {
    use crate::tags::{self, EditState};
    let mut report = tags::TagReport {
        job: chrono::Utc::now().timestamp_micros(),
        undo: true,
        ..Default::default()
    };
    let Some(job) = catalog.last_tag_job()? else {
        report
            .failures
            .push((String::new(), "There is no tag edit to undo.".into()));
        return Ok(report);
    };
    let entries: Vec<_> = catalog
        .tag_job(job)?
        .into_iter()
        .filter(|entry| matches!(entry.state, EditState::Written | EditState::Confirmed))
        .collect();
    let total = entries.len();
    for (done, entry) in entries.into_iter().enumerate() {
        progress(tags::TagProgress {
            done,
            total,
            current: entry.title.clone(),
            undo: true,
        });
        let changed: tags::TagValues = entry
            .after
            .iter()
            .filter(|(field, values)| entry.before.get(field) != Some(values))
            .map(|(field, values)| (*field, values.clone()))
            .collect();
        let track = catalog
            .track_by_path(&entry.path)?
            .map(|track| (*track).clone())
            .unwrap_or_else(|| Track {
                id: entry.track_id.clone(),
                path: entry.path.clone(),
                title: entry.title.clone(),
                starred: entry.starred.then(String::new),
                user_rating: entry.rating,
                ..Default::default()
            });
        let file = std::path::PathBuf::from(&entry.file);
        let current = match tags::read(&file) {
            Ok(current) => current,
            Err(error) => {
                report
                    .failures
                    .push((entry.title.clone(), format!("{error:#}")));
                continue;
            }
        };
        let id = catalog.journal_tag_edit(report.job, &track, &file, &current)?;
        let mut keep = |backup: &tags::HeadBackup| catalog.keep_tag_head(id, backup);
        match tags::write_keeping(&file, &tags::restore(&entry.before, &changed), &mut keep) {
            Ok((_, after)) => {
                catalog.finish_tag_edit(id, Some(&after), EditState::Written)?;
                catalog.finish_tag_edit(entry.id, None, EditState::Undone)?;
                report.written += 1;
            }
            Err(error) => {
                catalog.finish_tag_edit(id, None, EditState::Failed)?;
                report
                    .failures
                    .push((entry.title.clone(), format!("{error:#}")));
            }
        }
    }
    Ok(report)
}

/// What a tag job thread does.
enum TagJob {
    Write(Vec<crate::tags::TagEdit>),
    Undo,
}

/// Writes or undoes tags on a thread of its own with its own catalog
/// connection: each file crosses the network twice on a share, and browsing
/// must not wait for that. The report comes back as `Command::TagJobDone`.
fn start_tag_job(
    job: TagJob,
    catalog: PathBuf,
    hooks: &Hooks,
    tx: &Sender<Command>,
    events: &Sender<Event>,
) -> Result<()> {
    let undo = matches!(job, TagJob::Undo);
    let (tx, events, _hooks) = (tx.clone(), events.clone(), hooks.clone());
    std::thread::Builder::new()
        .name("sonora-tags".into())
        .spawn(move || {
            let mut progress = |progress: crate::tags::TagProgress| {
                let _ = events.send(Event::TagProgress(progress));
                #[cfg(feature = "test-support")]
                if let Some(gate) = &_hooks.tag_gate {
                    let _ = gate.recv();
                }
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let catalog = Catalog::open(&catalog)?;
                match &job {
                    TagJob::Write(edits) => write_tags(&catalog, edits, &mut progress),
                    TagJob::Undo => undo_tags(&catalog, &mut progress),
                }
            }));
            let report = match result {
                Ok(Ok(report)) => report,
                Ok(Err(error)) => failed_tag_job(undo, format!("{error:#}")),
                Err(_) => failed_tag_job(undo, "Writing tags stopped unexpectedly.".into()),
            };
            let _ = tx.send(Command::TagJobDone(report));
        })?;
    Ok(())
}

fn failed_tag_job(undo: bool, reason: String) -> crate::tags::TagReport {
    crate::tags::TagReport {
        job: chrono::Utc::now().timestamp_micros(),
        undo,
        failures: vec![(String::new(), reason)],
        ..Default::default()
    }
}

fn album_files(root: &std::path::Path, tracks: &[Track]) -> Result<Vec<PathBuf>> {
    let mut files = HashSet::new();
    for track in tracks {
        if track.size.is_none() {
            anyhow::bail!("Navidrome didn't report a file size for {}.", track.title);
        }
        let path = crate::tags::resolve(root, track).map_err(anyhow::Error::msg)?;
        if path.canonicalize()? != path {
            anyhow::bail!("Cannot delete {} through a symbolic link.", track.title);
        }
        if !files.insert(path) {
            anyhow::bail!("Multiple songs resolve to the same file. No files were deleted.");
        }
    }
    let mut files = files.into_iter().collect::<Vec<_>>();
    files.sort_unstable();
    Ok(files)
}

fn delete_album_files(root: &std::path::Path, files: &[PathBuf]) -> (usize, Vec<String>) {
    let mut removed = 0;
    let mut errors = Vec::new();
    let mut parents = HashSet::new();
    for file in files {
        match std::fs::remove_file(file) {
            Ok(()) => {
                removed += 1;
                if let Some(parent) = file.parent().filter(|parent| *parent != root) {
                    parents.insert(parent);
                }
            }
            Err(error) => errors.push(format!("Couldn't delete {}: {error}", file.display())),
        }
    }
    let mut parents = parents.into_iter().collect::<Vec<_>>();
    parents.sort_unstable_by_key(|path| std::cmp::Reverse(path.components().count()));
    for parent in parents {
        let _ = std::fs::remove_dir(parent);
    }
    (removed, errors)
}

/// Reports a tag job and asks Navidrome to rescan. Only administrators can
/// start a scan; for others Navidrome's file watcher picks the change up.
fn finish_tag_job(
    report: &crate::tags::TagReport,
    server: Option<Server>,
    runtime: &tokio::runtime::Handle,
    tx: &Sender<Command>,
    events: &Sender<Event>,
) -> Result<()> {
    events.send(Event::TagsWritten(report.clone()))?;
    if report.written == 0 {
        return Ok(());
    }
    let Some(server) = server else {
        events.send(Event::Status(
            "Tags saved · connect to Navidrome to rescan".into(),
        ))?;
        return Ok(());
    };
    rescan_after_file_change(
        server,
        "Tags saved",
        "Navidrome shows them after its next scan",
        runtime,
        tx,
        events,
        Command::Refresh,
    );
    Ok(())
}

fn rescan_after_file_change(
    server: Server,
    status: &'static str,
    waiting: &'static str,
    runtime: &tokio::runtime::Handle,
    tx: &Sender<Command>,
    events: &Sender<Event>,
    refresh: Command,
) {
    let (tx, events) = (tx.clone(), events.clone());
    runtime.spawn(async move {
        if server.start_scan().await.is_err() {
            let _ = events.send(Event::Status(format!("{status} · {waiting}")));
            return;
        }
        let _ = events.send(Event::Status(format!("{status} · Navidrome is rescanning")));
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        for _ in 0..600 {
            if matches!(server.scan_status().await, Ok(false)) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        let _ = tx.send(refresh);
    });
}

/// After a complete sync, finds each written file by path and, when the
/// rescan gave it a new ID, carries its favorite and rating over.
/// Confirms written edits Navidrome has rescanned. Returns annotations to
/// carry over to new IDs, and each rescanned song with the ID it had before.
type Reconciled = (Vec<Mutation>, Vec<(String, Arc<Track>)>);

fn reconcile_tags(catalog: &Catalog) -> Result<Reconciled> {
    use crate::tags::EditState;
    let mut mutations = Vec::new();
    let mut rescanned_tracks = Vec::new();
    for entry in catalog.unconfirmed_tag_edits()? {
        let Some(track) = catalog.track_by_path(&entry.path)? else {
            continue;
        };
        let rescanned = entry
            .after
            .iter()
            .filter(|(field, values)| entry.before.get(field) != Some(values))
            .all(|(field, values)| field.shown(&track) == values.join("; "));
        if !rescanned {
            continue;
        }
        if track.id != entry.track_id {
            if entry.starred && track.starred.is_none() {
                mutations.push(Mutation::Favorite(track.id.clone(), true));
            }
            if let Some(rating) = entry.rating.filter(|rating| *rating > 0)
                && track.user_rating != Some(rating)
            {
                mutations.push(Mutation::Rating(track.id.clone(), rating));
            }
        }
        catalog.finish_tag_edit(entry.id, None, EditState::Confirmed)?;
        rescanned_tracks.push((entry.track_id, track));
    }
    Ok((mutations, rescanned_tracks))
}

fn persist_preferences(catalog: &Catalog, player: &PlayerHandle, prefs: Preferences) -> Result<()> {
    catalog.set_state("preferences", &prefs)?;
    player.send(PlayerCommand::Preferences(Box::new(prefs)));
    Ok(())
}

struct KaraokeDownloader {
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    in_flight: Arc<std::sync::atomic::AtomicBool>,
    model_loaded: Arc<std::sync::atomic::AtomicBool>,
}

impl Default for KaraokeDownloader {
    fn default() -> Self {
        Self {
            cancel: None,
            in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            model_loaded: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

impl KaraokeDownloader {
    fn retry(
        &mut self,
        paths: &Paths,
        runtime: &tokio::runtime::Handle,
        player: &PlayerHandle,
        events: &Sender<Event>,
    ) {
        use std::sync::atomic::Ordering;
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.in_flight.store(false, Ordering::Release);
        self.model_loaded.store(false, Ordering::Release);
        self.sync(true, paths, runtime, player, events);
    }

    fn sync(
        &mut self,
        enabled: bool,
        paths: &Paths,
        runtime: &tokio::runtime::Handle,
        player: &PlayerHandle,
        events: &Sender<Event>,
    ) {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        if !enabled {
            if let Some(cancel) = self.cancel.take() {
                cancel.store(true, Ordering::Release);
            }
            self.in_flight.store(false, Ordering::Release);
            let _ = events.send(Event::KaraokeStatus(crate::karaoke::KaraokeStatus::Off));
            return;
        }
        if self.model_loaded.load(Ordering::Acquire) || self.in_flight.load(Ordering::Acquire) {
            return;
        }
        let models_dir = paths.cache.join("models");
        let spec = crate::karaoke::pinned_model();
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        self.in_flight.store(true, Ordering::Release);
        let initial = if crate::karaoke::model_cache_path(&models_dir, &spec).is_file() {
            crate::karaoke::KaraokeStatus::Preparing
        } else {
            crate::karaoke::KaraokeStatus::Downloading {
                downloaded: 0,
                total: spec.size_bytes,
            }
        };
        let _ = events.send(Event::KaraokeStatus(initial.clone()));
        player.send(PlayerCommand::KaraokeStatus(initial));

        let player = player.clone();
        let events = events.clone();
        let in_flight = self.in_flight.clone();
        let model_loaded = self.model_loaded.clone();
        runtime.spawn(async move {
            let client = reqwest::Client::new();
            let last_reported = Arc::new(AtomicU64::new(0));
            let ev_progress = events.clone();
            let pl_progress = player.clone();
            // Always go through ensure_model so cached files are SHA-256 verified and
            // truncated/corrupt files are deleted and re-downloaded automatically.
            let res = crate::karaoke::ensure_model(
                &client,
                &models_dir,
                &spec,
                cancel.clone(),
                move |downloaded, total| {
                    let prev = last_reported.load(Ordering::Relaxed);
                    if prev == 0
                        || downloaded.saturating_sub(prev) >= 256 * 1024
                        || total.is_some_and(|t| downloaded >= t)
                    {
                        last_reported.store(downloaded, Ordering::Relaxed);
                        let st = crate::karaoke::KaraokeStatus::Downloading { downloaded, total };
                        let _ = ev_progress.send(Event::KaraokeStatus(st.clone()));
                        pl_progress.send(PlayerCommand::KaraokeStatus(st));
                    }
                },
            )
            .await;
            in_flight.store(false, Ordering::Release);
            match res {
                Ok(path) => {
                    model_loaded.store(true, Ordering::Release);
                    player.send(PlayerCommand::KaraokeModel(Some(path)));
                }
                Err(err) => {
                    if !cancel.load(Ordering::Acquire) {
                        let st = crate::karaoke::KaraokeStatus::Unavailable(format!(
                            "Could not download karaoke model: {err:#}"
                        ));
                        let _ = events.send(Event::KaraokeStatus(st.clone()));
                        player.send(PlayerCommand::KaraokeStatus(st));
                    }
                }
            }
        });
    }
}
impl Service {
    pub fn start(paths: Paths, runtime: tokio::runtime::Handle) -> (Self, Receiver<Event>) {
        let (tx, rx) = flume::unbounded();
        let (events, event_rx) = flume::unbounded();
        let (player, player_events) = PlayerHandle::start(runtime.clone());
        let query_epoch = Arc::new(AtomicU64::new(0));
        let service = Self {
            tx: tx.clone(),
            player,
            query_epoch,
            playback_sample: tokio::sync::watch::Sender::new(PlaybackSnapshot::default()),
        };
        let event_tx = events.clone();
        let playback_sample = service.playback_sample.clone();
        std::thread::Builder::new()
            .name("sonora-player-events".into())
            .spawn(move || forward_player_events(player_events, tx, event_tx, playback_sample))
            .expect("Could not start playback bridge");
        let worker = service.clone();
        std::thread::Builder::new()
            .name("sonora-catalog".into())
            .spawn(move || {
                let result = MusicBrainz::new().and_then(|metadata| {
                    let clients = Clients {
                        musicbrainz: metadata,
                        hooks: Hooks::default(),
                        updater: crate::update::Updater::github(),
                    };
                    run(paths, runtime, worker, rx, events.clone(), clients)
                });
                if let Err(error) = result {
                    let _ = events.send(Event::Error(format!("{error:#}")));
                }
            })
            .expect("Could not start catalog thread");
        (service, event_rx)
    }
    pub fn send(&self, command: Command) {
        let _ = self.tx.send(command);
    }

    pub fn save_settings(
        &self,
        prefs: Preferences,
        credentials: SettingsCredentials,
    ) -> Receiver<bool> {
        let (reply, result) = flume::bounded(1);
        self.send(Command::SaveSettings(prefs, credentials, reply));
        result
    }
    pub fn query(&self, query: LibraryQuery) -> u64 {
        let epoch = self.query_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.send(Command::Query(epoch, query));
        epoch
    }
}
fn forward_player_events(
    player_events: Receiver<PlayerEvent>,
    command_tx: Sender<Command>,
    event_tx: Sender<Event>,
    playback_sample: tokio::sync::watch::Sender<PlaybackSnapshot>,
) {
    let mut playback_failed = false;
    let mut queue_end = crate::mix::QueueEnd::default();
    while let Ok(event) = player_events.recv() {
        match event {
            PlayerEvent::Snapshot(snapshot) => {
                if let Some(ending) = queue_end.observe(&snapshot) {
                    let _ = command_tx.send(Command::QueueEnding(ending));
                }
                // A new playback error is often the first sign the server went away.
                let failed = snapshot.error.is_some();
                if failed && !playback_failed {
                    let _ = command_tx.send(Command::CheckConnection(true));
                }
                playback_failed = failed;
                playback_sample.send_replace(snapshot.clone());
                let _ = event_tx.send(Event::Playback(snapshot));
            }
            PlayerEvent::Persist(namespace, queue) => {
                let _ = command_tx.send(Command::Persist(namespace, queue));
            }
            PlayerEvent::Scrobble(report) => {
                let _ = command_tx.send(Command::Scrobble(report));
            }
            PlayerEvent::KaraokeStatus(status) => {
                let _ = event_tx.send(Event::KaraokeStatus(status));
            }
            PlayerEvent::Error(error) => {
                let _ = event_tx.send(Event::Error(error));
            }
        }
    }
}

/// Ask the server for a mix's songs; the reply comes back as `MixLoaded`.
fn request_mix(
    runtime: &tokio::runtime::Handle,
    tx: &Sender<Command>,
    events: &Sender<Event>,
    server: Option<Server>,
    (epoch, request): (u64, u64),
    kind: crate::mix::MixKind,
    id: String,
) -> Result<()> {
    let Some(server) = server else {
        events.send(Event::Error(format!(
            "Sign in to a server to use {}.",
            kind.label()
        )))?;
        return Ok(());
    };
    let tx = tx.clone();
    runtime.spawn(async move {
        let size = crate::mix::MIX_SIZE;
        let result = match kind {
            crate::mix::MixKind::Instant(_) => server.similar_songs(&id, size).await,
            crate::mix::MixKind::Radio => server.artist_radio(&id, size).await,
        }
        .map_err(|error| format!("{error:#}"));
        let _ = tx.send(Command::MixLoaded(epoch, request, kind, result));
    });
    Ok(())
}

fn enqueue_playlist(
    playlist: Option<Playlist>,
    placement: Placement,
    devices: &device_sync::DeviceSync,
    player: &PlayerHandle,
    events: &Sender<Event>,
) -> Result<()> {
    match playlist {
        Some(playlist) if !playlist.entry.is_empty() => {
            devices.playback_intent(
                player,
                PlayerCommand::Insert(playlist.entry.as_ref().clone(), placement),
            );
        }
        Some(_) => events.send(Event::Status("This playlist is empty.".into()))?,
        None => events.send(Event::Error(
            "Could not load playlist tracks to queue.".into(),
        ))?,
    }
    Ok(())
}

/// Resolve saved occurrences individually so missing predecessors do not move
/// the current entry. A missing current entry starts its replacement at zero.
fn restore_queue(catalog: &Catalog, player: &PlayerHandle, namespace: String) -> Result<()> {
    let queue: SavedQueue = catalog.state("queue")?;
    let mut shuffle_positions = queue
        .shuffle_positions
        .filter(|positions| positions.len() == queue.ids.len());
    let current = queue.index.unwrap_or(0);
    let mut tracks = Vec::new();
    let mut index = None;
    let mut same = false;
    for (at, id) in queue.ids.iter().enumerate() {
        if let Some(track) = catalog.by_ids(std::slice::from_ref(id))?.pop() {
            if at == current {
                same = true;
            }
            if at >= current && index.is_none() {
                index = Some(tracks.len());
            }
            if let Some(positions) = &mut shuffle_positions {
                positions[tracks.len()] = positions[at];
            }
            tracks.push(track);
        }
    }
    if let Some(positions) = &mut shuffle_positions {
        positions.truncate(tracks.len());
    }
    let index = index.unwrap_or(tracks.len().saturating_sub(1));
    player.send(PlayerCommand::RestoreAccount {
        namespace,
        tracks,
        index,
        position: if same { queue.position } else { 0. },
        listen: if same { queue.listen } else { None },
        shuffle_positions,
    });
    Ok(())
}

fn catalog_path(paths: &Paths, account: Option<&Account>) -> PathBuf {
    paths.data.join(format!(
        "{}.sqlite",
        account.map_or("unconnected".into(), Account::namespace)
    ))
}
const DOWNLOADS: &str = "downloads:v1";

fn discography_view(
    catalog: &Catalog,
    name: &str,
    id: &str,
    loading: bool,
) -> Result<DiscographyView> {
    let key = cache_key(name, id);
    let cached: Option<Discography> = catalog.state(&format!("discography:v1:{key}"))?;
    let Some(cached) = cached else {
        return Ok(DiscographyView {
            loading,
            missing: Vec::new(),
            error: None,
        });
    };
    let albums = catalog.artist_releases(name, id)?;
    let hidden: Vec<String> = catalog.state(&format!("discography-hidden:{key}"))?;
    let library = discography::Library {
        albums: &albums,
        release_ids: catalog.release_ids()?,
        track_titles: catalog
            .artist_tracks(name, id)?
            .iter()
            .map(|track| discography::fold(&track.title))
            .collect(),
        hidden: hidden.into_iter().collect(),
        downloading: catalog
            .state::<Vec<DownloadJob>>(DOWNLOADS)?
            .into_iter()
            // Only a running download keeps its release listed; a failed one that the
            // library holds anyway (e.g. most files arrived) counts as owned.
            .filter(|job| job.artist == key && job.state == JobState::Active)
            .map(|job| job.release)
            .collect(),
    };
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    Ok(DiscographyView {
        loading: false,
        missing: discography::missing(&cached, &library, &today),
        error: None,
    })
}

/// Shows the artist's missing releases and forgets finished or failed downloads
/// the library now holds.
fn publish_discography(
    catalog: &Catalog,
    events: &Sender<Event>,
    name: &str,
    id: &str,
    loading: bool,
) -> Result<()> {
    let view = discography_view(catalog, name, id, loading)?;
    publish_discography_view(catalog, events, cache_key(name, id), view)
}

fn publish_discography_view(
    catalog: &Catalog,
    events: &Sender<Event>,
    key: String,
    view: DiscographyView,
) -> Result<()> {
    let mut jobs: Vec<DownloadJob> = catalog.state(DOWNLOADS)?;
    let before = jobs.len();
    // A failed lookup says nothing about what the library holds.
    jobs.retain(|job| {
        job.artist != key
            || job.state == JobState::Active
            || view.loading
            || view.error.is_some()
            || view.missing.iter().any(|release| release.id == job.release)
    });
    if jobs.len() != before {
        catalog.set_state(DOWNLOADS, &jobs)?;
        events.send(Event::Downloads(Arc::new(jobs)))?;
    }
    events.send(Event::Discography(key, Arc::new(view)))?;
    Ok(())
}

fn slskd_client(
    cache: &mut Option<(String, Slskd)>,
    catalog: &Catalog,
    paths: &Paths,
) -> Result<Slskd> {
    let downloads = catalog.state::<Preferences>("preferences")?.downloads;
    anyhow::ensure!(
        downloads.enabled && !downloads.url.trim().is_empty(),
        "Link slskd in Settings → Downloads first"
    );
    saved_slskd_client(cache, &downloads.url, paths)
}

fn saved_slskd_client(
    cache: &mut Option<(String, Slskd)>,
    address: &str,
    paths: &Paths,
) -> Result<Slskd> {
    if let Some((url, client)) = cache
        && url == address
    {
        return Ok(client.clone());
    }
    let client = Slskd::new(address, paths.slskd_auth()?)?;
    *cache = Some((address.into(), client.clone()));
    Ok(client)
}

/// Follows one queued folder until every file has finished or failed.
fn watch_download(
    runtime: &tokio::runtime::Handle,
    client: Slskd,
    tx: Sender<Command>,
    namespace: String,
    mut job: DownloadJob,
) {
    runtime.spawn(async move {
        // A request the peer dropped is asked for again after this long without change.
        const STALLED: std::time::Duration = std::time::Duration::from_secs(15 * 60);
        const MAX_REQUEUES: u32 = 3;
        let mut unreachable = 0;
        let mut changed = std::time::Instant::now();
        // Peers can keep a folder queued for a long time; give up after a day of polling.
        for _ in 0..17_280 {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let Ok(downloads) = client.downloads(&job.username).await else {
                unreachable += 1;
                if unreachable > 60 {
                    break;
                }
                continue;
            };
            unreachable = 0;
            let progress = crate::slskd::progress(&downloads, &job.files);
            let finished = progress.finished();
            if finished {
                job.state = if progress.succeeded() {
                    JobState::Downloaded
                } else {
                    JobState::Failed
                };
            }
            if progress != job.progress {
                changed = std::time::Instant::now();
            } else if !finished
                && progress.active == 0
                && changed.elapsed() >= STALLED
                && job.requeued < MAX_REQUEUES
            {
                changed = std::time::Instant::now();
                let lost = crate::slskd::waiting(&downloads, &job.files);
                if !lost.is_empty()
                    && matches!(client.peer_idle(&job.username).await, Ok(true))
                    && client.requeue(&job.username, &lost).await.is_ok()
                {
                    job.requeued += 1;
                    if tx
                        .send(Command::DownloadUpdate(namespace.clone(), job.clone()))
                        .is_err()
                    {
                        return;
                    }
                }
            }
            if finished || progress != job.progress {
                job.progress = progress;
                if tx
                    .send(Command::DownloadUpdate(namespace.clone(), job.clone()))
                    .is_err()
                {
                    return;
                }
            }
            if finished {
                return;
            }
        }
        job.state = JobState::Failed;
        job.progress.failure = "slskd stopped reporting this download".into();
        let _ = tx.send(Command::DownloadUpdate(namespace, job));
    });
}

fn begin_sync(
    server: Server,
    tx: Sender<Command>,
    events: Sender<Event>,
    runtime: &tokio::runtime::Handle,
    generation: i64,
) {
    runtime.spawn(async move {
        let result:Result<(Vec<Playlist>,bool)>=async {
            let scanning_before=server.scan_status().await?;
            for kind in ["song","album"] {
                let mut offset=0;let mut seen=HashSet::new();
                // A few pages in flight at once: syncing is bound by round trips, not the server.
                server.each_page(kind,SYNC_REQUESTS_AHEAD,|page| {
                    let result=(|| {
                        for item in &page{
                            let id=item["id"].as_str().unwrap_or_default();
                            if id.is_empty()||!seen.insert(id.to_string()){anyhow::bail!("Library changed during sync. Refresh again after the server scan finishes.");}
                        }
                        offset+=page.len();
                        let page=serde_json::Value::Array(page);
                        Ok(if kind=="song"{Command::Tracks(generation,serde_json::from_value(page)?)}else{Command::Albums(generation,serde_json::from_value(page)?)})
                    })();
                    let (tx,events)=(tx.clone(),events.clone());
                    let status=format!("Syncing {} · {offset:} indexed",if kind=="song"{"tracks"}else{"albums"});
                    async move {
                        tx.send_async(result?).await?;
                        let _=events.send(Event::Status(status));
                        Ok(())
                    }
                }).await?;
            }
            let playlists=server.playlists().await?;
            let scanning_after=server.scan_status().await?;
            Ok((playlists,!scanning_before&&!scanning_after))
        }.await;
        match result{Ok((playlists,can_delete))=>{let _=tx.send_async(Command::Synced(generation,playlists,can_delete)).await;}
            Err(error)=>{let _=tx.send_async(Command::SyncFailed(generation,format!("Refresh incomplete: {error:#}. Cached music is still available."))).await;}}
    });
}
/// Sends a cover once its small copies exist, making them off this thread when missing.
fn publish_artwork(
    runtime: &tokio::runtime::Handle,
    tx: &Sender<Command>,
    events: &Sender<Event>,
    namespace: String,
    id: String,
    path: PathBuf,
) {
    if thumbnail::ready(&path) {
        let _ = events.send(Event::Artwork(id, path, true));
        return;
    }
    let tx = tx.clone();
    runtime.spawn_blocking(move || {
        let thumbs = thumbnail::ensure(&path).is_ok();
        let _ = tx.send(Command::ArtworkPrepared(namespace, id, path, thumbs));
    });
}

fn set_connection(current: &mut Connection, next: Connection, events: &Sender<Event>) {
    if *current != next {
        *current = next.clone();
        let _ = events.send(Event::Connection(next));
    }
}

fn set_syncing(current: &mut bool, next: bool, events: &Sender<Event>) {
    if *current != next {
        *current = next;
        let _ = events.send(Event::LibrarySyncing(next));
    }
}

/// Connects with the saved login. Returns false when there is no login to use.
fn reconnect(
    account: Account,
    id: u64,
    paths: &Paths,
    runtime: &tokio::runtime::Handle,
    tx: &Sender<Command>,
    events: &Sender<Event>,
) -> bool {
    let credentials = match paths.credentials(&account) {
        Ok(Some(credentials)) => credentials,
        result => {
            let message = match result {
                Err(error) => format!("{error:#}"),
                _ => SIGN_IN_NOTICE.into(),
            };
            let _ = events.send(Event::SignInRequired(message));
            return false;
        }
    };
    let tx = tx.clone();
    runtime.spawn(async move {
        let result = async {
            let mut server = Server::with_credentials(account, credentials)?;
            let label = server.connect().await?;
            Ok::<_, anyhow::Error>((server, label))
        }
        .await;
        let _ = tx.send(match result {
            Ok((server, label)) => Command::Connected {
                server,
                label,
                session: None,
                reconnect_id: Some(id),
            },
            Err(error) => Command::ConnectionChecked(id, Err(format!("{error:#}"))),
        });
    });
    true
}

#[derive(Default)]
struct ArtworkClock {
    offset: Duration,
}
impl ArtworkClock {
    fn now(&self) -> Instant {
        Instant::now() + self.offset
    }
}

fn run(
    paths: Paths,
    runtime: tokio::runtime::Handle,
    service: Service,
    rx: Receiver<Command>,
    events: Sender<Event>,
    clients: Clients,
) -> Result<()> {
    let Clients {
        musicbrainz,
        hooks,
        updater,
    } = clients;
    let Service {
        player,
        tx,
        query_epoch,
        playback_sample,
        ..
    } = service;
    let mut devices =
        device_sync::DeviceSync::new(runtime.clone(), tx.clone(), playback_sample.subscribe());
    let mut queue_sync = play_queue::QueueSync::new(&runtime);
    let mut karaoke_download = KaraokeDownloader::default();
    let mut account = paths.account()?;
    let playlist_track_edits = Arc::new(tokio::sync::Mutex::new(()));
    let mut catalog = Catalog::open(&catalog_path(&paths, account.as_ref()))?;
    let prefs: Preferences = catalog.state("preferences")?;
    player.send(PlayerCommand::Preferences(Box::new(prefs.clone())));
    restore_queue(
        &catalog,
        &player,
        account.as_ref().map(Account::namespace).unwrap_or_default(),
    )?;
    events.send(Event::Ready(account.clone(), prefs.clone()))?;
    if prefs.karaoke {
        karaoke_download.sync(true, &paths, &runtime, &player, &events);
    }
    let updates = updates::Updates::start(updater, &runtime, events.clone());
    devices.configure(&paths, account.as_ref(), &prefs, &events);
    events.send(Event::Playlists(catalog.playlist_summaries()?))?;
    let interrupted = catalog.interrupted_tag_edits()?;
    if !interrupted.is_empty() {
        for entry in &interrupted {
            let file = std::path::Path::new(&entry.file);
            // An in-place write puts back the tag area it kept; a replacing
            // write only ever renames a finished copy, so its leftover goes.
            if let Some(backup) = catalog.tag_head(entry.id)? {
                let _ = crate::tags::restore_head(file, &backup);
            }
            crate::tags::discard_staged(file);
            catalog.finish_tag_edit(entry.id, None, crate::tags::EditState::Failed)?;
        }
        events.send(Event::Error(format!(
            "Sonora stopped while writing tags to {} file(s), starting with {}. Their old tags were put back where Sonora could; check them before editing again.",
            interrupted.len(),
            interrupted[0].file
        )))?;
    }
    events.send(Event::Status(
        if account.is_some() {
            "Cached library · connecting…"
        } else {
            "Connect your Navidrome library in Settings"
        }
        .into(),
    ))?;
    let mut connection = Connection::None;
    let mut next_check_id = 1;
    let mut checking = None;
    let mut last_check = Instant::now();
    if let Some(account) = account.clone()
        && reconnect(account, next_check_id, &paths, &runtime, &tx, &events)
    {
        checking = Some(next_check_id);
        set_connection(&mut connection, Connection::Connecting, &events);
    }
    if account.is_none() {
        events.send(Event::SignInRequired(SIGN_IN_NOTICE.into()))?;
    }
    {
        let ticker = tx.clone();
        runtime.spawn(async move {
            loop {
                tokio::time::sleep(CONNECTION_TICK).await;
                if ticker
                    .send_async(Command::CheckConnection(false))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
    }
    let mut server: Option<Server> = None;
    let mut account_epoch = 0;
    let mut native_editor = native::Editor::default();
    let mut native_renewal = native::Renewal::default();
    let mut syncing = false;
    let mut saved_connection_tests = Vec::new();
    // One tag job at a time, on its own thread; later ones wait their turn.
    let mut tag_job_running = false;
    let mut tag_jobs: std::collections::VecDeque<TagJob> = Default::default();
    let mut generation = 0i64;
    let mut current_query = LibraryQuery::default();
    let mut current_request = 0;
    let mut failed_generations = HashSet::new();
    let mut artwork_queue = ArtworkQueue::default();
    #[cfg(feature = "test-support")]
    let mut artwork_clock = ArtworkClock::default();
    #[cfg(not(feature = "test-support"))]
    let artwork_clock = ArtworkClock::default();
    let mut profile_requests = HashSet::new();
    let mut profile_pending: VecDeque<(String, String, bool)> = VecDeque::new();
    let mut top_song_requests = HashSet::new();
    let mut mix_request = 0_u64;
    let mut deleted_playlists = HashSet::new();
    let mut submission_requests = HashSet::new();
    let mut discography_requests = HashSet::new();
    // Whether a name lookup is running; a sync starts one when none is.
    let mut looking_up_names = false;
    let mut release_requests: HashSet<String> = HashSet::new();
    let mut open_artist: Option<(u64, String, String)> = None;
    let mut slskd: Option<(String, Slskd)> = None;
    let mut watched: HashSet<String> = HashSet::new();
    let _ = tx.send(Command::ResumeDownloads);
    let mut published = 0;
    loop {
        native_editor.start(server.as_ref(), &paths, &runtime, &tx);
        if let Some(server) = server.clone() {
            for id in artwork_queue.take_ready(artwork_clock.now()) {
                let server = server.clone();
                let cache = paths.cache.clone();
                let tx = tx.clone();
                let namespace = server.account.namespace();
                runtime.spawn(async move {
                    let result = server
                        .artwork(&id, &cache)
                        .await
                        .map_err(|error| format!("{error:#}"));
                    let _ = tx.send(Command::ArtworkFinished(namespace, id, result));
                });
            }
        }
        if let Some(server) = server.clone() {
            while profile_requests.len() < 4 {
                let Some((name, id, full)) = profile_pending.pop_front() else {
                    break;
                };
                let key = cache_key(&name, &id);
                let namespace = server.account.namespace();
                if !profile_requests.insert((namespace.clone(), key.clone(), full)) {
                    continue;
                }
                let tx = tx.clone();
                let server = server.clone();
                runtime.spawn(async move {
                    let result = server.artist_profile(&name, &id, full).await.map_err(|_| {
                        "Artist information is unavailable from Navidrome.".to_string()
                    });
                    let _ = tx.send(Command::ArtistProfileLoaded(namespace, key, full, result));
                });
            }
        }
        if connection == Connection::Online
            && let Some(server) = server.clone()
        {
            for report in catalog
                .pending_scrobbles(&server.account.namespace())?
                .into_iter()
                .take(4_usize.saturating_sub(submission_requests.len()))
            {
                if catalog.attempt_scrobble(report.id)? {
                    submission_requests.insert((report.account.clone(), report.id));
                    let tx = tx.clone();
                    let server = server.clone();
                    runtime.spawn(async move {
                        let result = match server.scrobble(&report.track_id, true, report.started_ms).await {
                            Ok(()) => Ok(server.song(&report.track_id).await.ok().map(Arc::new)),
                            Err(_) => Err("Play confirmation was lost or rejected. It will not be sent again automatically to avoid duplicates.".into()),
                        };
                        let _ = tx.send(Command::ScrobbleFinished(report.account, report.id, result));
                    });
                }
            }
        }
        if !tag_job_running && let Some(job) = tag_jobs.pop_front() {
            tag_job_running = true;
            let path = catalog_path(&paths, account.as_ref());
            start_tag_job(job, path, &hooks, &tx, &events)?;
        }
        // Completed requests wake this actor; only artwork backoff needs a timer.
        let retry = server
            .as_ref()
            .and_then(|_| artwork_queue.next_retry(artwork_clock.now()));
        let received = match retry {
            Some(wait) => rx.recv_timeout(wait),
            None => rx.recv().map_err(|_| flume::RecvTimeoutError::Disconnected),
        };
        let command = match received {
            Ok(c) => c,
            Err(flume::RecvTimeoutError::Timeout) => continue,
            Err(flume::RecvTimeoutError::Disconnected) => break,
        };
        if let Command::Shutdown(ack) = command {
            let _ = devices.rollback_transfer(&catalog, &player);
            let (reply, queue) = flume::bounded(1);
            player.send(PlayerCommand::SaveQueue(reply));
            if let Ok(queue) = queue.recv_timeout(std::time::Duration::from_secs(2)) {
                queue_sync.quit(
                    &catalog,
                    queue,
                    server.as_ref().filter(|_| devices.can_save_queue()),
                )?;
            }
            player.send(PlayerCommand::Shutdown);
            let _ = ack.send(());
            break;
        }
        let manual_sign_in = matches!(
            &command,
            Command::Connected {
                reconnect_id: None,
                ..
            }
        );
        let result: Result<()> = (|| {
            match command {
                Command::RetryKaraoke => {
                    karaoke_download.retry(&paths, &runtime, &player, &events);
                }
                Command::CancelSmartPlaylist => native_editor.reset(),
                Command::LoadSmartRules(id) => {
                    native::Editor::require_server(server.as_ref())?;
                    native_editor.enqueue(native::Operation::Load(id), &events)?;
                }
                Command::SaveSmartPlaylist { id, name, rules } => {
                    native::Editor::require_server(server.as_ref())?;
                    anyhow::ensure!(!name.trim().is_empty(), "Enter a playlist name");
                    native_editor.enqueue(
                        native::Operation::Save {
                            id,
                            name,
                            rules: Box::new(rules),
                        },
                        &events,
                    )?;
                }
                Command::NativeSignIn(password) => {
                    let server = native::Editor::require_server(server.as_ref())?;
                    native_editor.sign_in(server, &paths, password, &runtime, &tx)?;
                }
                Command::NativeSignedIn(epoch, result) => native_editor.signed_in(epoch, result)?,
                Command::NativeRenewed(epoch, original, result) => {
                    native_renewal.complete(epoch, original, result, account.as_ref(), &paths)
                }
                Command::NativeSessionReady(epoch) => {
                    if epoch == native_editor.epoch {
                        native_editor.busy = false;
                    }
                }
                Command::NativeCompleted(epoch, result) => {
                    if let Some(reply) = native_editor.complete(epoch, result, &events)? {
                        match reply {
                            native::Reply::Rules(id, rules) => {
                                events.send(Event::SmartRules(id, rules))?
                            }
                            native::Reply::Saved(id) => {
                                events.send(Event::SmartPlaylistSaved(id.clone()))?;
                                let server =
                                    native::Editor::require_server(server.as_ref())?.clone();
                                let tx = tx.clone();
                                native_editor.busy = true;
                                runtime.spawn(async move {
                                    let result = async {
                                        let lists = server.playlists().await.map_err(|_| {
                                            "Saved, but could not refresh playlists".to_string()
                                        })?;
                                        let playlist =
                                            server.playlist(&id).await.map_err(|_| {
                                                "Saved, but could not refresh playlist tracks"
                                                    .to_string()
                                            })?;
                                        Ok((lists, playlist))
                                    }
                                    .await;
                                    let _ = tx.send(Command::NativeRefreshed(epoch, result));
                                });
                            }
                        }
                    }
                }
                Command::NativeRefreshed(epoch, result) => {
                    if epoch == native_editor.epoch {
                        native_editor.busy = false;
                        let (playlists, playlist) = result.map_err(anyhow::Error::msg)?;
                        catalog.save_playlist_summaries(&playlists, true)?;
                        catalog.save_playlist(&playlist)?;
                        events.send(Event::Playlists(catalog.playlist_summaries()?))?;
                        events.send(Event::Playlist(playlist))?;
                    }
                }
                Command::Initialize => {
                    events.send(Event::Ready(account.clone(), catalog.state("preferences")?))?;
                    if let Some(server) = &server {
                        events.send(Event::NativeAvailable(server.is_navidrome))?;
                    }
                    events.send(Event::Playlists(catalog.playlist_summaries()?))?;
                    if let Some(account) = &account {
                        match paths.credentials(account) {
                            Ok(Some(_)) => {}
                            Ok(None) => {
                                events.send(Event::SignInRequired(SIGN_IN_NOTICE.into()))?
                            }
                            Err(error) => {
                                events.send(Event::SignInRequired(format!("{error:#}")))?
                            }
                        }
                    }
                }
                Command::Connect(account, password) => {
                    let command_tx = tx.clone();
                    let events = events.clone();
                    let paths = paths.clone();
                    runtime.spawn(async move {
                        let result = async {
                            let mut server = Server::sign_in(&paths, account, &password)?;
                            let label = server.connect().await?;
                            if !password.is_empty() {
                                paths.save_credentials(&server.account, server.credentials())?;
                            }
                            Ok::<_, anyhow::Error>((server, label))
                        }
                        .await;
                        match result {
                            Ok((server, label)) => {
                                let session = native::sign_in_session(&server, &paths, password);
                                let _ = command_tx.send(Command::Connected {
                                    server,
                                    label,
                                    session,
                                    reconnect_id: None,
                                });
                            }
                            Err(error) => {
                                let _ = events.send(Event::SignInFailed(format!(
                                    "Could not connect: {error:#}"
                                )));
                            }
                        }
                    });
                }
                Command::Connected {
                    server: value,
                    label,
                    session,
                    reconnect_id,
                } => {
                    if reconnect_id.is_some() && reconnect_id != checking {
                        return Ok(());
                    }
                    if account.as_ref().map(Account::namespace) != Some(value.account.namespace()) {
                        if syncing {
                            anyhow::bail!(
                                "Wait for the current refresh to finish before changing accounts"
                            );
                        }
                        native_editor.reset();
                        native_renewal.reset();
                        if account.is_some() {
                            let (reply, saved) = flume::bounded(1);
                            player.send(PlayerCommand::SaveQueue(reply));
                            let saved =
                                saved.recv_timeout(Duration::from_secs(2)).map_err(|_| {
                                    anyhow::anyhow!(
                                        "Could not save the current queue before changing accounts"
                                    )
                                })?;
                            catalog.set_state("queue", &saved)?;
                        }
                        artwork_queue = ArtworkQueue::default();
                        profile_pending.clear();
                        let previous: Preferences = catalog.state("preferences")?;
                        catalog = Catalog::open(&catalog_path(&paths, Some(&value.account)))?;
                        account_epoch += 1;
                        // A new account, such as the same server at a new address, starts
                        // from the settings and tabs in use rather than the defaults.
                        let prefs = match catalog.state::<Option<Preferences>>("preferences")? {
                            Some(prefs) => prefs,
                            None => {
                                catalog.set_state("preferences", &previous)?;
                                previous
                            }
                        };
                        player.send(PlayerCommand::Preferences(Box::new(prefs.clone())));
                        restore_queue(&catalog, &player, value.account.namespace())?;
                        events.send(Event::Ready(Some(value.account.clone()), prefs))?;
                        slskd = None;
                        watched.clear();
                        open_artist = None;
                        let _ = tx.send(Command::ResumeDownloads);
                    }
                    paths.save_account(&value.account)?;
                    native_editor.session(session);
                    account = Some(value.account.clone());
                    let prefs: Preferences = catalog.state("preferences")?;
                    devices.configure(&paths, account.as_ref(), &prefs, &events);
                    checking = None;
                    queue_sync.connected(&value);
                    last_check = Instant::now();
                    set_connection(&mut connection, Connection::Online, &events);
                    player.send(PlayerCommand::Server(value.clone()));
                    server = Some(value.clone());
                    artwork_queue.retry_failed(artwork_clock.now());
                    // An artist page opened while offline skipped its lookup.
                    if let Some((_, name, id)) = &open_artist {
                        let _ = tx.send(Command::Discography(name.clone(), id.clone()));
                    }
                    events.send(Event::Connected(
                        value.account.clone(),
                        label,
                        manual_sign_in,
                    ))?;
                    for id in saved_connection_tests.drain(..) {
                        if reconnect_id.is_some() {
                            events.send(Event::SavedConnectionTested(id, Ok(())))?;
                        }
                    }
                    events.send(Event::NativeAvailable(value.is_navidrome))?;
                    events.send(Event::View(current_request, catalog.view(&current_query)?))?;
                    if !syncing {
                        set_syncing(&mut syncing, true, &events);
                        generation = chrono::Utc::now().timestamp_micros();
                        native_renewal.start(&value, &paths, &runtime, &tx);
                        begin_sync(value, tx.clone(), events.clone(), &runtime, generation);
                    }
                }
                Command::Refresh => {
                    catalog.invalidate_artist_profiles()?;
                    artwork_queue.retry_failed(artwork_clock.now());
                    events.send(Event::ArtworkRetrying)?;
                    if let Some(server) = server.clone() {
                        if !syncing {
                            set_syncing(&mut syncing, true, &events);
                            generation = chrono::Utc::now().timestamp_micros();
                            native_renewal.start(&server, &paths, &runtime, &tx);
                            begin_sync(server, tx.clone(), events.clone(), &runtime, generation);
                        }
                    } else {
                        anyhow::bail!("Open Settings to connect to your server");
                    }
                }
                Command::Tracks(batch_generation, tracks) => {
                    if generation == batch_generation && !failed_generations.contains(&generation) {
                        if let Err(error) = catalog.put_tracks(&tracks, generation) {
                            failed_generations.insert(generation);
                            set_syncing(&mut syncing, false, &events);
                            return Err(error);
                        }
                        published += tracks.len();
                        if published >= 5000 {
                            published = 0;
                            events.send(Event::View(
                                current_request,
                                catalog.view(&current_query)?,
                            ))?;
                        }
                    }
                }
                Command::Albums(batch_generation, albums) => {
                    if generation == batch_generation
                        && !failed_generations.contains(&generation)
                        && let Err(error) = catalog.put_albums(&albums, generation)
                    {
                        failed_generations.insert(generation);
                        set_syncing(&mut syncing, false, &events);
                        return Err(error);
                    }
                }
                Command::Synced(batch_generation, playlists, can_delete) => {
                    if generation == batch_generation && !failed_generations.contains(&generation) {
                        let refresh = catalog
                            .cached_playlist_summaries()?
                            .into_iter()
                            .filter(|cached| {
                                playlists.iter().any(|playlist| playlist.id == cached.id)
                                    && crate::playlists::refresh_due(
                                        cached,
                                        account.as_ref().map(|account| account.username.as_str()),
                                        chrono::Utc::now(),
                                    )
                            })
                            .map(|playlist| playlist.id)
                            .collect::<Vec<_>>();
                        if can_delete {
                            catalog.finish_sync(generation)?;
                        }
                        catalog.save_playlist_summaries(&playlists, can_delete)?;
                        if can_delete {
                            let (mutations, rescanned) = reconcile_tags(&catalog)?;
                            for mutation in mutations {
                                tx.send(Command::Mutate(mutation))?;
                            }
                            for (old, track) in rescanned {
                                player.send(if old == track.id {
                                    PlayerCommand::UpdateTrack(track.clone())
                                } else {
                                    PlayerCommand::RetagTrack(old, track.clone())
                                });
                                events.send(Event::TrackUpdated(track))?;
                            }
                        }
                        set_syncing(&mut syncing, false, &events);
                        events.send(Event::Playlists(catalog.playlist_summaries()?))?;
                        for id in refresh {
                            tx.send(Command::Playlist(id))?;
                        }
                        events.send(Event::View(current_request, catalog.view(&current_query)?))?;
                        events.send(Event::Status(if can_delete {
                            format!(
                                "Up to date · {} tracks · {} albums",
                                catalog.count()?,
                                catalog.album_count()?
                            )
                        } else {
                            "Server scan in progress · refresh again when complete".into()
                        }))?;
                        // A refresh can turn a missing release into an owned one.
                        let mut finished = catalog
                            .state::<Vec<DownloadJob>>(DOWNLOADS)?
                            .into_iter()
                            .filter(|job| job.state != JobState::Active)
                            .map(|job| job.artist)
                            .collect::<Vec<_>>();
                        finished.sort();
                        finished.dedup();
                        for key in finished {
                            // The key is the artist's normalised name and ID, which is all a lookup needs.
                            if let Some((name, id)) = key.split_once('\n') {
                                publish_discography(&catalog, &events, name, id, false)?;
                            }
                        }
                        if let Some((request, name, id)) = &open_artist {
                            events.send(Event::Artist(*request, catalog.artist_page(name, id)?))?;
                            publish_discography(&catalog, &events, name, id, false)?;
                        }
                        if can_delete {
                            tx.send(Command::LookUpNames)?;
                        }
                    }
                }
                Command::LookUpNames => {
                    let due = catalog.names_to_look_up(chrono::Utc::now().timestamp())?;
                    if !looking_up_names && !due.is_empty() {
                        looking_up_names = true;
                        let mut names = musicbrainz.names();
                        let tx = tx.clone();
                        runtime.spawn(async move {
                            // A failure ends this lookup; the names it didn't
                            // answer are still due after the next sync.
                            let _ = names
                                .look_up(&due, |found| {
                                    let _ = tx.send(Command::NamesFound(found));
                                })
                                .await;
                            let _ = tx.send(Command::NamesLookedUp);
                        });
                    }
                }
                Command::NamesFound(found) => {
                    catalog.save_name_aliases(&found, chrono::Utc::now().timestamp())?;
                }
                Command::NamesLookedUp => looking_up_names = false,
                Command::Query(request, query) => {
                    if request == query_epoch.load(Ordering::Acquire) {
                        current_query = query;
                        current_request = request;
                        events.send(Event::View(request, catalog.view(&current_query)?))?;
                    }
                }
                Command::Page(request, revision, query, offset) => {
                    if request == query_epoch.load(Ordering::Acquire) {
                        if revision != catalog.revision() {
                            // A sync or edit changed the ordering since the first page.
                            events.send(Event::View(request, catalog.view(&query)?))?;
                        } else {
                            events.send(Event::Page(
                                request,
                                revision,
                                offset,
                                catalog.tracks(&query, offset, 500)?,
                            ))?;
                        }
                    }
                }
                Command::GroupTracks(request, query, id) => {
                    if request == query_epoch.load(Ordering::Acquire) {
                        events.send(Event::GroupTracks(
                            request,
                            id.clone(),
                            catalog.album_tracks_matching(&query, &id)?,
                        ))?;
                    }
                }
                Command::PlayTrack(id) => {
                    devices.playback_intent(
                        &player,
                        PlayerCommand::Replace(catalog.album_queue_from(&id)?, 0),
                    );
                }
                Command::AlbumDetails(id) => {
                    if let Some(album) = catalog.album(&id)? {
                        events.send(Event::AlbumDetails(album))?;
                    }
                }
                Command::Album(id) => {
                    events.send(Event::Album(id.clone(), catalog.album_tracks(&id)?))?;
                    if let Some(server) = server.clone() {
                        let tx = tx.clone();
                        let events = events.clone();
                        runtime.spawn(async move {
                            if let Ok((album, tracks)) = server.album(&id).await {
                                let _ = tx.send(Command::Albums(generation, vec![album]));
                                let _ = events.send(Event::Album(
                                    id,
                                    tracks.into_iter().map(Arc::new).collect(),
                                ));
                            }
                        });
                    }
                }
                Command::Artist(request, name, id) => {
                    events.send(Event::Artist(request, catalog.artist_page(&name, &id)?))?;
                    open_artist = Some((request, name.clone(), id.clone()));
                    let _ = tx.send(Command::Discography(name.clone(), id.clone()));
                    let _ = tx.send(Command::ArtistProfile(name, id, true));
                }
                Command::Discography(name, id) => {
                    let key = cache_key(&name, &id);
                    let cached: Option<Discography> =
                        catalog.state(&format!("discography:v1:{key}"))?;
                    let now = chrono::Utc::now().timestamp_millis();
                    let fetch = !cached.as_ref().is_some_and(|known| known.fresh(now))
                        && !discography::is_various_artists(&name, "");
                    let server = server.clone().filter(|_| fetch);
                    let (known_artist, overview) = cached
                        .as_ref()
                        .map(|known| (known.artist.clone(), known.overview))
                        .unwrap_or_default();
                    publish_discography(
                        &catalog,
                        &events,
                        &name,
                        &id,
                        cached.is_none() && server.is_some(),
                    )?;
                    if let Some(server) = server {
                        let namespace = server.account.namespace();
                        if discography_requests.insert((namespace.clone(), key.clone())) {
                            let titles: HashSet<String> = catalog
                                .artist_releases(&name, &id)?
                                .iter()
                                .map(|album| discography::fold(&album.name))
                                .collect();
                            let tx = tx.clone();
                            let musicbrainz = musicbrainz.clone();
                            runtime.spawn(async move {
                                let result = async {
                                    let unknown = || Discography {
                                        fetched_ms: chrono::Utc::now().timestamp_millis(),
                                        ..Default::default()
                                    };
                                    let mut artist = server.artist_mbid(&id).await?;
                                    if discography::is_various_artists(&name, &artist) {
                                        return Ok(unknown());
                                    }
                                    if artist.is_empty() {
                                        artist = known_artist.clone();
                                    }
                                    if artist.is_empty() {
                                        artist = musicbrainz
                                            .resolve_artist(&name, &titles)
                                            .await?
                                            .unwrap_or_default();
                                    }
                                    if artist.is_empty() {
                                        return Ok(unknown());
                                    }
                                    let overview = overview && artist == known_artist;
                                    musicbrainz.discography(&artist, overview).await
                                }
                                .await
                                .map_err(|error: anyhow::Error| format!("{error:#}"));
                                let _ = tx.send(Command::DiscographyLoaded(
                                    namespace, key, name, id, result,
                                ));
                            });
                        }
                    }
                }
                Command::DiscographyLoaded(namespace, key, name, id, result) => {
                    discography_requests.remove(&(namespace.clone(), key.clone()));
                    if account.as_ref().map(Account::namespace) == Some(namespace) {
                        let state = format!("discography:v1:{key}");
                        match result {
                            Ok(found) => {
                                catalog.set_state(&state, &Some(&found))?;
                                publish_discography(&catalog, &events, &name, &id, false)?;
                            }
                            // A failed lookup keeps whatever was cached; with nothing
                            // cached, the page says why the section is empty.
                            Err(error) => {
                                let mut view = discography_view(&catalog, &name, &id, false)?;
                                if catalog.state::<Option<Discography>>(&state)?.is_none() {
                                    view.error = Some(error);
                                }
                                publish_discography_view(&catalog, &events, key, view)?;
                            }
                        }
                    }
                }
                Command::ReleaseDetails(group) => {
                    let cached: Option<ReleaseDetails> =
                        catalog.state(&format!("release-details:v1:{group}"))?;
                    let now = chrono::Utc::now().timestamp_millis();
                    if let Some(details) = cached.clone() {
                        events.send(Event::ReleaseDetails(group.clone(), Ok(Arc::new(details))))?;
                    }
                    if !cached.is_some_and(|known| known.fresh(now))
                        && release_requests.insert(group.clone())
                    {
                        let tx = tx.clone();
                        let musicbrainz = musicbrainz.clone();
                        runtime.spawn(async move {
                            let result = musicbrainz
                                .release_details(&group)
                                .await
                                .map_err(|error| format!("{error:#}"));
                            let _ = tx.send(Command::ReleaseDetailsLoaded(group, result));
                        });
                    }
                }
                Command::ReleaseDetailsLoaded(group, result) => {
                    release_requests.remove(&group);
                    let key = format!("release-details:v1:{group}");
                    match result {
                        Ok(details) => {
                            catalog.set_state(&key, &Some(&details))?;
                            events.send(Event::ReleaseDetails(group, Ok(Arc::new(details))))?;
                        }
                        // A failed lookup keeps what was cached and only reports when nothing was.
                        Err(error) => {
                            if catalog.state::<Option<ReleaseDetails>>(&key)?.is_none() {
                                events.send(Event::ReleaseDetails(group, Err(error)))?;
                            }
                        }
                    }
                }
                Command::HideRelease(name, id, release) => {
                    let state = format!("discography-hidden:{}", cache_key(&name, &id));
                    let mut hidden: Vec<String> = catalog.state(&state)?;
                    if !hidden.contains(&release) {
                        hidden.push(release);
                        catalog.set_state(&state, &hidden)?;
                    }
                    publish_discography(&catalog, &events, &name, &id, false)?;
                }
                Command::SlskdTest(id) => match catalog
                    .state::<Preferences>("preferences")
                    .and_then(|prefs| saved_slskd_client(&mut slskd, &prefs.downloads.url, &paths))
                {
                    Ok(client) => {
                        let events = events.clone();
                        runtime.spawn(async move {
                            let status = client
                                .test()
                                .await
                                .unwrap_or_else(SlskdConnectionStatus::from_error);
                            let _ = events.send(Event::SlskdTested(id, status));
                        });
                    }
                    Err(error) => events.send(Event::SlskdTested(
                        id,
                        SlskdConnectionStatus::from_error(error),
                    ))?,
                },
                Command::SoulseekSearch(release, query) => {
                    match slskd_client(&mut slskd, &catalog, &paths) {
                        Ok(client) => {
                            let events = events.clone();
                            let musicbrainz = musicbrainz.clone();
                            let known = catalog
                                .state::<Option<ReleaseDetails>>(&format!(
                                    "release-details:v1:{release}"
                                ))?
                                .map(|details| details.tracks.len() as u32)
                                .filter(|tracks| *tracks > 0);
                            events.send(Event::SoulseekSearch(
                                release.clone(),
                                SearchUpdate::Searching(0),
                            ))?;
                            runtime.spawn(async move {
                                let progress = events.clone();
                                let searching = release.clone();
                                let (responses, expected) = tokio::join!(
                                    client.search(&query, move |count| {
                                        let _ = progress.send(Event::SoulseekSearch(
                                            searching.clone(),
                                            SearchUpdate::Searching(count),
                                        ));
                                    }),
                                    async {
                                        match known {
                                            Some(tracks) => Ok(Some(tracks)),
                                            None => musicbrainz.track_count(&release).await,
                                        }
                                    }
                                );
                                let expected = expected.ok().flatten();
                                let _ = events.send(Event::SoulseekSearch(
                                    release,
                                    match responses {
                                        Ok(responses) => SearchUpdate::Results(
                                            Arc::new(crate::slskd::candidates(
                                                &responses, expected,
                                            )),
                                            expected,
                                        ),
                                        Err(error) => SearchUpdate::Failed(format!("{error:#}")),
                                    },
                                ));
                            });
                        }
                        Err(error) => events.send(Event::SoulseekSearch(
                            release,
                            SearchUpdate::Failed(format!("{error:#}")),
                        ))?,
                    }
                }
                Command::Download(request) => {
                    let namespace = account.as_ref().map(Account::namespace).unwrap_or_default();
                    let DownloadRequest {
                        artist,
                        artist_id,
                        release,
                        title,
                        expected,
                        candidate,
                    } = *request;
                    let client = match slskd_client(&mut slskd, &catalog, &paths) {
                        Ok(client) => client,
                        Err(error) => {
                            events
                                .send(Event::DownloadNotStarted(release, format!("{error:#}")))?;
                            return Ok(());
                        }
                    };
                    if !watched.insert(release.clone()) {
                        events.send(Event::DownloadNotStarted(
                            release,
                            "This release is already downloading.".into(),
                        ))?;
                        return Ok(());
                    }
                    let tx = tx.clone();
                    let runtime_handle = runtime.clone();
                    runtime.spawn(async move {
                        // Search hits only cover files that matched the text; take the whole folder.
                        let mut files = candidate.files.clone();
                        if let Ok(listed) = client
                            .directory(&candidate.username, &candidate.directory)
                            .await
                        {
                            for file in listed {
                                if !files.iter().any(|known| known.filename == file.filename) {
                                    files.push(file);
                                }
                            }
                        }
                        let mut job = DownloadJob {
                            artist: cache_key(&artist, &artist_id),
                            artist_name: artist.clone(),
                            release,
                            title,
                            username: candidate.username.clone(),
                            expected,
                            files: files.iter().map(|file| file.filename.clone()).collect(),
                            ..Default::default()
                        };
                        job.progress.total = job.files.len() as u32;
                        match client.enqueue(&candidate.username, &files).await {
                            Ok(()) => {
                                let _ = tx
                                    .send(Command::DownloadUpdate(namespace.clone(), job.clone()));
                                watch_download(&runtime_handle, client, tx, namespace, job);
                            }
                            Err(error) => {
                                let _ = tx.send(Command::DownloadRejected(
                                    namespace,
                                    job.release,
                                    format!(
                                        "{} did not accept the request: {error:#}",
                                        candidate.username
                                    ),
                                ));
                            }
                        }
                    });
                }
                Command::DownloadUpdate(namespace, job) => {
                    if account.as_ref().map(Account::namespace) == Some(namespace) {
                        let mut jobs: Vec<DownloadJob> = catalog.state(DOWNLOADS)?;
                        let finished = job.state != JobState::Active;
                        let downloaded = job.state == JobState::Downloaded;
                        if finished {
                            watched.remove(&job.release);
                        }
                        match jobs.iter_mut().find(|known| known.release == job.release) {
                            Some(known) => *known = job,
                            None => jobs.push(job),
                        }
                        catalog.set_state(DOWNLOADS, &jobs)?;
                        events.send(Event::Downloads(Arc::new(jobs)))?;
                        if downloaded && let Some(server) = server.clone() {
                            let tx = tx.clone();
                            let events = events.clone();
                            runtime.spawn(async move {
                                // slskd reports success just before it moves the file into place.
                                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                                if server.start_scan().await.is_err() {
                                    return;
                                }
                                let _ = events.send(Event::Status(
                                    "Download finished · Navidrome is scanning".into(),
                                ));
                                for _ in 0..200 {
                                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                                    if matches!(server.scan_status().await, Ok(false)) {
                                        break;
                                    }
                                }
                                let _ = tx.send(Command::Refresh);
                            });
                        }
                    }
                }
                Command::DownloadRejected(namespace, release, message) => {
                    if account.as_ref().map(Account::namespace) == Some(namespace) {
                        watched.remove(&release);
                        let mut jobs: Vec<DownloadJob> = catalog.state(DOWNLOADS)?;
                        jobs.retain(|job| job.release != release);
                        catalog.set_state(DOWNLOADS, &jobs)?;
                        events.send(Event::Downloads(Arc::new(jobs)))?;
                        events.send(Event::DownloadNotStarted(release, message))?;
                    }
                }
                Command::DismissDownload(release) => {
                    watched.remove(&release);
                    let mut jobs: Vec<DownloadJob> = catalog.state(DOWNLOADS)?;
                    jobs.retain(|job| job.release != release);
                    catalog.set_state(DOWNLOADS, &jobs)?;
                    events.send(Event::Downloads(Arc::new(jobs)))?;
                }
                Command::ResumeDownloads => {
                    let jobs: Vec<DownloadJob> = catalog.state(DOWNLOADS)?;
                    events.send(Event::Downloads(Arc::new(jobs.clone())))?;
                    let active = jobs
                        .into_iter()
                        .filter(|job| job.state == JobState::Active)
                        .collect::<Vec<_>>();
                    if !active.is_empty()
                        && let Ok(client) = slskd_client(&mut slskd, &catalog, &paths)
                    {
                        let namespace =
                            account.as_ref().map(Account::namespace).unwrap_or_default();
                        for job in active {
                            if watched.insert(job.release.clone()) {
                                watch_download(
                                    &runtime,
                                    client.clone(),
                                    tx.clone(),
                                    namespace.clone(),
                                    job,
                                );
                            }
                        }
                    }
                }
                Command::ArtistProfile(name, id, full) => {
                    let key = cache_key(&name, &id);
                    let mut cached = catalog.artist_profile(&key)?;
                    if let Some(profile) = &mut cached {
                        catalog.hydrate_artist_profile(profile)?;
                    }
                    if let Some(profile) = &cached {
                        events
                            .send(Event::ArtistProfile(key.clone(), Arc::new(profile.clone())))?;
                    }
                    let now = chrono::Utc::now().timestamp_millis();
                    let fresh = cached
                        .as_ref()
                        .is_some_and(|profile| profile.fresh(full, now));
                    if !fresh && server.is_some() {
                        let namespace =
                            account.as_ref().map(Account::namespace).unwrap_or_default();
                        if !profile_requests.contains(&(namespace, key.clone(), full))
                            && !profile_pending.iter().any(
                                |(pending_name, pending_id, pending_full)| {
                                    cache_key(pending_name, pending_id) == key
                                        && (*pending_full || !full)
                                },
                            )
                        {
                            if full {
                                profile_pending.push_front((name, id, full));
                            } else {
                                profile_pending.push_back((name, id, full));
                            }
                        }
                    } else if cached.is_none() && server.is_none() {
                        events.send(Event::ArtistProfile(
                            key,
                            Arc::new(ArtistProfile {
                                name,
                                ..Default::default()
                            }),
                        ))?;
                    }
                }
                Command::ArtistProfileLoaded(namespace, key, full, result) => {
                    profile_requests.remove(&(namespace.clone(), key.clone(), full));
                    if account.as_ref().map(Account::namespace) == Some(namespace) {
                        let previous = catalog.artist_profile(&key)?;
                        let mut profile = result.unwrap_or_else(|_| ArtistProfile {
                            fetched_ms: chrono::Utc::now().timestamp_millis(),
                            ..Default::default()
                        });
                        if !profile.complete
                            && let Some(old) = previous
                        {
                            if profile.name.is_empty() {
                                profile.name = old.name;
                            }
                            if profile.id.is_empty() {
                                profile.id = old.id;
                            }
                            if profile.portrait.is_empty() {
                                profile.portrait = old.portrait;
                            }
                            profile.biography = old.biography;
                            profile.similar = old.similar;
                            profile.popular = old.popular;
                            profile.url = old.url;
                            if old.complete {
                                profile.complete = true;
                                profile.fetched_ms = old.fetched_ms;
                            }
                        }
                        catalog.hydrate_artist_profile(&mut profile)?;
                        catalog.save_artist_profile(&key, &profile)?;
                        events.send(Event::ArtistProfile(key, Arc::new(profile)))?;
                    }
                }
                Command::TopSongs(name, id) => {
                    let key = cache_key(&name, &id);
                    let cached: Option<TopSongs> = catalog.state(&format!("top-songs:{key}"))?;
                    if let Some(top) = &cached {
                        events.send(Event::TopSongs(key.clone(), Arc::new(top.clone())))?;
                    }
                    let now = chrono::Utc::now().timestamp_millis();
                    if !cached.is_some_and(|top| top.fresh(now))
                        && let Some(server) = server.clone()
                    {
                        let namespace = server.account.namespace();
                        if top_song_requests.insert((namespace.clone(), key.clone())) {
                            let tx = tx.clone();
                            runtime.spawn(async move {
                                let result = server
                                    .top_songs(&name, &id)
                                    .await
                                    .map(|tracks| {
                                        TopSongs::from_tracks(
                                            &tracks,
                                            chrono::Utc::now().timestamp_millis(),
                                        )
                                    })
                                    .map_err(|error| format!("{error:#}"));
                                let _ = tx.send(Command::TopSongsLoaded(namespace, key, result));
                            });
                        }
                    }
                }
                Command::TopSongsLoaded(namespace, key, result) => {
                    top_song_requests.remove(&(namespace.clone(), key.clone()));
                    if account.as_ref().map(Account::namespace) == Some(namespace)
                        && let Ok(top) = result
                    {
                        catalog.set_state(&format!("top-songs:{key}"), &Some(&top))?;
                        events.send(Event::TopSongs(key, Arc::new(top)))?;
                    }
                }
                Command::Playlist(id) => {
                    if let Some(playlist) = catalog.playlist(&id)? {
                        events.send(Event::Playlist(playlist))?;
                    }
                    if let Some(server) = server.clone() {
                        let tx = tx.clone();
                        runtime.spawn(async move {
                            match server.playlist(&id).await {
                                Ok(playlist) => {
                                    let _ = tx.send(Command::PlaylistLoaded(
                                        server.account.namespace(),
                                        playlist,
                                    ));
                                }
                                Err(error) => {
                                    let _ = tx.send(Command::Error(format!(
                                        "Could not load playlist: {error:#}"
                                    )));
                                }
                            }
                        });
                    }
                }
                Command::PlaylistsLoaded(namespace, playlists) => {
                    if account.as_ref().map(Account::namespace) == Some(namespace) {
                        catalog.save_playlist_summaries(&playlists, true)?;
                        events.send(Event::Playlists(catalog.playlist_summaries()?))?;
                    }
                }
                Command::PlaylistLoaded(namespace, playlist) => {
                    if account.as_ref().map(Account::namespace) == Some(namespace.clone())
                        && !deleted_playlists.contains(&(namespace, playlist.id.clone()))
                    {
                        catalog.save_playlist(&playlist)?;
                        events.send(Event::Playlist(playlist))?;
                        events.send(Event::Playlists(catalog.playlist_summaries()?))?;
                    }
                }
                Command::Lyrics(track) => {
                    // Older cache entries contain flattened text with timing discarded.
                    let key = format!("lyrics:v2:{}", track.id);
                    let cached: Option<Lyrics> = catalog.state(&key)?;
                    if let Some(lyrics) = cached {
                        events.send(Event::Lyrics(track.id.clone(), Ok(Arc::new(lyrics))))?;
                    } else if let Some(server) = server.clone() {
                        let tx = tx.clone();
                        runtime.spawn(async move {
                            let result = server
                                .lyrics(&track)
                                .await
                                .map_err(|error| format!("{error:#}"));
                            let _ = tx.send(Command::LyricsLoaded(
                                server.account.namespace(),
                                track.id.clone(),
                                result,
                            ));
                        });
                    } else {
                        events.send(Event::Lyrics(
                            track.id.clone(),
                            Err("Lyrics are unavailable while offline.".into()),
                        ))?;
                    }
                }
                Command::LyricsLoaded(namespace, id, result) => {
                    if account.as_ref().map(Account::namespace) == Some(namespace) {
                        if let Ok(lyrics) = &result {
                            catalog.set_state(&format!("lyrics:v2:{id}"), &Some(lyrics))?;
                        }
                        events.send(Event::Lyrics(id, result.map(Arc::new)))?;
                    }
                }
                #[cfg(feature = "test-support")]
                Command::ArtworkTime(elapsed, reply) => {
                    artwork_clock.offset += elapsed;
                    let _ = reply.send(artwork_queue.next_retry(artwork_clock.now()));
                }
                Command::Artwork(id, fetch) => {
                    if let Some(account) = &account {
                        let namespace = account.namespace();
                        let path = paths
                            .cache
                            .join(&namespace)
                            .join(format!("{}.art", blake3::hash(id.as_bytes()).to_hex()));
                        if path.exists() {
                            publish_artwork(&runtime, &tx, &events, namespace, id, path);
                            return Ok(());
                        }
                    }
                    if let Some(priority) = fetch {
                        artwork_queue.request(id, artwork_clock.now(), priority);
                    }
                }
                Command::Backdrop(id) => {
                    if let Some(account) = &account {
                        let namespace = account.namespace();
                        let art = paths
                            .cache
                            .join(&namespace)
                            .join(format!("{}.art", blake3::hash(id.as_bytes()).to_hex()));
                        let tx = tx.clone();
                        runtime.spawn_blocking(move || {
                            let result = backdrop::load_or_render(&art)
                                .map_err(|error| format!("{error:#}"));
                            let _ = tx.send(Command::BackdropFinished(namespace, id, result));
                        });
                    }
                }
                Command::BackdropFinished(namespace, id, result) => {
                    if let Ok(backdrop) = result
                        && account
                            .as_ref()
                            .is_some_and(|account| account.namespace() == namespace)
                    {
                        events.send(Event::Backdrop(id, Arc::new(backdrop)))?;
                    }
                }
                Command::ArtworkFinished(namespace, id, result) => {
                    if account
                        .as_ref()
                        .is_some_and(|account| account.namespace() == namespace)
                    {
                        match result {
                            Ok(path) => {
                                artwork_queue.finished(&id, true, artwork_clock.now());
                                publish_artwork(&runtime, &tx, &events, namespace, id, path);
                            }
                            Err(_) => {
                                if artwork_queue.finished(&id, false, artwork_clock.now()) {
                                    events.send(Event::ArtworkFailed(id))?;
                                }
                            }
                        }
                    }
                }
                Command::ArtworkPrepared(namespace, id, path, thumbs) => {
                    if account
                        .as_ref()
                        .is_some_and(|account| account.namespace() == namespace)
                    {
                        events.send(Event::Artwork(id, path, thumbs))?;
                    }
                }
                Command::PlayIds(ids, at) => {
                    let tracks = catalog.by_ids(&ids)?;
                    devices.playback_intent(&player, PlayerCommand::Replace(tracks, at));
                }
                Command::InstantMix(id) => {
                    mix_request += 1;
                    let kind = crate::mix::MixKind::Instant(
                        catalog
                            .by_ids(std::slice::from_ref(&id))?
                            .into_iter()
                            .next(),
                    );
                    request_mix(
                        &runtime,
                        &tx,
                        &events,
                        server.clone(),
                        (account_epoch, mix_request),
                        kind,
                        id,
                    )?;
                }
                Command::ArtistRadio(_, id) => {
                    mix_request += 1;
                    if id.is_empty() || id == "-1" {
                        events.send(Event::Error(
                            "Artist Radio needs an artist the server knows.".into(),
                        ))?;
                    } else {
                        let kind = crate::mix::MixKind::Radio;
                        request_mix(
                            &runtime,
                            &tx,
                            &events,
                            server.clone(),
                            (account_epoch, mix_request),
                            kind,
                            id,
                        )?;
                    }
                }
                Command::MixLoaded(epoch, request, kind, result) => {
                    if epoch == account_epoch && request == mix_request {
                        match result.map(|similar| kind.queue(similar)) {
                            Ok(tracks) if tracks.is_empty() => events.send(Event::Status(
                                "No similar songs found. The server may still be analysing your library."
                                    .into(),
                            ))?,
                            Ok(tracks) => {
                                devices.playback_intent(&player, PlayerCommand::Replace(tracks, 0))
                            }
                            Err(error) => events.send(Event::Error(format!(
                                "Could not start {}: {error}",
                                kind.label()
                            )))?,
                        }
                    }
                }
                Command::ShuffleArtist(name, id) => {
                    use rand::seq::SliceRandom;
                    let mut tracks = catalog.artist_tracks(&name, &id)?;
                    if tracks.is_empty() {
                        events.send(Event::Status(format!(
                            "No songs by {name} in your library."
                        )))?;
                    } else {
                        tracks.shuffle(&mut rand::rng());
                        devices.playback_intent(&player, PlayerCommand::Replace(tracks, 0));
                    }
                }
                Command::QueueEnding(ending) => {
                    let prefs: Preferences = catalog.state("preferences")?;
                    // Only this device's own queue: a controlled device keeps its own.
                    if prefs.auto_mix
                        && prefs.repeat == RepeatMode::Off
                        && devices.status.remote_id().is_none()
                        && let Some(server) = server.clone()
                    {
                        let tx = tx.clone();
                        let epoch = account_epoch;
                        runtime.spawn(async move {
                            let result = server
                                .similar_songs(&ending.seed, crate::mix::CONTINUATION_SIZE)
                                .await
                                .map_err(|error| format!("{error:#}"));
                            let _ = tx.send(Command::ContinuationLoaded(epoch, ending, result));
                        });
                    }
                }
                Command::ContinuationLoaded(epoch, ending, result) => {
                    let snapshot = playback_sample.borrow().clone();
                    if epoch == account_epoch
                        && let Ok(similar) = result
                        && ending.current(&snapshot)
                    {
                        let additions = ending.additions(similar, &snapshot);
                        if !additions.is_empty() {
                            player.send(PlayerCommand::Insert(additions, Placement::Last));
                        }
                    }
                }
                Command::PlayAlbum(id) => {
                    devices.playback_intent(
                        &player,
                        PlayerCommand::Replace(catalog.album_tracks(&id)?, 0),
                    );
                }
                Command::PlayAlbumMatching(query, id) => {
                    devices.playback_intent(
                        &player,
                        PlayerCommand::Replace(catalog.album_tracks_matching(&query, &id)?, 0),
                    );
                }
                Command::Enqueue(ids, placement) => {
                    devices.playback_intent(
                        &player,
                        PlayerCommand::Insert(catalog.by_ids(&ids)?, placement),
                    );
                }
                Command::EnqueueAlbum(id, placement) => {
                    devices.playback_intent(
                        &player,
                        PlayerCommand::Insert(catalog.album_tracks(&id)?, placement),
                    );
                }
                Command::EnqueuePlaylist(id, placement) => {
                    if let Some(server) =
                        server.clone().filter(|_| connection == Connection::Online)
                    {
                        let tx = tx.clone();
                        let epoch = account_epoch;
                        runtime.spawn(async move {
                            let playlist = server.playlist(&id).await.ok();
                            let _ = tx.send(Command::PlaylistForQueue(epoch, placement, playlist));
                        });
                    } else {
                        let cached = catalog
                            .playlist(&id)?
                            .filter(|p| !p.entry.is_empty() || p.song_count == 0);
                        enqueue_playlist(cached, placement, &devices, &player, &events)?;
                    }
                }
                Command::PlaylistForQueue(epoch, placement, playlist) => {
                    if epoch == account_epoch {
                        enqueue_playlist(playlist, placement, &devices, &player, &events)?;
                    }
                }
                Command::AlbumToPlaylist(id, target) => {
                    let ids = catalog
                        .album_tracks(&id)?
                        .iter()
                        .map(|track| track.id.clone())
                        .collect::<Vec<_>>();
                    if ids.is_empty() {
                        events.send(Event::Error(EMPTY_ALBUM_PLAYLIST_ERROR.into()))?;
                    } else {
                        tx.send(Command::Mutate(match target {
                            PlaylistTarget::New(name) => Mutation::CreatePlaylist(name, ids),
                            PlaylistTarget::Existing(id) => Mutation::AddToPlaylist(id, ids),
                        }))?;
                    }
                }
                Command::Player(command) => player.send(command),
                Command::RemotePlayback(cmd) => {
                    if !devices.send(cmd) && devices.status.remote_id().is_some() {
                        events.send(Event::Error("Remote device is unavailable".into()))?;
                    }
                }
                Command::DeviceSync(generation, event) => {
                    devices.receive(generation, event, &catalog, &player, &events)?;
                }
                Command::LanRevoke(id) => {
                    if !devices.lan(device_sync::LanAction::Revoke(id)) {
                        events.send(Event::Error("Local device sync is unavailable".into()))?;
                    }
                }
                Command::CheckForUpdates => updates.check(),
                Command::RestartToUpdate => updates.restart(&events)?,
                Command::ControlDevice(device) => devices.control(device, &catalog, &events)?,
                Command::TransferTo(id, start_playing) => {
                    if !devices.transfer_to(id, start_playing) {
                        events.send(Event::Error("Device is not available for transfer".into()))?;
                    }
                }
                Command::TransferPrepared(generation, id, ok) => {
                    devices.transfer_prepared(generation, id, ok, &catalog, &player)?;
                }
                Command::TransferExpired(generation, id) => {
                    devices.transfer_expired(generation, &id, &catalog, &player)?;
                }
                Command::WriteTags(edits) => {
                    let covers = crate::tags::wanted_covers(&edits);
                    if !covers.is_empty() {
                        let (musicbrainz, tx, events) =
                            (musicbrainz.clone(), tx.clone(), events.clone());
                        runtime.spawn(async move {
                            let mut fetched = std::collections::BTreeMap::new();
                            for release in covers {
                                match musicbrainz.front_cover(&release).await {
                                    Ok(cover) => {
                                        fetched.insert(release, cover);
                                    }
                                    Err(error) => {
                                        let _ = events.send(Event::TagsWritten(
                                            crate::tags::TagReport {
                                                job: chrono::Utc::now().timestamp_micros(),
                                                failures: vec![(
                                                    "Cover art".into(),
                                                    format!("{error:#}"),
                                                )],
                                                ..Default::default()
                                            },
                                        ));
                                        return;
                                    }
                                }
                            }
                            let edits = crate::tags::with_covers(edits, &fetched);
                            let _ = tx.send(Command::WriteTags(edits));
                        });
                    } else {
                        tag_jobs.push_back(TagJob::Write(edits));
                    }
                }
                Command::UndoTags => tag_jobs.push_back(TagJob::Undo),
                Command::DeleteAlbum(id) => {
                    let prefs: Preferences = catalog.state("preferences")?;
                    if !prefs.metadata.tag_writes_enabled() {
                        anyhow::bail!("Turn on Write tags to files in Settings → Metadata first.");
                    }
                    let Some(server) = server.clone() else {
                        anyhow::bail!("Connect to Navidrome before deleting an album.");
                    };
                    let (tx, epoch, folder) =
                        (tx.clone(), account_epoch, prefs.metadata.library_folder);
                    runtime.spawn(async move {
                        let result = server
                            .album(&id)
                            .await
                            .map_err(|_| "Couldn't load the album from Navidrome.".into())
                            .and_then(|(album, tracks)| {
                                if album.id == id
                                    && !tracks.is_empty()
                                    && album.song_count as usize == tracks.len()
                                    && tracks.iter().all(|track| track.album_id == id)
                                {
                                    Ok(tracks)
                                } else {
                                    Err("Navidrome didn't return the complete album. No files were deleted.".into())
                                }
                            });
                        let _ = tx.send(Command::AlbumDeletionLoaded(epoch, id, folder, result));
                    });
                }
                Command::AlbumDeletionLoaded(epoch, id, folder, result) => {
                    if epoch != account_epoch {
                        return Ok(());
                    }
                    let prefs: Preferences = catalog.state("preferences")?;
                    if !prefs.metadata.tag_writes_enabled()
                        || prefs.metadata.library_folder != folder
                    {
                        anyhow::bail!("Metadata settings changed. No files were deleted.");
                    }
                    if syncing || tag_job_running {
                        anyhow::bail!(
                            "Wait for the current refresh or tag edit to finish before deleting an album."
                        );
                    }
                    let tracks = result.map_err(anyhow::Error::msg)?;
                    let root = std::path::Path::new(&folder).canonicalize().map_err(|_| {
                        anyhow::anyhow!(
                            "Choose an available music folder in Settings → Metadata first."
                        )
                    })?;
                    let files = album_files(&root, &tracks)?;
                    let (removed, errors) = delete_album_files(&root, &files);
                    if removed > 0
                        && let Some(server) = server.clone()
                    {
                        rescan_after_file_change(
                            server,
                            if errors.is_empty() {
                                "Album deleted"
                            } else {
                                "Album partially deleted"
                            },
                            "refresh after Navidrome's next scan",
                            &runtime,
                            &tx,
                            &events,
                            Command::AlbumDeletionRescanned(epoch),
                        );
                    }
                    if !errors.is_empty() {
                        anyhow::bail!(
                            "Deleted {removed} of {} files. {}",
                            files.len(),
                            errors.join(" ")
                        );
                    }
                    generation += 1;
                    catalog.remove_deleted_album(&id)?;
                    events.send(Event::View(current_request, catalog.view(&current_query)?))?;
                }
                Command::AlbumDeletionRescanned(epoch) => {
                    if epoch == account_epoch {
                        tx.send(Command::Refresh)?;
                    }
                }
                Command::TagJobDone(report) => {
                    tag_job_running = false;
                    finish_tag_job(&report, server.clone(), &runtime, &tx, &events)?;
                }
                Command::FindReleases(query) => {
                    let (musicbrainz, events) = (musicbrainz.clone(), events.clone());
                    runtime.spawn(async move {
                        let result = musicbrainz
                            .search_releases(&query)
                            .await
                            .map_err(|error| format!("{error:#}"));
                        let _ = events.send(Event::ReleaseCandidates(query, result));
                    });
                }
                Command::CheckMusicFolder(folder, reply) => {
                    const SAMPLE_SIZE: usize = 5;
                    match catalog.tracks(&LibraryQuery::default(), 0, SAMPLE_SIZE) {
                        Ok(tracks) => {
                            runtime.spawn_blocking(move || {
                                let _ =
                                    reply.send(crate::tags::check_music_folder(&folder, &tracks));
                            });
                        }
                        Err(error) => {
                            let _ = reply
                                .send(crate::tags::MusicFolderCheck::Failed(format!("{error:#}")));
                        }
                    }
                }
                Command::IdentifyBySound(track) => {
                    let prefs: Preferences = catalog.state("preferences")?;
                    let key = prefs.metadata.acoustid_key.trim().to_string();
                    let file = crate::tags::resolve(
                        std::path::Path::new(&prefs.metadata.library_folder),
                        &track,
                    );
                    let (musicbrainz, events) = (musicbrainz.clone(), events.clone());
                    runtime.spawn(async move {
                        let result = async {
                            if key.is_empty() {
                                return Err("Add an AcoustID key in Settings first".to_string());
                            }
                            let file = file?;
                            let print = tokio::task::spawn_blocking(move || {
                                crate::fingerprint::fingerprint(&file)
                            })
                            .await
                            .map_err(|error| error.to_string())?
                            .map_err(|error| format!("{error:#}"))?;
                            let duration = track.duration.round().max(1.) as u32;
                            musicbrainz
                                .identify(&key, &print, duration)
                                .await
                                .map_err(|error| format!("{error:#}"))?
                                .ok_or_else(|| "AcoustID doesn't know this recording".to_string())
                        }
                        .await;
                        let _ = events.send(Event::SoundIdentified(track.id, result));
                    });
                }
                Command::LoadRelease(id) => {
                    let (musicbrainz, events) = (musicbrainz.clone(), events.clone());
                    runtime.spawn(async move {
                        let result = musicbrainz
                            .release(&id)
                            .await
                            .map(Arc::new)
                            .map_err(|error| format!("{error:#}"));
                        let _ = events.send(Event::ReleaseLoaded(id, result));
                    });
                }
                command @ (Command::Preferences(_) | Command::SaveSettings(..)) => {
                    let (prefs, confirmation) = match command {
                        Command::Preferences(prefs) => (prefs, None),
                        Command::SaveSettings(prefs, credentials, reply) => {
                            (prefs, Some((credentials, reply)))
                        }
                        _ => unreachable!(),
                    };
                    let persisted = (|| {
                        let previous: Preferences = catalog.state("preferences")?;
                        if previous.sync_server_url != prefs.sync_server_url
                            || previous.lan_port != prefs.lan_port
                        {
                            devices.rollback_transfer(&catalog, &player)?;
                        }
                        persist_preferences(&catalog, &player, prefs.clone())?;
                        karaoke_download.sync(prefs.karaoke, &paths, &runtime, &player, &events);
                        devices.configure(&paths, account.as_ref(), &prefs, &events);
                        devices.share_preferences(&previous, &prefs, &catalog)
                    })();
                    let Some((credentials, reply)) = confirmation else {
                        return persisted;
                    };
                    let saved = persisted.is_ok()
                        && match credentials {
                            SettingsCredentials::Unchanged => true,
                            SettingsCredentials::Slskd(key, username, password) => {
                                slskd = None;
                                let saved = SlskdAuth::from_fields(&key, &username, &password)
                                    .and_then(|auth| {
                                        auth.map_or(Ok(()), |auth| paths.save_slskd_auth(&auth))
                                    });
                                saved.is_ok()
                            }
                        };
                    let _ = reply.send(saved);
                }
                Command::Persist(namespace, queue) => {
                    if namespace == account.as_ref().map(Account::namespace).unwrap_or_default()
                        && !devices.preparing_transfer()
                    {
                        let playing = playback_sample.borrow().playing;
                        queue_sync.persist(
                            &catalog,
                            queue,
                            server.as_ref().filter(|_| devices.can_save_queue()),
                            playing,
                        )?;
                    }
                }
                Command::Scrobble(report) => {
                    if account.as_ref().map(Account::namespace) == Some(report.account.clone()) {
                        if report.submission {
                            catalog.queue_scrobble(&report)?;
                        } else if let Some(server) = server.clone() {
                            runtime.spawn(async move {
                                let _ = server
                                    .scrobble(&report.track_id, false, report.started_ms)
                                    .await;
                            });
                        }
                    }
                }
                Command::ScrobbleFinished(namespace, id, result) => {
                    submission_requests.remove(&(namespace.clone(), id));
                    if account.as_ref().map(Account::namespace) == Some(namespace) {
                        catalog.finish_scrobble(id, result.is_ok())?;
                        match result {
                            Ok(Some(fresh)) => {
                                if let Some(track) = catalog.refresh_play_count(&fresh)? {
                                    player.send(PlayerCommand::UpdateTrack(track.clone()));
                                    events.send(Event::TrackUpdated(track))?;
                                    if current_query.ordering.as_ref().is_some_and(|s| {
                                        s.scope == SortScope::Tracks
                                            && s.depends_on(SortField::Plays)
                                    }) || (current_query.ordering.is_none()
                                        && current_query.sort == Sort::Plays)
                                    {
                                        events.send(Event::View(
                                            current_request,
                                            catalog.view(&current_query)?,
                                        ))?;
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(message) => {
                                events.send(Event::Error(message))?;
                            }
                        }
                    }
                }
                Command::Mutate(mutation) => {
                    let Some(server) = server.clone() else {
                        tx.send(Command::MutationFailed(
                            account.as_ref().map(Account::namespace).unwrap_or_default(),
                            mutation,
                            "Connect to the server before saving changes.".into(),
                        ))?;
                        return Ok(());
                    };
                    let namespace = server.account.namespace();
                    let tx = tx.clone();
                    let playlist_edit = matches!(
                        mutation,
                        Mutation::ReorderPlaylist { .. }
                            | Mutation::AddToPlaylist(..)
                            | Mutation::RemoveFromPlaylist { .. }
                            | Mutation::DeletePlaylist(..)
                    )
                    .then(|| playlist_track_edits.clone());
                    runtime.spawn(async move {
                        // Don't let another local edit interleave a reorder's read and write.
                        let _playlist_guard = match playlist_edit {
                            Some(lock) => Some(lock.lock_owned().await),
                            None => None,
                        };
                        let result = match &mutation {
                            Mutation::Favorite(id, value) => server.star(id, *value).await,
                            Mutation::Rating(id, rating) => server.rating(id, *rating).await,
                            Mutation::AlbumFavorite(id, value) => {
                                server.album_star(id, *value).await
                            }
                            Mutation::AlbumRating(id, rating) => server.rating(id, *rating).await,
                            Mutation::CreatePlaylist(name, ids) => {
                                server.create_playlist(name, ids).await
                            }
                            Mutation::ReorderPlaylist {
                                id,
                                original,
                                reordered,
                            } => server.reorder_playlist(id, original, reordered).await,
                            Mutation::RenamePlaylist(id, name) => {
                                server.rename_playlist(id, name).await
                            }
                            Mutation::DeletePlaylist(id) => server.delete_playlist(id).await,
                            Mutation::AddToPlaylist(id, ids) => {
                                server.add_to_playlist(id, ids).await
                            }
                            Mutation::RemoveFromPlaylist {
                                id,
                                index,
                                song,
                                occurrence,
                            } => {
                                async {
                                    let playlist = server.playlist(id).await?;
                                    let index = crate::playlists::removal_index(
                                        &playlist,
                                        *index,
                                        song,
                                        *occurrence,
                                    )
                                    .ok_or_else(|| {
                                        anyhow::anyhow!(
                                            "The selected song occurrence is no longer in the playlist. \
                                             Reopen it before removing"
                                        )
                                    })?;
                                    server.remove_from_playlist(id, index).await
                                }
                                .await
                            }
                        };
                        match result {
                            Ok(()) => {
                                let _ = tx.send(Command::Updated(namespace, mutation));
                            }
                            Err(error) => {
                                let _ = tx.send(Command::MutationFailed(
                                    namespace,
                                    mutation,
                                    format!(
                                        "Change was not saved: {error:#}. Retry when connected."
                                    ),
                                ));
                            }
                        }
                    });
                }
                Command::Updated(namespace, mutation) => {
                    if account.as_ref().map(Account::namespace).unwrap_or_default() != namespace {
                        return Ok(());
                    }
                    let completed = mutation.clone();
                    if let Mutation::DeletePlaylist(id) = &mutation {
                        deleted_playlists.insert((namespace, id.clone()));
                    }
                    // Favorites match album feedback only in album views.
                    let album_scope = current_query
                        .ordering
                        .as_ref()
                        .is_some_and(|sort| sort.scope == SortScope::Albums);
                    let rating_filtered =
                        current_query.favorites && current_query.favorite_filter.min_rating > 0;
                    // Track edits are patched in place by the UI; a fresh view would
                    // reload every album panel, so send one only when the edit can
                    // change which rows appear or their order.
                    let reshapes_view = match &mutation {
                        Mutation::Favorite(..) => current_query.favorites,
                        Mutation::Rating(..) => {
                            rating_filtered
                                || current_query.ordering.as_ref().map_or(
                                    current_query.sort == Sort::Rating,
                                    |s| {
                                        s.scope == SortScope::Tracks
                                            && s.depends_on(SortField::Rating)
                                    },
                                )
                        }
                        Mutation::AlbumFavorite(..) => current_query.favorites && album_scope,
                        Mutation::AlbumRating(..) => {
                            (rating_filtered && album_scope)
                                || current_query.ordering.as_ref().map_or(
                                    current_query.sort == Sort::Rating,
                                    |sort| {
                                        sort.scope == SortScope::Albums
                                            && sort.depends_on(SortField::Rating)
                                    },
                                )
                        }
                        _ => true,
                    };
                    match mutation {
                        Mutation::Favorite(id, value) => {
                            if let Some(track) = catalog.by_ids(&[id])?.first() {
                                let mut track = (**track).clone();
                                track.starred = value.then(|| chrono::Utc::now().to_rfc3339());
                                catalog.put_tracks(std::slice::from_ref(&track), generation)?;
                                let track = Arc::new(track);
                                player.send(PlayerCommand::UpdateTrack(track.clone()));
                                events.send(Event::TrackUpdated(track))?;
                            }
                        }
                        Mutation::Rating(id, rating) => {
                            if let Some(track) = catalog.by_ids(&[id])?.first() {
                                let mut track = (**track).clone();
                                track.user_rating = Some(rating);
                                catalog.put_tracks(std::slice::from_ref(&track), generation)?;
                                let track = Arc::new(track);
                                player.send(PlayerCommand::UpdateTrack(track.clone()));
                                events.send(Event::TrackUpdated(track))?;
                            }
                        }
                        Mutation::AlbumFavorite(id, favorite) => {
                            if let Some(album) =
                                catalog.update_album_feedback(&id, Some(favorite), None)?
                            {
                                events.send(Event::AlbumUpdated(album))?;
                            }
                        }
                        Mutation::AlbumRating(id, rating) => {
                            if let Some(album) =
                                catalog.update_album_feedback(&id, None, Some(rating))?
                            {
                                events.send(Event::AlbumUpdated(album))?;
                            }
                        }
                        _ => {
                            if let Some(server) = server.clone() {
                                let tx = tx.clone();
                                let changed_id = match mutation {
                                    Mutation::ReorderPlaylist { id, .. }
                                    | Mutation::RenamePlaylist(id, _)
                                    | Mutation::AddToPlaylist(id, _) => Some(id),
                                    Mutation::RemoveFromPlaylist { id, .. } => Some(id),
                                    _ => None,
                                };
                                runtime.spawn(async move {
                                    let result = async {
                                        let playlists = server.playlists().await?;
                                        let _ = tx.send(Command::PlaylistsLoaded(
                                            server.account.namespace(),
                                            playlists,
                                        ));
                                        if let Some(id) = changed_id {
                                            let playlist = server.playlist(&id).await?;
                                            let _ = tx.send(Command::PlaylistLoaded(
                                                server.account.namespace(),
                                                playlist,
                                            ));
                                        }
                                        Ok::<_, anyhow::Error>(())
                                    }
                                    .await;
                                    if let Err(error) = result {
                                        let _ = tx.send(Command::Error(format!(
                                            "Saved, but could not refresh playlists: {error:#}"
                                        )));
                                    }
                                });
                            }
                        }
                    }
                    events.send(Event::MutationDone(completed))?;
                    if reshapes_view {
                        events.send(Event::View(current_request, catalog.view(&current_query)?))?;
                    }
                }
                Command::MutationFailed(namespace, mutation, error) => {
                    if account.as_ref().map(Account::namespace).unwrap_or_default() != namespace {
                        return Ok(());
                    }
                    if let Mutation::RemoveFromPlaylist { id, .. } = &mutation {
                        tx.send(Command::Playlist(id.clone()))?;
                    }
                    if let Mutation::Favorite(id, _) | Mutation::Rating(id, _) = &mutation
                        && let Some(track) = catalog.by_ids(std::slice::from_ref(id))?.first()
                    {
                        player.send(PlayerCommand::UpdateTrack(track.clone()));
                        events.send(Event::TrackUpdated(track.clone()))?;
                    }
                    if let Some(id) = mutation.album_feedback_id()
                        && let Some(album) = catalog.album(id)?
                    {
                        events.send(Event::AlbumUpdated(album))?;
                    }
                    events.send(Event::MutationFailed(mutation, error))?;
                }
                Command::SyncFailed(failed, error) => {
                    failed_generations.insert(failed);
                    if failed == generation {
                        set_syncing(&mut syncing, false, &events);
                        events.send(Event::Error(error))?;
                        let _ = tx.send(Command::CheckConnection(true));
                    }
                }
                Command::SaveWindow(frame) => paths.save_window_frame(&frame)?,
                Command::TestSavedConnection(id) => {
                    if account.is_some() {
                        saved_connection_tests.push(id);
                        if checking.is_none() {
                            tx.send(Command::CheckConnection(true))?;
                        }
                    } else {
                        events.send(Event::SavedConnectionTested(
                            id,
                            Err("No server is saved.".into()),
                        ))?;
                    }
                }
                Command::CheckConnection(now) => {
                    if checking.is_none()
                        && (now || last_check.elapsed() >= connection.check_interval())
                    {
                        if let Some(server) = server.clone() {
                            next_check_id += 1;
                            let id = next_check_id;
                            checking = Some(id);
                            last_check = Instant::now();
                            let tx = tx.clone();
                            runtime.spawn(async move {
                                let result =
                                    server.ping().await.map_err(|error| format!("{error:#}"));
                                let _ = tx.send(Command::ConnectionChecked(id, result));
                            });
                        } else if let Some(account) = account.clone()
                            && (matches!(connection, Connection::Offline(_))
                                || !saved_connection_tests.is_empty())
                        {
                            // The first connection failed; connecting again also starts a sync.
                            last_check = Instant::now();
                            next_check_id += 1;
                            if reconnect(account, next_check_id, &paths, &runtime, &tx, &events) {
                                checking = Some(next_check_id);
                            } else {
                                set_connection(&mut connection, Connection::None, &events);
                                for id in saved_connection_tests.drain(..) {
                                    events.send(Event::SavedConnectionTested(
                                        id,
                                        Err(SIGN_IN_NOTICE.into()),
                                    ))?;
                                }
                            }
                        }
                    }
                }
                Command::ConnectionChecked(id, result) => {
                    if checking == Some(id) {
                        checking = None;
                        last_check = Instant::now();
                        let reconnected =
                            matches!(connection, Connection::Offline(_)) && result.is_ok();
                        if reconnected {
                            artwork_queue.retry_failed(artwork_clock.now());
                            events.send(Event::ArtworkRetrying)?;
                            if !syncing && let Some(server) = server.clone() {
                                set_syncing(&mut syncing, true, &events);
                                generation = chrono::Utc::now().timestamp_micros();
                                native_renewal.start(&server, &paths, &runtime, &tx);
                                begin_sync(
                                    server,
                                    tx.clone(),
                                    events.clone(),
                                    &runtime,
                                    generation,
                                );
                            }
                        }
                        let next = match &result {
                            Ok(()) => Connection::Online,
                            Err(reason) => Connection::Offline(reason.clone()),
                        };
                        set_connection(&mut connection, next, &events);
                        for id in saved_connection_tests.drain(..) {
                            events.send(Event::SavedConnectionTested(id, result.clone()))?;
                        }
                    }
                }
                Command::Error(error) => {
                    events.send(Event::Error(error))?;
                }
                Command::Shutdown(_) => unreachable!(),
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = events.send(if manual_sign_in {
                Event::SignInFailed(format!("{error:#}"))
            } else {
                Event::Error(format!("{error:#}"))
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discography::ReleaseGroup;

    fn job(release: &str, state: JobState) -> DownloadJob {
        DownloadJob {
            artist: cache_key("ONE OK ROCK", "artist-id"),
            release: release.into(),
            state,
            ..Default::default()
        }
    }

    #[test]
    fn failed_downloads_the_library_now_holds_are_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let mut catalog = Catalog::open(&dir.path().join("library.sqlite")).unwrap();
        let key = cache_key("ONE OK ROCK", "artist-id");
        let group = |id: &str, title: &str| ReleaseGroup {
            id: id.into(),
            title: title.into(),
            primary: "Album".into(),
            date: "2010-01-01".into(),
            official: true,
            ..Default::default()
        };
        catalog
            .set_state(
                &format!("discography:v1:{key}"),
                &Discography {
                    artist: "artist-id".into(),
                    groups: vec![
                        group("owned-failed", "Skyfall"),
                        group("missing-failed", "Luxury Disease"),
                        group("owned-active", "Eye of the Storm"),
                    ],
                    fetched_ms: 1,
                    ..Default::default()
                },
            )
            .unwrap();
        // Most files of each owned release reached the library.
        let album = |name: &str| Album {
            id: name.into(),
            name: name.into(),
            artist: "ONE OK ROCK".into(),
            artist_id: "artist-id".into(),
            ..Default::default()
        };
        catalog
            .put_albums(&[album("Skyfall"), album("Eye of the Storm")], 1)
            .unwrap();
        catalog
            .set_state(
                DOWNLOADS,
                &vec![
                    job("owned-failed", JobState::Failed),
                    job("missing-failed", JobState::Failed),
                    job("owned-active", JobState::Active),
                ],
            )
            .unwrap();
        let (events, received) = flume::unbounded();
        publish_discography(&catalog, &events, "one ok rock", "artist-id", false).unwrap();
        let kept: Vec<DownloadJob> = catalog.state(DOWNLOADS).unwrap();
        let kept: Vec<_> = kept.iter().map(|job| job.release.as_str()).collect();
        // A failed release still absent stays to pick another folder; a running one stays.
        assert_eq!(kept, ["missing-failed", "owned-active"]);
        assert!(
            received
                .try_iter()
                .any(|event| matches!(event, Event::Downloads(jobs) if jobs.len() == 2))
        );
    }
}
