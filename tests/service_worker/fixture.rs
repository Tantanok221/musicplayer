use axum::{
    Json, Router,
    extract::{Path, Query, RawQuery, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::{Value, json};
use sonora::{
    catalog::{Catalog, LibraryView},
    model::{Album, LibraryQuery, Playlist, Track},
    musicbrainz::MusicBrainz,
    platform::{Account, Paths, ServerCredentials},
    service::{Command, Event, Mutation, test_support::Worker},
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub const WAIT: Duration = Duration::from_secs(5);

pub struct Native {
    pub renewal_gate: Option<flume::Receiver<()>>,
    renewals: usize,
    pub login_gate: Option<flume::Receiver<()>>,
    pub rules: Option<Value>,
    pub reject_token: bool,
    pub refresh: Option<String>,
    pub failure: Option<StatusCode>,
    pub redirect: Option<String>,
    token: String,
    logins: usize,
    requests: Vec<(Method, String, Value)>,
}

impl Default for Native {
    fn default() -> Self {
        Self {
            renewal_gate: None,
            renewals: 0,
            login_gate: None,
            rules: Some(json!({"all":[{"is":{"genre":"Jazz"}}],"sort":"random"})),
            reject_token: false,
            refresh: None,
            failure: None,
            redirect: None,
            token: "native-initial".into(),
            logins: 0,
            requests: vec![],
        }
    }
}

async fn native(
    State(state): State<ServerState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let renewal = uri.path() == "/api/keepalive/session";
    if renewal {
        let gate = {
            let mut data = state.data.lock().unwrap();
            data.library.native.renewals += 1;
            data.library.native.renewal_gate.clone()
        };
        if let Some(gate) = gate {
            let _ = gate.recv_async().await;
        }
    }
    if uri.path() == "/auth/login" {
        let gate = state.data.lock().unwrap().library.native.login_gate.clone();
        if let Some(gate) = gate {
            let _ = gate.recv_async().await;
        }
    }
    let mut data = state.data.lock().unwrap();
    let body: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    let native = &mut data.library.native;
    if uri.path() == "/auth/login" {
        native.logins += 1;
        if method != Method::POST
            || body != json!({"username":"fixture","password":"native-password"})
        {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        native.reject_token = false;
        return Json(json!({"token":native.token})).into_response();
    }
    if !renewal {
        native
            .requests
            .push((method.clone(), uri.path().into(), body.clone()));
    }
    if native.reject_token
        || headers
            .get("x-nd-authorization")
            .and_then(|v| v.to_str().ok())
            != Some(format!("Bearer {}", native.token).as_str())
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if let Some(status) = native.failure {
        return (status, "untrusted server text must not reach the user").into_response();
    }
    if let Some(location) = &native.redirect {
        return (StatusCode::FOUND, [("location", location.as_str())]).into_response();
    }
    let refresh = native.refresh.take();
    if let Some(token) = &refresh {
        native.token = token.clone();
    }
    let id = uri.path().strip_prefix("/api/playlist/").unwrap_or("smart");
    let mut response = match method {
        Method::GET if renewal => Json(json!({"response":"ok","id":"keepalive"})).into_response(),
        Method::GET => {
            Json(json!({"id":id,"name":"Smart","ownerId":"fixture","rules":native.rules}))
                .into_response()
        }
        Method::POST | Method::PUT => {
            let valid = if uri.path() == "/api/playlist" {
                method == Method::POST && body.get("public") == Some(&json!(false))
            } else {
                method == Method::PUT
                    && body.get("public").is_none()
                    && body.get("comment").is_none()
            };
            if !valid || !body["name"].is_string() || !body["rules"].is_object() {
                data.unexpected.push("invalid native playlist body");
                return StatusCode::BAD_REQUEST.into_response();
            }
            data.library.native.rules = Some(body["rules"].clone());
            let track = data.library.tracks[0].clone();
            data.library.playlists = vec![Playlist {
                id: id.into(),
                name: body["name"].as_str().unwrap().into(),
                owner: "fixture".into(),
                readonly: true,
                valid_until: Some("2999-01-01T00:00:00Z".into()),
                song_count: 1,
                entry: vec![Arc::new(track)].into(),
                ..Playlist::default()
            }];
            Json(json!({"id":id})).into_response()
        }
        _ => {
            data.unexpected.push("invalid native playlist method");
            StatusCode::METHOD_NOT_ALLOWED.into_response()
        }
    };
    if let Some(token) = refresh {
        response
            .headers_mut()
            .insert("x-nd-authorization", token.parse().unwrap());
    }
    response
}

async fn slskd_download(
    State(state): State<ServerState>,
    Path(endpoint): Path<String>,
    method: Method,
    Json(body): Json<Value>,
) -> Response {
    if method == Method::POST
        && endpoint == "users/fixture-peer/directory"
        && body == json!({"directory":"Fixture Album"})
    {
        state.record(Request::new("slskd/directory", &[]));
        return Json(json!([])).into_response();
    }
    if method == Method::POST
        && endpoint == "transfers/downloads/batches"
        && body
            == json!({"username":"fixture-peer","files":[{"filename":"Fixture Album\\song.flac","size":100}]})
    {
        let hold = state.data.lock().unwrap().library.hold_endpoint == Some("slskd/enqueue");
        state.record(Request::new("slskd/enqueue", &[]));
        if hold {
            let _ = state.held_gate.recv_async().await;
        }
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    state
        .data
        .lock()
        .unwrap()
        .unexpected
        .push("unexpected slskd request");
    StatusCode::BAD_REQUEST.into_response()
}

async fn slskd_application(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    state.record(Request::new("slskd/application", &[]));
    if headers.get("X-API-Key").and_then(|key| key.to_str().ok()) != Some("synthetic-slskd-key") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({"version":{"current":"0.26.2"},"server":{"state":"Connected"}})).into_response()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub endpoint: String,
    pub params: BTreeMap<String, String>,
    song_ids: Vec<String>,
}

impl Request {
    pub fn new(endpoint: &str, params: &[(&str, &str)]) -> Self {
        Self {
            endpoint: endpoint.into(),
            params: params
                .iter()
                .filter(|(key, _)| !is_song_id(key))
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            song_ids: params
                .iter()
                .filter(|(key, _)| is_song_id(key))
                .map(|(_, value)| value.to_string())
                .collect(),
        }
    }
}

/// Repeated parameters listing songs in order: playlist contents or additions.
fn is_song_id(key: &str) -> bool {
    matches!(key, "songId" | "songIdToAdd" | "queueId")
}

pub struct Library {
    pub server_type: &'static str,
    pub native: Native,
    pub tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub playlists: Vec<Playlist>,
    pub device_playlists: Option<Vec<Playlist>>,
    pub fail_song_offset: Option<usize>,
    pub sync_response: Option<(&'static str, Value)>,
    pub playlists_response: Option<Value>,
    pub playlist_response: Option<Value>,
    pub scan_status_responses: VecDeque<Value>,
    pub fail_playlist: bool,
    pub scanning: bool,
    pub hold_metadata: bool,
    pub offline: bool,
    pub hold_sync: bool,
    pub hold_scrobble: bool,
    pub hold_endpoint: Option<&'static str>,
    pub fail_artwork: bool,
    pub fail_enrichment: bool,
    /// How many MusicBrainz searches and discography pages answer 503 "busy"
    /// before the next succeeds.
    pub musicbrainz_busy: usize,
    /// Wikidata's other spellings for artist names; others are unknown.
    pub wikidata_names: Vec<(&'static str, Vec<&'static str>)>,
    /// VocaDB's other spellings for artist names; others are unknown.
    pub vocadb_names: Vec<(&'static str, Vec<&'static str>)>,
    /// How many VocaDB lookups answer 503 before the next succeeds.
    pub vocadb_busy: usize,
    /// The `structuredLyrics` versions getLyricsBySongId answers with.
    pub structured_lyrics: Value,
    /// The text getLyrics answers with for any artist and title.
    pub plain_lyrics: &'static str,
    pub releases: Vec<(&'static str, &'static str, &'static str)>,
    pub artist_mbid: &'static str,
    pub prolific: bool,
    /// Whether the account may start a scan, as Navidrome administrators can.
    pub scan_admin: bool,
    pub indexed_play_queue: Option<Value>,
    /// Advertise the OpenSubsonic `sonicSimilarity` extension, as Navidrome does
    /// with a similarity plugin such as AudioMuse-AI.
    pub sonic_similarity: bool,
    /// Song or artist ID, and the song IDs the server finds similar to it.
    pub similar: Vec<(&'static str, Vec<&'static str>)>,
}

impl Default for Library {
    fn default() -> Self {
        Self {
            server_type: "Navidrome",
            indexed_play_queue: None,
            sonic_similarity: false,
            similar: vec![],
            native: Native::default(),
            tracks: vec![song("song", "album"), song("other-song", "other-album")],
            albums: vec![album("album"), album("other-album")],
            playlists: vec![],
            device_playlists: None,
            fail_song_offset: None,
            sync_response: None,
            playlists_response: None,
            playlist_response: None,
            scan_status_responses: VecDeque::new(),
            fail_playlist: false,
            scanning: false,
            hold_metadata: false,
            offline: false,
            hold_sync: false,
            hold_scrobble: false,
            hold_endpoint: None,
            fail_artwork: false,
            fail_enrichment: false,
            musicbrainz_busy: 0,
            wikidata_names: vec![],
            vocadb_names: vec![],
            vocadb_busy: 0,
            structured_lyrics: json!([]),
            plain_lyrics: "",
            releases: vec![("missing-release", "Missing Release", "2020-01-01")],
            artist_mbid: "mb-artist",
            prolific: false,
            scan_admin: false,
        }
    }
}

impl Library {
    fn entries(&self, ids: &[String]) -> Vec<Arc<Track>> {
        ids.iter()
            .map(|id| Arc::new(self.tracks.iter().find(|t| &t.id == id).unwrap().clone()))
            .collect()
    }
}

fn set_entries(playlist: &mut Playlist, entries: Vec<Arc<Track>>) {
    playlist.song_count = entries.len() as u32;
    playlist.duration = entries.iter().map(|track| track.duration).sum();
    playlist.entry = entries.into();
}

pub fn song(id: &str, album_id: &str) -> Track {
    Track {
        id: id.into(),
        title: format!("Song {id}"),
        album_id: album_id.into(),
        album: format!("Release {album_id}"),
        artist: "Fixture Artist".into(),
        artist_id: "artist".into(),
        album_artist: "Fixture Artist".into(),
        user_rating: Some(1),
        ..Default::default()
    }
}

/// The default library with "album" spread over two discs, stored out of
/// play order; the album plays as `ALBUM_ORDER`.
pub fn multi_disc_library() -> Library {
    let track = |id: &str, disc, number| Track {
        disc_number: Some(disc),
        track: Some(number),
        ..song(id, "album")
    };
    Library {
        tracks: vec![
            track("disc-two", 2, 1),
            track("song", 1, 2),
            song("other-song", "other-album"),
            track("opener", 1, 1),
        ],
        ..Default::default()
    }
}

pub const ALBUM_ORDER: [&str; 3] = ["opener", "song", "disc-two"];

pub fn album(id: &str) -> Album {
    Album {
        id: id.into(),
        name: format!("Release {id}"),
        artist: "Fixture Artist".into(),
        artist_id: "artist".into(),
        user_rating: Some(2),
        ..Default::default()
    }
}

struct StateData {
    library: Library,
    requests: Vec<Request>,
    expected_mutations: VecDeque<(Request, bool)>,
    unexpected: Vec<&'static str>,
    device_reads: usize,
    device_creates: usize,
}

#[derive(Clone)]
struct ServerState {
    data: Arc<Mutex<StateData>>,
    received: flume::Sender<Request>,
    metadata_gate: flume::Receiver<()>,
    sync_gate: flume::Receiver<()>,
    scrobble_gate: flume::Receiver<()>,
    held_gate: flume::Receiver<()>,
    device_bootstrap: Arc<tokio::sync::Barrier>,
}

impl ServerState {
    fn record(&self, request: Request) {
        self.data.lock().unwrap().requests.push(request.clone());
        let _ = self.received.send(request);
    }

    fn unexpected(&self, reason: &'static str) -> Response {
        self.data.lock().unwrap().unexpected.push(reason);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Unexpected fixture request",
        )
            .into_response()
    }
}

fn envelope(body: Value) -> Response {
    Json(json!({"subsonic-response":body})).into_response()
}

async fn device_playlist_request(state: &ServerState, endpoint: &str, body: &[u8]) -> Response {
    let form: BTreeMap<_, _> = url::form_urlencoded::parse(body).into_owned().collect();
    let (snapshot, parallel_bootstrap) = {
        let mut data = state.data.lock().unwrap();
        if data.library.offline {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        if data.library.device_playlists.is_none() {
            return StatusCode::NOT_IMPLEMENTED.into_response();
        }
        match endpoint {
            "getPlaylists.view" if form.is_empty() => {
                data.device_reads += 1;
                (
                    json!({"status":"ok","playlists":{"playlist":data.library.device_playlists}}),
                    data.device_reads <= 2,
                )
            }
            "createPlaylist.view"
                if form
                    .get("name")
                    .is_some_and(|name| name == "Sonora devices (sync keys — do not edit)") =>
            {
                data.device_creates += 1;
                let playlist = Playlist {
                    id: format!("device-list-{}", data.device_creates),
                    name: form["name"].clone(),
                    owner: "fixture".into(),
                    public: true,
                    ..Default::default()
                };
                data.library
                    .device_playlists
                    .as_mut()
                    .unwrap()
                    .push(playlist.clone());
                (json!({"status":"ok","playlist":playlist}), false)
            }
            "updatePlaylist.view" if form.get("public").is_some_and(|value| value == "false") => {
                let Some(playlist) = data
                    .library
                    .device_playlists
                    .as_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|playlist| Some(&playlist.id) == form.get("playlistId"))
                else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                playlist.comment = form["comment"].clone();
                playlist.name = form["name"].clone();
                playlist.public = false;
                (json!({"status":"ok"}), false)
            }
            "deletePlaylist.view" => {
                data.library
                    .device_playlists
                    .as_mut()
                    .unwrap()
                    .retain(|playlist| Some(&playlist.id) != form.get("id"));
                (json!({"status":"ok"}), false)
            }
            _ => {
                data.unexpected.push("unexpected device playlist request");
                return StatusCode::BAD_REQUEST.into_response();
            }
        }
    };
    if parallel_bootstrap {
        state.device_bootstrap.wait().await;
    }
    envelope(snapshot)
}

async fn navidrome(
    State(state): State<ServerState>,
    Path(endpoint): Path<String>,
    method: Method,
    RawQuery(raw_query): RawQuery,
    body: axum::body::Bytes,
) -> Response {
    let mut query = BTreeMap::new();
    let mut song_ids = Vec::new();
    for (key, value) in url::form_urlencoded::parse(raw_query.as_deref().unwrap_or("").as_bytes()) {
        if matches!(
            (endpoint.as_str(), &*key),
            ("createPlaylist.view", "songId")
                | ("updatePlaylist.view", "songIdToAdd")
                | ("savePlayQueueByIndex.view" | "savePlayQueue.view", "id")
        ) {
            song_ids.push(value.into_owned());
        } else if query.insert(key.into_owned(), value.into_owned()).is_some() {
            return state.unexpected("repeated parameter");
        }
    }
    let authenticated = query.remove("u").as_deref() == Some("fixture")
        && query.remove("t").is_some_and(|token| token.len() == 32)
        && query.remove("s").is_some_and(|salt| !salt.is_empty())
        && query.remove("v").as_deref() == Some("1.16.1")
        && query.remove("c").as_deref() == Some("Sonora")
        && query.remove("f").as_deref() == Some("json");
    if authenticated && method == Method::POST && query.is_empty() {
        return device_playlist_request(&state, &endpoint, &body).await;
    }
    if !authenticated || method != Method::GET || query.contains_key("p") {
        return state.unexpected("invalid method or authentication");
    }
    if !matches!(
        endpoint.as_str(),
        "ping.view"
            | "getOpenSubsonicExtensions.view"
            | "getPlayQueueByIndex.view"
            | "savePlayQueueByIndex.view"
            | "savePlayQueue.view"
            | "getScanStatus.view"
            | "startScan.view"
            | "getPlaylists.view"
            | "getAlbum.view"
            | "getPlaylist.view"
            | "createPlaylist.view"
            | "updatePlaylist.view"
            | "deletePlaylist.view"
            | "search3.view"
            | "star.view"
            | "unstar.view"
            | "setRating.view"
            | "getArtist.view"
            | "getTopSongs.view"
            | "getArtistInfo2.view"
            | "getLyricsBySongId.view"
            | "getSimilarSongs.view"
            | "getSimilarSongs2.view"
            | "getSonicSimilarTracks.view"
            | "scrobble.view"
            | "getSong.view"
            | "getCoverArt.view"
            | "getLyrics.view"
    ) || query.keys().any(|key| {
        !matches!(
            key.as_str(),
            "query"
                | "artistCount"
                | "albumCount"
                | "songCount"
                | "songOffset"
                | "albumOffset"
                | "id"
                | "albumId"
                | "rating"
                | "artist"
                | "title"
                | "name"
                | "count"
                | "submission"
                | "time"
                | "size"
                | "includeNotPresent"
                | "playlistId"
                | "songIndexToRemove"
                | "currentIndex"
                | "current"
                | "position"
        )
    }) {
        return state.unexpected("unknown endpoint or parameter");
    }
    let request = Request {
        endpoint: endpoint.clone(),
        params: query.clone(),
        song_ids,
    };
    // Decided before the request is recorded: a test that saw it can change
    // these flags without racing this request.
    let (offline, hold_sync, hold_scrobble, fail_artwork, hold_endpoint) = {
        let data = state.data.lock().unwrap();
        (
            data.library.offline,
            data.library.hold_sync,
            data.library.hold_scrobble,
            data.library.fail_artwork,
            data.library.hold_endpoint == Some(endpoint.as_str()),
        )
    };
    state.record(request.clone());
    if offline {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if hold_endpoint {
        let _ = state.held_gate.recv_async().await;
    }
    if endpoint == "getScanStatus.view" && hold_sync {
        let _ = state.sync_gate.recv_async().await;
    }
    if endpoint == "scrobble.view" {
        let succeeds = {
            let mut data = state.data.lock().unwrap();
            match data.expected_mutations.pop_front() {
                Some((expected, succeeds)) if expected == request => succeeds,
                _ => {
                    data.unexpected.push("unexpected scrobble");
                    false
                }
            }
        };
        if hold_scrobble {
            let _ = state.scrobble_gate.recv_async().await;
        }
        return envelope(if succeeds {
            json!({"status":"ok"})
        } else {
            json!({"status":"failed","error":{"code":70,"message":"Fixture scrobble rejected"}})
        });
    }
    if endpoint == "getCoverArt.view" {
        if query != Request::new("", &[("id", "cover"), ("size", "512")]).params {
            return state.unexpected("invalid cover request");
        }
        if fail_artwork {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let image = image::RgbaImage::from_pixel(32, 32, image::Rgba([120, 40, 80, 255]));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        return bytes.into_inner().into_response();
    }
    let mut data = state.data.lock().unwrap();
    let body = match endpoint.as_str() {
        "ping.view" if query.is_empty() => {
            json!({"status":"ok","type":data.library.server_type,"serverVersion":"fixture"})
        }
        "getOpenSubsonicExtensions.view" if query.is_empty() => {
            let mut extensions = vec![];
            if data.library.indexed_play_queue.is_some() {
                extensions.push(json!({"name":"indexBasedQueue", "versions":[1]}));
            }
            if data.library.sonic_similarity {
                extensions.push(json!({"name":"sonicSimilarity", "versions":[1]}));
            }
            json!({"status":"ok","openSubsonicExtensions":extensions})
        }
        // Navidrome registers these routes only with a similarity plugin; without one they 404.
        "getSonicSimilarTracks.view" if !data.library.sonic_similarity => {
            return StatusCode::NOT_FOUND.into_response();
        }
        "getSimilarSongs.view" | "getSimilarSongs2.view" | "getSonicSimilarTracks.view"
            if query.len() == 2 && query.contains_key("id") && query.contains_key("count") =>
        {
            if data.library.fail_enrichment {
                json!({"status":"failed","error":{"code":70,"message":"Fixture similarity failed"}})
            } else {
                let count = query["count"].parse::<usize>().unwrap();
                let songs = data
                    .library
                    .similar
                    .iter()
                    .find(|(id, _)| *id == query["id"])
                    .map(|(_, ids)| ids.clone())
                    .unwrap_or_default()
                    .into_iter()
                    .take(count)
                    .map(|id| {
                        data.library
                            .tracks
                            .iter()
                            .find(|t| t.id == id)
                            .unwrap()
                            .clone()
                    })
                    .collect::<Vec<_>>();
                match endpoint.as_str() {
                    "getSonicSimilarTracks.view" => json!({
                        "status":"ok",
                        "sonicMatch": songs
                            .iter()
                            .map(|song| json!({"entry": song, "similarity": 0.9}))
                            .collect::<Vec<_>>(),
                    }),
                    "getSimilarSongs.view" => {
                        json!({"status":"ok","similarSongs":{"song":songs}})
                    }
                    _ => json!({"status":"ok","similarSongs2":{"song":songs}}),
                }
            }
        }
        "getPlayQueueByIndex.view" if query.is_empty() => {
            json!({"status":"ok","playQueueByIndex":data.library.indexed_play_queue})
        }
        "savePlayQueueByIndex.view" | "savePlayQueue.view" if query.contains_key("position") => {
            json!({"status":"ok"})
        }
        "getScanStatus.view" if query.is_empty() => data
            .library
            .scan_status_responses
            .pop_front()
            .unwrap_or_else(
                || json!({"status":"ok","scanStatus":{"scanning":data.library.scanning}}),
            ),
        "startScan.view" if query.is_empty() && data.library.scan_admin => {
            json!({"status":"ok","scanStatus":{"scanning":false}})
        }
        "startScan.view" if query.is_empty() => {
            json!({"status":"failed","error":{"code":50,"message":"Not an administrator"}})
        }
        "getAlbum.view" if query.len() == 1 && query.contains_key("id") => {
            let id = &query["id"];
            match data.library.albums.iter().find(|album| &album.id == id) {
                Some(album) => {
                    let mut album = serde_json::to_value(album).unwrap();
                    let songs = data
                        .library
                        .tracks
                        .iter()
                        .filter(|track| &track.album_id == id)
                        .collect::<Vec<_>>();
                    album["songCount"] = json!(songs.len());
                    album["song"] = json!(songs);
                    json!({"status":"ok","album":album})
                }
                None => json!({"status":"failed","error":{"code":70,"message":"Album not found"}}),
            }
        }
        "getPlaylists.view" if query.is_empty() => {
            let mut playlists = data.library.playlists.clone();
            playlists.extend(data.library.device_playlists.iter().flatten().cloned());
            data.library
                .playlists_response
                .clone()
                .unwrap_or_else(|| json!({"status":"ok","playlists":{"playlist":playlists}}))
        }
        "getPlaylist.view" if data.library.fail_playlist => {
            json!({"status":"failed","error":{"code":70,"message":"Fixture playlist unavailable"}})
        }
        "getPlaylist.view" if let Some(response) = &data.library.playlist_response => {
            response.clone()
        }
        "getPlaylist.view" => {
            let playlist = data
                .library
                .playlists
                .iter()
                .find(|playlist| Some(&playlist.id) == query.get("id"));
            json!({"status":"ok","playlist":playlist})
        }
        "createPlaylist.view" => match data.expected_mutations.pop_front() {
            Some((expected, succeeds)) if request == expected => {
                if succeeds {
                    let entries = data.library.entries(&request.song_ids);
                    let playlist = match query.get("name") {
                        Some(name) => {
                            let id = format!("created-{}", data.library.playlists.len());
                            data.library.playlists.push(Playlist {
                                id,
                                name: name.clone(),
                                owner: "fixture".into(),
                                ..Default::default()
                            });
                            data.library.playlists.last_mut().unwrap()
                        }
                        None => data
                            .library
                            .playlists
                            .iter_mut()
                            .find(|playlist| Some(&playlist.id) == query.get("playlistId"))
                            .unwrap(),
                    };
                    set_entries(playlist, entries);
                    json!({"status":"ok","playlist":playlist})
                } else {
                    json!({"status":"failed","error":{"code":70,"message":"Fixture reorder rejected"}})
                }
            }
            _ => {
                data.unexpected
                    .push("unexpected playlist replacement or song order");
                json!({"status":"failed","error":{"code":70,"message":"Unexpected mutation"}})
            }
        },
        "updatePlaylist.view" => match data.expected_mutations.pop_front() {
            Some((expected, succeeds)) if request == expected => {
                if succeeds {
                    let added = data.library.entries(&request.song_ids);
                    let playlist = data
                        .library
                        .playlists
                        .iter_mut()
                        .find(|playlist| Some(&playlist.id) == query.get("playlistId"))
                        .unwrap();
                    let mut entries = playlist.entry.to_vec();
                    if let Some(index) = query.get("songIndexToRemove") {
                        entries.remove(index.parse().unwrap());
                    }
                    entries.extend(added);
                    set_entries(playlist, entries);
                    json!({"status":"ok"})
                } else {
                    json!({"status":"failed","error":{"code":70,"message":"Fixture removal rejected"}})
                }
            }
            _ => {
                data.unexpected
                    .push("unexpected playlist mutation or parameters");
                json!({"status":"failed","error":{"code":70,"message":"Unexpected mutation"}})
            }
        },
        "getArtist.view" if query == BTreeMap::from([("id".into(), "artist".into())]) => {
            json!({"status":"ok","artist":{"id":"artist","name":"Fixture Artist","musicBrainzId":data.library.artist_mbid}})
        }
        "getArtistInfo2.view"
            if query
                == Request::new(
                    "",
                    &[
                        ("id", "artist"),
                        ("count", "12"),
                        ("includeNotPresent", "true"),
                    ],
                )
                .params =>
        {
            if data.library.fail_enrichment {
                json!({"status":"failed", "error":{"code":70,"message":"Fixture enrichment failed"}})
            } else {
                json!({"status":"ok", "artistInfo2":{"biography":"Fixture biography"}})
            }
        }
        "getTopSongs.view"
            if query
                == Request::new("", &[("artist", "Fixture Artist"), ("count", "50")]).params =>
        {
            if data.library.fail_enrichment {
                json!({"status":"failed", "error":{"code":70,"message":"Fixture enrichment failed"}})
            } else {
                json!({"status":"ok","topSongs":{"song":[]}})
            }
        }
        // A profile lookup by name for an artist the server does not have.
        "search3.view"
            if query
                == Request::new(
                    "",
                    &[
                        ("query", "Fixture Artist"),
                        ("artistCount", "500"),
                        ("albumCount", "0"),
                        ("songCount", "0"),
                    ],
                )
                .params =>
        {
            json!({"status":"ok","searchResult3":{"artist":[]}})
        }
        "search3.view" => {
            let (kind, offset_key) = if query.get("songCount").map(String::as_str) == Some("500") {
                ("song", "songOffset")
            } else {
                ("album", "albumOffset")
            };
            let offset = query
                .get(offset_key)
                .and_then(|value| value.parse::<usize>().ok());
            let expected = BTreeMap::from([
                ("query".into(), "".into()),
                ("artistCount".into(), "0".into()),
                (
                    "albumCount".into(),
                    if kind == "album" { "500" } else { "0" }.into(),
                ),
                (
                    "songCount".into(),
                    if kind == "song" { "500" } else { "0" }.into(),
                ),
                (offset_key.into(), offset.unwrap_or(0).to_string()),
            ]);
            if offset.is_none() || query != expected {
                data.unexpected.push("invalid sync page parameters");
                return envelope(
                    json!({"status":"failed","error":{"code":70,"message":"Unexpected page"}}),
                );
            }
            let offset = offset.unwrap();
            if kind == "song" && data.library.fail_song_offset == Some(offset) {
                json!({"status":"failed","error":{"code":70,"message":"Fixture later page failed"}})
            } else if let Some((field, response)) = &data.library.sync_response
                && kind == *field
            {
                response.clone()
            } else {
                let items = if kind == "song" {
                    serde_json::to_value(
                        data.library
                            .tracks
                            .iter()
                            .skip(offset)
                            .take(500)
                            .collect::<Vec<_>>(),
                    )
                    .unwrap()
                } else {
                    serde_json::to_value(
                        data.library
                            .albums
                            .iter()
                            .skip(offset)
                            .take(500)
                            .collect::<Vec<_>>(),
                    )
                    .unwrap()
                };
                json!({"status":"ok","searchResult3":{kind:items}})
            }
        }
        "getLyricsBySongId.view" if query.keys().eq(["id"]) => {
            json!({"status":"ok","lyricsList":{"structuredLyrics":data.library.structured_lyrics}})
        }
        "getLyrics.view" if query.keys().eq(["artist", "title"]) => {
            json!({"status":"ok","lyrics":{"value":data.library.plain_lyrics}})
        }
        "getSong.view" if query == Request::new("", &[("id", "song")]).params => {
            json!({"status":"ok", "song":data.library.tracks[0]})
        }
        "deletePlaylist.view" => match data.expected_mutations.pop_front() {
            Some((expected, true)) if request == expected => {
                data.library
                    .playlists
                    .retain(|playlist| Some(&playlist.id) != query.get("id"));
                json!({"status":"ok"})
            }
            _ => {
                data.unexpected.push("unexpected playlist deletion");
                json!({"status":"failed","error":{"code":70,"message":"Unexpected deletion"}})
            }
        },
        "star.view" | "unstar.view" | "setRating.view" => {
            match data.expected_mutations.pop_front() {
                Some((expected, succeeds)) if request == expected => {
                    if succeeds {
                        json!({"status":"ok"})
                    } else {
                        json!({"status":"failed","error":{"code":70,"message":"Fixture feedback rejected"}})
                    }
                }
                _ => {
                    data.unexpected.push("unexpected mutation or parameters");
                    json!({"status":"failed","error":{"code":70,"message":"Unexpected mutation"}})
                }
            }
        }
        _ => {
            data.unexpected.push("unexpected parameters");
            json!({"status":"failed","error":{"code":70,"message":"Unexpected parameters"}})
        }
    };
    envelope(body)
}

async fn acoustid(
    State(state): State<ServerState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let fingerprinted = !query.get("fingerprint").is_none_or(String::is_empty);
    state.record(Request::new(
        "acoustid",
        &[
            ("duration", query.get("duration").map_or("", String::as_str)),
            ("fingerprinted", if fingerprinted { "yes" } else { "no" }),
        ],
    ));
    if query.get("client").map(String::as_str) != Some("fixture-key") {
        return Json(json!({"status":"error","error":{"code":4,"message":"invalid API key"}}))
            .into_response();
    }
    Json(json!({"status":"ok","results":[
        {"id":"low","score":0.4,"recordings":[{"id":"r-low"}]},
        {"id":"best","score":0.97,"recordings":[{"id":"r1"}]}
    ]}))
    .into_response()
}

async fn cover_art(State(state): State<ServerState>, Path(path): Path<String>) -> Response {
    state.record(Request::new("coverart", &[("path", &path)]));
    if path == "release/ok-computer/front-500" {
        return ([("content-type", "image/png")], b"\x89PNG cover".to_vec()).into_response();
    }
    (StatusCode::NOT_FOUND, "Not found").into_response()
}

/// Wikidata's SPARQL endpoint: answers the names in the query's VALUES list.
async fn wikidata(State(state): State<ServerState>, body: String) -> Response {
    let query = url::form_urlencoded::parse(body.as_bytes())
        .find(|(key, _)| key == "query")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    // Each name appears as "name"@ja and "name"@zh.
    let mut names: Vec<String> = query
        .split('"')
        .collect::<Vec<_>>()
        .windows(2)
        .filter(|pair| pair[1].starts_with("@ja"))
        .map(|pair| pair[0].to_string())
        .collect();
    names.sort();
    names.dedup();
    state.record(Request::new(
        "names/wikidata",
        &[("names", &names.join(","))],
    ));
    let known = state.data.lock().unwrap().library.wikidata_names.clone();
    let bindings: Vec<Value> = names
        .iter()
        .filter_map(|name| known.iter().find(|(known, _)| known == name))
        .flat_map(|(name, labels)| {
            labels.iter().map(move |label| {
                json!({
                    "name": {"type": "literal", "xml:lang": "ja", "value": name},
                    "label": {"type": "literal", "xml:lang": "en", "value": label},
                })
            })
        })
        .collect();
    Json(json!({"head": {"vars": ["name", "label", "kana"]}, "results": {"bindings": bindings}}))
        .into_response()
}

/// VocaDB's artist search, by exact name.
async fn vocadb(
    State(state): State<ServerState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let name = query.get("query").cloned().unwrap_or_default();
    state.record(Request::new(
        "names/vocadb",
        &[
            ("query", &name),
            (
                "nameMatchMode",
                query.get("nameMatchMode").map_or("", String::as_str),
            ),
        ],
    ));
    let mut data = state.data.lock().unwrap();
    if data.library.vocadb_busy > 0 {
        data.library.vocadb_busy -= 1;
        return (StatusCode::SERVICE_UNAVAILABLE, "busy").into_response();
    }
    let items: Vec<Value> = data
        .library
        .vocadb_names
        .iter()
        .filter(|(known, _)| *known == name)
        .map(|(known, aliases)| {
            let mut names = vec![json!({"language": "Japanese", "value": known})];
            names.extend(
                aliases
                    .iter()
                    .map(|alias| json!({"language": "Romaji", "value": alias})),
            );
            json!({"id": 1, "name": known, "names": names})
        })
        .collect();
    Json(json!({"items": items})).into_response()
}

async fn metadata(
    State(state): State<ServerState>,
    Path(endpoint): Path<String>,
    method: Method,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if method == Method::GET && endpoint == "recording" && query.contains_key("query") {
        state.record(Request::new(
            "metadata/recording-search",
            &[("query", &query["query"]), ("limit", &query["limit"])],
        ));
        let credit =
            json!([{"name":"Radiohead","joinphrase":"","artist":{"id":"a1","name":"Radiohead"}}]);
        return Json(json!({"recordings":[
            {"id":"r1", "score":100, "title":"Airbag", "artist-credit": credit, "releases":[
                {"id":"ok-computer", "title":"OK Computer", "date":"1997-05-21", "country":"GB",
                 "track-count":2, "artist-credit": credit, "media":[{"format":"CD","track-count":2}]}
            ]},
            {"id":"r9", "score":90, "title":"Airbag", "artist-credit": credit, "releases":[
                {"id":"ok-computer", "title":"OK Computer"},
                {"id":"airbag-ep", "title":"Airbag / How Am I Driving?", "date":"1998",
                 "country":"JP", "track-count":3, "media":[{"format":"CD","track-count":3}]}
            ]}
        ]}))
        .into_response();
    }
    if method == Method::GET && endpoint == "release" && query.contains_key("query") {
        state.record(Request::new(
            "metadata/release-search",
            &[("query", &query["query"]), ("limit", &query["limit"])],
        ));
        {
            let mut data = state.data.lock().unwrap();
            if data.library.musicbrainz_busy > 0 {
                data.library.musicbrainz_busy -= 1;
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error":"The MusicBrainz web server is currently busy."})),
                )
                    .into_response();
            }
        }
        // Like MusicBrainz, the fixture only knows the band by one spelling,
        // and only by the release's title without edition notes.
        let wanted = &query["query"];
        let requires_other_artist =
            wanted.contains("+artist:") && !wanted.contains("+artist:\"Radiohead\"");
        let title_known = wanted.contains("release:\"OK Computer\"");
        if requires_other_artist || !title_known {
            return Json(json!({"releases":[]})).into_response();
        }
        return Json(json!({"releases":[{
            "id":"ok-computer", "score":100, "title":"OK Computer", "date":"1997-05-21",
            "country":"GB", "track-count":2,
            "artist-credit":[{"name":"Radiohead","joinphrase":"","artist":{"id":"a1","name":"Radiohead"}}],
            "label-info":[{"catalog-number":"NODATA 02","label":{"name":"Parlophone"}}],
            "media":[{"format":"CD","track-count":2}]
        }]}))
        .into_response();
    }
    if method == Method::GET
        && endpoint == "release/ok-computer"
        && query.get("inc").map(String::as_str)
            == Some("recordings artist-credits labels release-groups genres")
    {
        state.record(Request::new("metadata/release-lookup", &[]));
        let credit =
            json!([{"name":"Radiohead","joinphrase":"","artist":{"id":"a1","name":"Radiohead"}}]);
        return Json(json!({
            "id":"ok-computer", "title":"OK Computer", "date":"1997-05-21",
            "artist-credit": credit,
            "release-group":{"id":"rg","genres":[{"name":"rock","count":1}]},
            "genres":[{"name":"alternative rock","count":5},{"name":"art rock","count":3},{"name":"rock","count":1}],
            "media":[{"position":1,"format":"CD","tracks":[
                {"id":"t1","position":1,"title":"Airbag","length":284000,
                 "recording":{"id":"r1","title":"Airbag"}},
                {"id":"t2","position":2,"title":"Paranoid Android","length":383000,
                 "artist-credit": credit, "recording":{"id":"r2","title":"Paranoid Android"}}
            ]}]
        }))
        .into_response();
    }
    if method == Method::GET && endpoint == "release/gone" {
        state.record(Request::new("metadata/release-lookup", &[]));
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }
    if method == Method::GET
        && endpoint == "release"
        && query
            == Request::new(
                "",
                &[
                    ("release-group", "missing-release"),
                    ("inc", "media url-rels"),
                    ("status", "official"),
                    ("limit", "100"),
                    ("fmt", "json"),
                ],
            )
            .params
    {
        state.record(Request::new("metadata/editions", &[]));
        return Json(json!({"releases":[{"id":"edition", "date":"2020-01-01", "media":[{"track-count":1}]}]})).into_response();
    }
    if method == Method::GET
        && endpoint == "release/edition"
        && query
            == Request::new(
                "",
                &[
                    (
                        "inc",
                        "recordings artist-credits labels url-rels release-group-level-rels genres",
                    ),
                    ("fmt", "json"),
                ],
            )
            .params
    {
        state.record(Request::new("metadata/details", &[]));
        return Json(json!({"id":"edition", "media":[{"position":1, "tracks":[{"number":"1", "title":"Missing song", "length":120000}]}]})).into_response();
    }
    if method == Method::GET
        && endpoint == "artist"
        && query
            == Request::new(
                "",
                &[
                    (
                        "query",
                        "artist:\"Fixture Artist\" OR alias:\"Fixture Artist\"",
                    ),
                    ("limit", "5"),
                    ("fmt", "json"),
                ],
            )
            .params
    {
        state.record(Request::new("metadata/artist-search", &[]));
        return Json(json!({"artists":[{"id":"mb-artist","name":"Fixture Artist"}]}))
            .into_response();
    }
    if method == Method::GET
        && endpoint == "release-group"
        && query
            == Request::new(
                "",
                &[("artist", "mb-artist"), ("limit", "100"), ("fmt", "json")],
            )
            .params
    {
        state.record(Request::new("metadata/artist-check", &[]));
        return Json(json!({"release-groups":[{"id":"owned","title":"Release album"}]}))
            .into_response();
    }
    if method == Method::GET
        && endpoint == "release-group"
        && query
            == Request::new(
                "",
                &[
                    ("artist", "mb-artist"),
                    ("release-group-status", "website-default"),
                    ("limit", "100"),
                    ("offset", "0"),
                    ("fmt", "json"),
                ],
            )
            .params
    {
        state.record(Request::new("metadata/release-groups", &[]));
        let releases = state.data.lock().unwrap().library.releases.clone();
        let groups = releases
            .iter()
            .map(|(id, title, date)| {
                json!({"id":id,"title":title,"primary-type":"Album","first-release-date":date})
            })
            .collect::<Vec<_>>();
        return Json(json!({"release-group-count":groups.len(),"release-groups":groups}))
            .into_response();
    }
    if method != Method::GET
        || endpoint != "release"
        || query
            != Request::new(
                "",
                &[
                    ("artist", "mb-artist"),
                    ("inc", "release-groups"),
                    ("limit", "100"),
                    ("offset", "0"),
                    ("fmt", "json"),
                ],
            )
            .params
    {
        return state.unexpected("unexpected metadata request");
    }
    state.record(Request::new("metadata/release", &[]));
    let (hold, releases, prolific) = {
        let mut data = state.data.lock().unwrap();
        if data.library.musicbrainz_busy > 0 {
            data.library.musicbrainz_busy -= 1;
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        (
            data.library.hold_metadata,
            data.library.releases.clone(),
            data.library.prolific,
        )
    };
    if hold {
        let _ = state.metadata_gate.recv_async().await;
    }
    let releases = releases
        .iter()
        .map(|(id, title, date)| {
            json!({"id":format!("edition-{id}"),"status":"Official",
                "release-group":{"id":id,"title":title,
                    "primary-type":"Album","first-release-date":date}})
        })
        .collect::<Vec<_>>();
    let count = if prolific { 1001 } else { releases.len() };
    Json(json!({"release-count":count,"releases":releases})).into_response()
}

async fn unexpected(State(state): State<ServerState>) -> Response {
    state.unexpected("unregistered route")
}

pub struct Fixture {
    _dir: tempfile::TempDir,
    pub paths: Paths,
    pub account: Account,
    state: ServerState,
    requests: flume::Receiver<Request>,
    stop: flume::Sender<()>,
    release_metadata: flume::Sender<()>,
    release_sync: flume::Sender<()>,
    release_scrobble: flume::Sender<()>,
    release_held: flume::Sender<()>,
    finished: flume::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl Fixture {
    pub fn new(library: Library) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            data: dir.path().join("data"),
            cache: dir.path().join("cache"),
        };
        std::fs::create_dir_all(&paths.data).unwrap();
        std::fs::create_dir_all(&paths.cache).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let account = Account {
            url: format!("http://{}/", listener.local_addr().unwrap()),
            username: "fixture".into(),
        };
        paths.save_account(&account).unwrap();
        paths
            .save_credentials(
                &account,
                &ServerCredentials::from_password("synthetic-password").unwrap(),
            )
            .unwrap();
        let (received, requests) = flume::unbounded();
        let (release_metadata, metadata_gate) = flume::bounded(1);
        let (release_sync, sync_gate) = flume::unbounded();
        let (release_scrobble, scrobble_gate) = flume::unbounded();
        let (release_held, held_gate) = flume::unbounded();
        let state = ServerState {
            data: Arc::new(Mutex::new(StateData {
                library,
                requests: vec![],
                expected_mutations: VecDeque::new(),
                unexpected: vec![],
                device_reads: 0,
                device_creates: 0,
            })),
            received,
            metadata_gate,
            sync_gate,
            scrobble_gate,
            held_gate,
            device_bootstrap: Arc::new(tokio::sync::Barrier::new(2)),
        };
        let app = Router::new()
            .route("/auth/login", any(native))
            .route("/api/keepalive/session", any(native))
            .route("/api/playlist", any(native))
            .route("/api/playlist/{id}", any(native))
            .route("/rest/{endpoint}", any(navidrome))
            .route("/metadata/{*endpoint}", any(metadata))
            .route("/names/wikidata/sparql", any(wikidata))
            .route("/names/vocadb/api/artists", any(vocadb))
            .route("/coverart/{*path}", any(cover_art))
            .route("/acoustid/lookup", any(acoustid))
            .route("/api/v0/application", axum::routing::get(slskd_application))
            .route("/api/v0/{*endpoint}", any(slskd_download))
            .fallback(unexpected)
            .with_state(state.clone());
        let (stop, stopped) = flume::bounded(1);
        let (done, finished) = flume::bounded(1);
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = stopped.recv_async().await;
                    })
                    .await
                    .unwrap();
            });
            drop(runtime);
            let _ = done.send(());
        });
        Self {
            _dir: dir,
            paths,
            account,
            state,
            requests,
            stop,
            release_metadata,
            release_sync,
            release_scrobble,
            release_held,
            finished,
            thread: Some(thread),
        }
    }

    pub fn catalog(&self) -> Catalog {
        Catalog::open(
            &self
                .paths
                .data
                .join(format!("{}.sqlite", self.account.namespace())),
        )
        .unwrap()
    }

    pub fn native_requests(&self) -> Vec<(Method, String, Value)> {
        self.state
            .data
            .lock()
            .unwrap()
            .library
            .native
            .requests
            .clone()
    }

    pub fn native_login_count(&self) -> usize {
        self.state.data.lock().unwrap().library.native.logins
    }

    pub fn native_renewal_count(&self) -> usize {
        self.state.data.lock().unwrap().library.native.renewals
    }

    pub fn seed(&self) {
        self.seed_on(&self.paths);
    }

    /// Seeds the catalog of another device signed in to this fixture's account.
    pub fn seed_on(&self, paths: &Paths) {
        let data = self.state.data.lock().unwrap();
        let mut catalog = Catalog::open(
            &paths
                .data
                .join(format!("{}.sqlite", self.account.namespace())),
        )
        .unwrap();
        catalog.put_tracks(&data.library.tracks, 1).unwrap();
        catalog.put_albums(&data.library.albums, 1).unwrap();
        catalog
            .save_playlist_summaries(&data.library.playlists, true)
            .unwrap();
    }

    pub fn edit_library(&self, edit: impl FnOnce(&mut Library)) {
        edit(&mut self.state.data.lock().unwrap().library);
    }

    pub fn start(&self) -> Worker {
        self.start_player(false)
    }

    pub fn start_on(&self, paths: Paths) -> Worker {
        Worker::start(paths, self.clients()).unwrap()
    }

    pub fn start_with_updater(
        &self,
        updater: Result<sonora::update::Updater, Option<String>>,
    ) -> Worker {
        Worker::start_with_updater(self.paths.clone(), self.clients(), updater).unwrap()
    }

    pub fn start_paused(&self) -> Worker {
        self.start_player(true)
    }

    /// A worker whose tag writes each wait for a message on the sender.
    pub fn start_tag_gated(&self) -> (Worker, flume::Sender<()>) {
        let metadata = self.clients();
        Worker::start_tag_gated(self.paths.clone(), metadata).unwrap()
    }

    fn start_player(&self, paused: bool) -> Worker {
        let metadata = self.clients();
        if paused {
            Worker::start_paused(self.paths.clone(), metadata).unwrap()
        } else {
            Worker::start(self.paths.clone(), metadata).unwrap()
        }
    }

    fn clients(&self) -> MusicBrainz {
        MusicBrainz::with_endpoints(&format!("{}metadata/", self.account.url), Duration::ZERO)
            .and_then(|metadata| metadata.with_covers(&format!("{}coverart/", self.account.url)))
            .and_then(|metadata| metadata.with_acoustid(&format!("{}acoustid/", self.account.url)))
            .and_then(|metadata| {
                metadata.with_names(
                    &format!("{}names/wikidata/", self.account.url),
                    &format!("{}names/vocadb/", self.account.url),
                )
            })
            .unwrap()
    }

    pub fn expect_mutation(&self, request: Request, succeeds: bool) {
        self.state
            .data
            .lock()
            .unwrap()
            .expected_mutations
            .push_back((request, succeeds));
    }

    pub fn wait_request(&self, expected: &Request) {
        let deadline = Instant::now() + WAIT;
        loop {
            let request = self
                .requests
                .recv_deadline(deadline)
                .expect("expected safe HTTP request summary");
            if &request == expected {
                return;
            }
        }
    }

    pub fn requests(&self) -> Vec<Request> {
        self.state.data.lock().unwrap().requests.clone()
    }

    pub fn resume_sync(&self) {
        self.edit_library(|library| library.hold_sync = false);
        let _ = self.release_sync.send(());
    }

    pub fn resume_scrobble(&self) {
        self.edit_library(|library| library.hold_scrobble = false);
        let _ = self.release_scrobble.send(());
    }

    pub fn resume_held(&self) {
        self.edit_library(|library| library.hold_endpoint = None);
        let _ = self.release_held.send(());
    }

    fn stop(&mut self) {
        if self.thread.is_some() {
            let _ = self.release_metadata.try_send(());
            self.resume_sync();
            self.resume_scrobble();
            self.resume_held();
            let _ = self.stop.try_send(());
            self.finished
                .recv_timeout(WAIT)
                .expect("loopback server shutdown");
            self.thread
                .take()
                .unwrap()
                .join()
                .expect("loopback server thread");
        }
    }

    pub fn finish(mut self) {
        self.stop();
        let data = self.state.data.lock().unwrap();
        let mut counts = BTreeMap::<&str, usize>::new();
        for request in &data.requests {
            *counts.entry(&request.endpoint).or_default() += 1;
        }
        let mutations: Vec<_> = data
            .requests
            .iter()
            .filter(|request| {
                matches!(
                    request.endpoint.as_str(),
                    "star.view" | "unstar.view" | "setRating.view"
                )
            })
            .collect();
        eprintln!(
            "scenario={} HTTP counts={counts:?} mutations={mutations:?}",
            scenario()
        );
        assert!(data.unexpected.is_empty(), "{:?}", data.unexpected);
        assert!(
            data.expected_mutations.is_empty(),
            "expected mutation never reached HTTP"
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Release a gated request even on a failed assertion.
        self.stop();
    }
}

pub fn event(worker: &Worker, mut wanted: impl FnMut(&Event) -> bool) -> Event {
    let deadline = Instant::now() + WAIT;
    loop {
        let event = worker
            .events()
            .recv_deadline(deadline)
            .expect("worker event before deadline");
        // Never dump Event::Ready (preferences may contain endpoint settings).
        let name = match &event {
            Event::Ready(..) => "Ready",
            Event::View(..) => "View",
            Event::AlbumUpdated(..) => "AlbumUpdated",
            Event::TrackUpdated(..) => "TrackUpdated",
            Event::MutationDone(..) => "MutationDone",
            Event::MutationFailed(..) => "MutationFailed",
            Event::Error(..) => "Error",
            Event::Status(..) => "Status",
            Event::Connection(..) => "Connection",
            Event::Discography(..) => "Discography",
            _ => "other event",
        };
        eprintln!("scenario={} worker event={name}", scenario());
        if wanted(&event) {
            return event;
        }
        assert!(
            !matches!(event, Event::Error(_) | Event::MutationFailed(..)),
            "unexpected worker failure"
        );
    }
}

fn scenario() -> String {
    std::thread::current()
        .name()
        .unwrap_or("service-worker")
        .to_string()
}

pub fn synced(worker: &Worker) {
    event(
        worker,
        |event| matches!(event, Event::Status(message) if message.starts_with("Up to date")),
    );
}

pub fn view(worker: &Worker) -> LibraryView {
    let epoch = worker.service().query(LibraryQuery::default());
    let Event::View(_, view) = event(
        worker,
        |event| matches!(event, Event::View(request, _) if *request == epoch),
    ) else {
        unreachable!()
    };
    view
}

pub fn mutate(worker: &Worker, mutation: Mutation, succeeds: bool) -> Arc<Album> {
    worker.service().send(Command::Mutate(mutation.clone()));
    let Event::AlbumUpdated(album) = event(worker, |event| matches!(event, Event::AlbumUpdated(_)))
    else {
        unreachable!()
    };
    let terminal = worker
        .events()
        .recv_timeout(WAIT)
        .expect("mutation terminal event");
    match terminal {
        Event::MutationDone(actual) if succeeds => assert_eq!(actual, mutation),
        Event::MutationFailed(actual, error) if !succeeds => {
            assert_eq!(actual, mutation);
            assert!(error.contains("Fixture feedback rejected") && error.contains("Retry"));
            assert!(!error.contains("synthetic-password") && !error.contains("?u="));
        }
        _ => panic!("wrong mutation terminal event or event ordering"),
    }
    album
}
