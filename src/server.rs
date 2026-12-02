use crate::{
    artists::{ArtistProfile, SimilarArtist, plain_biography, profile_url},
    lyrics::Lyrics,
    model::*,
    platform::{Account, Paths, ServerCredentials},
};
use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use url::Url;

mod native;
mod play_queue;
pub use native::NativeError;

pub(crate) fn validate_server_address(address: &str) -> Result<Url> {
    let url =
        Url::parse(address.trim()).context("Enter a complete server URL, including https://")?;
    if !matches!(url.scheme(), "https" | "http") || url.host_str().is_none() {
        bail!("Use an http:// or https:// server URL");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("Enter credentials in the username and password fields");
    }
    Ok(url)
}

fn prepare_account(mut account: Account) -> Result<Account> {
    let mut url = validate_server_address(&account.url)?;
    url.set_query(None);
    url.set_fragment(None);
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    account.url = url.to_string();
    account.username = account.username.trim().to_string();
    if account.username.is_empty() {
        bail!("Enter your Navidrome username and password");
    }
    Ok(account)
}

#[derive(Clone)]
pub struct Server {
    pub account: Account,
    // Never derive Debug: credentials and authenticated URLs must stay out of logs.
    credentials: ServerCredentials,
    http: reqwest::Client,
    native_http: reqwest::Client,
    pub is_navidrome: bool,
    pub extensions: HashSet<String>,
}

impl Server {
    pub fn new(account: Account, password: String) -> Result<Self> {
        Self::with_credentials(account, ServerCredentials::from_password(&password)?)
    }

    pub fn credentials(&self) -> &ServerCredentials {
        &self.credentials
    }

    pub fn with_credentials(account: Account, credentials: ServerCredentials) -> Result<Self> {
        credentials.validate()?;
        let account = prepare_account(account)?;
        Ok(Self {
            account,
            credentials,
            http: reqwest::Client::builder()
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                .build()?,
            extensions: HashSet::new(),
            native_http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                .build()?,
            is_navidrome: false,
        })
    }

    /// A typed password replaces the saved login. An empty password reuses it.
    pub fn sign_in(paths: &Paths, account: Account, password: &str) -> Result<Self> {
        if password.is_empty() {
            let account = prepare_account(account)?;
            let credentials = paths
                .credentials(&account)?
                .context("Enter your Navidrome password")?;
            return Self::with_credentials(account, credentials);
        }
        Self::new(account, password.to_string())
    }

    pub fn url(&self, endpoint: &str, params: &[(&str, String)]) -> Result<Url> {
        let mut url = Url::parse(&self.account.url)?.join(&format!("rest/{endpoint}.view"))?;
        url.query_pairs_mut()
            .extend_pairs([
                ("u", self.account.username.as_str()),
                ("t", self.credentials.token.as_str()),
                ("s", self.credentials.salt.as_str()),
                ("v", "1.16.1"),
                ("c", "Sonora"),
                ("f", "json"),
            ])
            .extend_pairs(params.iter().map(|(k, v)| (*k, v.as_str())));
        Ok(url)
    }
    async fn request(&self, endpoint: &str, params: &[(&str, String)]) -> Result<Value> {
        let request = self.http.get(self.url(endpoint, params)?);
        self.subsonic_response(endpoint, request).await
    }

    async fn device_list_request(&self, endpoint: &str, params: &[(&str, &str)]) -> Result<Value> {
        let request = self.http.post(self.url(endpoint, &[])?).form(params);
        self.subsonic_response(endpoint, request).await
    }

    async fn subsonic_response(
        &self,
        endpoint: &str,
        request: reqwest::RequestBuilder,
    ) -> Result<Value> {
        // Strip reqwest's URL-bearing errors before returning anything user-visible.
        let response = request
            .send()
            .await
            .map_err(|e| anyhow::Error::new(e.without_url()).context("Cannot reach server. For a local server, allow Sonora in System Settings → Privacy & Security → Local Network"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("Server returned HTTP {}", status.as_u16());
        }
        let envelope: Value = response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("Server returned an invalid JSON response"))?;
        let body = envelope
            .get("subsonic-response")
            .context("This address did not return a Subsonic response")?;
        if body["status"] != "ok" {
            let code = body["error"]["code"].as_i64().unwrap_or(0);
            if code == 40 || code == 41 || code == 44 {
                bail!("Authentication failed. Check your username and password.");
            }
            bail!(
                "Server rejected {endpoint}: {}",
                body["error"]["message"].as_str().unwrap_or("Unknown error")
            );
        }
        Ok(body.clone())
    }
    async fn value<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        params: &[(&str, String)],
        key: &str,
    ) -> Result<T> {
        let response = self.request(endpoint, params).await?;
        Ok(serde_json::from_value(
            response.get(key).cloned().unwrap_or_else(|| json!({})),
        )?)
    }
    /// A quick reachability check that fails within seconds when the server is gone.
    pub async fn ping(&self) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(8), self.request("ping", &[]))
            .await
            .map_err(|_| anyhow::anyhow!("The server did not respond"))??;
        Ok(())
    }
    pub async fn connect(&mut self) -> Result<String> {
        let info = self.request("ping", &[]).await?;
        self.is_navidrome = info["type"]
            .as_str()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("navidrome"));
        if let Ok(response) = self.request("getOpenSubsonicExtensions", &[]).await
            && let Some(items) = response["openSubsonicExtensions"].as_array()
        {
            for item in items {
                if let Some(name) = item["name"].as_str() {
                    self.extensions.insert(name.into());
                }
            }
        }
        Ok(format!(
            "{} {}",
            info["type"].as_str().unwrap_or("Navidrome"),
            info["serverVersion"].as_str().unwrap_or_default()
        ))
    }
    pub async fn page(&self, kind: &str, offset: usize) -> Result<Value> {
        let params = [
            ("query", "".into()),
            (
                "artistCount",
                if kind == "artist" { "500" } else { "0" }.into(),
            ),
            (
                "albumCount",
                if kind == "album" { "500" } else { "0" }.into(),
            ),
            ("songCount", if kind == "song" { "500" } else { "0" }.into()),
        ];
        let mut params = params.to_vec();
        let key = match kind {
            "artist" => "artistOffset",
            "album" => "albumOffset",
            _ => "songOffset",
        };
        params.push((key, offset.to_string()));
        let response = self.request("search3", &params).await?;
        let Some(result) = response.get("searchResult3").and_then(Value::as_object) else {
            bail!("Invalid search3 {kind} response: expected a searchResult3 object");
        };
        match result.get(kind) {
            None | Some(Value::Null) => Ok(json!([])),
            Some(Value::Array(items)) => Ok(Value::Array(items.clone())),
            _ => bail!("Invalid search3 {kind} list: expected an array"),
        }
    }
    /// Fetches every page of `kind` and hands each to `handle` in order, keeping
    /// up to `ahead` requests in flight so the library syncs without waiting on
    /// one round trip at a time. Requests ahead assume full pages; a short page
    /// drops them and carries on from where it ended, as a one-by-one sync would.
    pub async fn each_page<F, Fut>(&self, kind: &str, ahead: usize, mut handle: F) -> Result<()>
    where
        F: FnMut(Vec<Value>) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        const PAGE: usize = 500;
        let ahead = ahead.max(1);
        let mut pending = std::collections::VecDeque::new();
        let mut next = 0;
        let request = |offset: usize| {
            let (server, kind) = (self.clone(), kind.to_string());
            tokio::spawn(async move { server.page(&kind, offset).await })
        };
        loop {
            while pending.len() < ahead {
                pending.push_back((next, request(next)));
                next += PAGE;
            }
            let (offset, task) = pending.pop_front().expect("a request is in flight");
            let page = match task.await {
                Ok(page) => page,
                Err(error) => Err(error.into()),
            };
            let page = match page {
                Ok(Value::Array(items)) => items,
                Ok(_) => Vec::new(),
                Err(error) => {
                    pending.iter().for_each(|(_, task)| task.abort());
                    return Err(error);
                }
            };
            let count = page.len();
            if count < PAGE {
                pending.iter().for_each(|(_, task)| task.abort());
                pending.clear();
                next = offset + count;
            }
            if count == 0 {
                return Ok(());
            }
            handle(page).await?;
        }
    }
    pub async fn scan_status(&self) -> Result<bool> {
        let response = self.request("getScanStatus", &[]).await?;
        response["scanStatus"]["scanning"]
            .as_bool()
            .context("Invalid getScanStatus response: expected a boolean scanning state")
    }
    /// Asks the server to look for new files. Only administrators may.
    pub async fn start_scan(&self) -> Result<()> {
        self.request("startScan", &[]).await?;
        Ok(())
    }
    /// The artist's MusicBrainz ID, or empty when the files carry none.
    pub async fn artist_mbid(&self, id: &str) -> Result<String> {
        if id.is_empty() || id == "-1" {
            return Ok(String::new());
        }
        let value = self.request("getArtist", &[("id", id.into())]).await?;
        Ok(value["artist"]["musicBrainzId"]
            .as_str()
            .unwrap_or_default()
            .into())
    }
    pub async fn album(&self, id: &str) -> Result<(Album, Vec<Track>)> {
        let data = self.request("getAlbum", &[("id", id.into())]).await?;
        let album = serde_json::from_value(data["album"].clone())?;
        let tracks = serde_json::from_value(
            data["album"]["song"]
                .as_array()
                .cloned()
                .map(Value::Array)
                .unwrap_or_else(|| json!([])),
        )?;
        Ok((album, tracks))
    }
    pub async fn playlists(&self) -> Result<Vec<Playlist>> {
        let mut playlists = Self::parse_playlists(self.request("getPlaylists", &[]).await?)?;
        playlists.retain(|playlist| !crate::sync::lan_registry::is_device_list(playlist));
        Ok(playlists)
    }
    pub(crate) async fn device_lists(&self) -> Result<Vec<Playlist>> {
        Self::parse_playlists(self.device_list_request("getPlaylists", &[]).await?)
    }
    pub(crate) async fn create_device_list(&self) -> Result<()> {
        let response = self
            .device_list_request(
                "createPlaylist",
                &[("name", crate::sync::lan_registry::NAME)],
            )
            .await?;
        if response["playlist"]["public"] == true {
            let id = response["playlist"]["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .context("Missing newly created device playlist")?;
            self.update_device_list(id, "").await?;
        }
        Ok(())
    }
    pub(crate) async fn update_device_list(&self, id: &str, comment: &str) -> Result<()> {
        self.device_list_request(
            "updatePlaylist",
            &[
                ("playlistId", id),
                ("name", crate::sync::lan_registry::NAME),
                ("comment", comment),
                ("public", "false"),
            ],
        )
        .await?;
        Ok(())
    }
    pub(crate) async fn delete_device_list(&self, id: &str) -> Result<()> {
        self.device_list_request("deletePlaylist", &[("id", id)])
            .await?;
        Ok(())
    }
    fn parse_playlists(response: Value) -> Result<Vec<Playlist>> {
        let Some(playlists) = response.get("playlists").and_then(Value::as_object) else {
            bail!("Invalid getPlaylists response: expected a playlists object");
        };
        match playlists.get("playlist") {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(items)) => {
                let mut ids = HashSet::new();
                for item in items {
                    let Some(id) = item["id"].as_str().filter(|id| !id.trim().is_empty()) else {
                        bail!("Invalid getPlaylists playlist entry: missing ID");
                    };
                    if !ids.insert(id) {
                        bail!("Invalid getPlaylists playlist entry: duplicate ID");
                    }
                }
                serde_json::from_value(Value::Array(items.clone()))
                    .context("Invalid getPlaylists playlist entry")
            }
            _ => bail!("Invalid getPlaylists playlist list: expected an array"),
        }
    }
    pub async fn playlist(&self, id: &str) -> Result<Playlist> {
        let response = self.request("getPlaylist", &[("id", id.into())]).await?;
        let value = &response["playlist"];
        if value["id"].as_str() != Some(id) || value["songCount"].as_u64().is_none() {
            bail!("Invalid getPlaylist response: expected the requested playlist and song count");
        }
        let playlist: Playlist =
            serde_json::from_value(value.clone()).context("Invalid getPlaylist playlist entry")?;
        if playlist.entry.len() != playlist.song_count as usize {
            bail!("Invalid getPlaylist response: entry count does not match song count");
        }
        if playlist
            .entry
            .iter()
            .any(|track| track.id.trim().is_empty())
        {
            bail!("Invalid getPlaylist response: playlist track is missing an ID");
        }
        Ok(playlist)
    }
    pub async fn create_playlist(&self, name: &str, ids: &[String]) -> Result<()> {
        let mut params = vec![("name", name.into())];
        params.extend(ids.iter().cloned().map(|id| ("songId", id)));
        self.request("createPlaylist", &params).await?;
        Ok(())
    }
    pub async fn reorder_playlist(
        &self,
        id: &str,
        original: &[String],
        ids: &[String],
    ) -> Result<()> {
        let playlist = self.playlist(id).await?;
        if !playlist.can_reorder() || !playlist.track_ids().eq(original.iter().map(String::as_str))
        {
            bail!("The playlist changed or cannot be edited. Reopen it before reordering");
        }
        let mut params = vec![("playlistId", id.into())];
        params.extend(ids.iter().cloned().map(|id| ("songId", id)));
        self.request("createPlaylist", &params).await?;
        Ok(())
    }
    pub async fn add_to_playlist(&self, id: &str, ids: &[String]) -> Result<()> {
        let mut params = vec![("playlistId", id.into())];
        params.extend(ids.iter().cloned().map(|id| ("songIdToAdd", id)));
        self.request("updatePlaylist", &params).await?;
        Ok(())
    }
    pub async fn rename_playlist(&self, id: &str, name: &str) -> Result<()> {
        self.request(
            "updatePlaylist",
            &[("playlistId", id.into()), ("name", name.into())],
        )
        .await?;
        Ok(())
    }
    pub async fn remove_from_playlist(&self, id: &str, index: usize) -> Result<()> {
        self.request(
            "updatePlaylist",
            &[
                ("playlistId", id.into()),
                ("songIndexToRemove", index.to_string()),
            ],
        )
        .await?;
        Ok(())
    }
    pub async fn delete_playlist(&self, id: &str) -> Result<()> {
        self.request("deletePlaylist", &[("id", id.into())]).await?;
        Ok(())
    }
    pub async fn star(&self, id: &str, starred: bool) -> Result<()> {
        self.request(
            if starred { "star" } else { "unstar" },
            &[("id", id.into())],
        )
        .await?;
        Ok(())
    }
    pub async fn album_star(&self, id: &str, starred: bool) -> Result<()> {
        self.request(
            if starred { "star" } else { "unstar" },
            &[("albumId", id.into())],
        )
        .await?;
        Ok(())
    }
    pub async fn rating(&self, id: &str, rating: u8) -> Result<()> {
        self.request(
            "setRating",
            &[("id", id.into()), ("rating", rating.min(5).to_string())],
        )
        .await?;
        Ok(())
    }
    pub async fn scrobble(&self, id: &str, submission: bool, started_ms: i64) -> Result<()> {
        self.request(
            "scrobble",
            &[
                ("id", id.into()),
                ("submission", submission.to_string()),
                ("time", started_ms.to_string()),
            ],
        )
        .await?;
        Ok(())
    }
    pub async fn song(&self, id: &str) -> Result<Track> {
        self.value("getSong", &[("id", id.into())], "song").await
    }
    pub async fn artist_profile(&self, name: &str, id: &str, full: bool) -> Result<ArtistProfile> {
        let mut artist = None;
        if !id.is_empty()
            && id != "-1"
            && let Ok(value) = self.request("getArtist", &[("id", id.into())]).await
            && normalize(value["artist"]["name"].as_str().unwrap_or_default()) == normalize(name)
        {
            artist = Some(value["artist"].clone());
        }
        if artist.is_none() {
            let value = self
                .request(
                    "search3",
                    &[
                        ("query", name.into()),
                        ("artistCount", "500".into()),
                        ("albumCount", "0".into()),
                        ("songCount", "0".into()),
                    ],
                )
                .await?;
            artist = value["searchResult3"]["artist"]
                .as_array()
                .and_then(|items| {
                    items
                        .iter()
                        .find(|item| {
                            normalize(item["name"].as_str().unwrap_or_default()) == normalize(name)
                        })
                        .cloned()
                });
        }
        let artist = artist.context("No individual artist profile is available on the server")?;
        let id = artist["id"]
            .as_str()
            .filter(|id| !id.is_empty() && *id != "-1")
            .context("Artist ID unavailable")?
            .to_string();
        let mut profile = ArtistProfile {
            name: name.into(),
            id: id.clone(),
            fetched_ms: chrono::Utc::now().timestamp_millis(),
            ..Default::default()
        };
        profile.portrait = artist["coverArt"].as_str().unwrap_or_default().into();
        if profile.portrait.is_empty() {
            profile.portrait = image_key(artist["artistImageUrl"].as_str().unwrap_or_default());
        }
        if !full {
            return Ok(profile);
        }
        let info_params = [
            ("id", id.clone()),
            ("count", "12".into()),
            ("includeNotPresent", "true".into()),
        ];
        let (info, popular) = tokio::join!(
            self.request("getArtistInfo2", &info_params),
            self.top_songs(name, &id)
        );
        if let Ok(popular) = popular {
            profile.popular = popular;
        }
        if let Ok(info) = info {
            let info = &info["artistInfo2"];
            profile.complete = true;
            profile.biography = plain_biography(info["biography"].as_str().unwrap_or_default());
            profile.url =
                profile_url(info["lastFmUrl"].as_str().unwrap_or_default()).unwrap_or_default();
            for field in ["largeImageUrl", "mediumImageUrl", "smallImageUrl"] {
                let key = image_key(info[field].as_str().unwrap_or_default());
                if !key.is_empty() {
                    profile.portrait = key;
                    break;
                }
            }
            profile.similar = info["similarArtist"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let name = item["name"].as_str()?.trim();
                    if name.is_empty() {
                        return None;
                    }
                    let portrait = item["coverArt"].as_str().unwrap_or_default();
                    Some(SimilarArtist {
                        name: name.into(),
                        id: item["id"]
                            .as_str()
                            .filter(|id| *id != "-1")
                            .unwrap_or_default()
                            .into(),
                        portrait: if portrait.is_empty() {
                            image_key(item["artistImageUrl"].as_str().unwrap_or_default())
                        } else {
                            portrait.into()
                        },
                        in_library: false,
                    })
                })
                .collect();
        }
        Ok(profile)
    }
    pub async fn top_songs(&self, name: &str, id: &str) -> Result<Vec<Arc<Track>>> {
        let mut params = vec![("artist", name.into()), ("count", "50".into())];
        if !id.is_empty() && id != "-1" && self.extensions.contains("topSongsByArtistId") {
            params.push(("id", id.into()));
        }
        let value = self.request("getTopSongs", &params).await?;
        Ok(serde_json::from_value(value["topSongs"]["song"].clone()).unwrap_or_default())
    }
    /// Songs that sound like the song `id`, most similar first. Uses the
    /// OpenSubsonic `sonicSimilarity` extension when the server offers it, as
    /// Navidrome does with the AudioMuse-AI plugin, and otherwise getSimilarSongs.
    pub async fn similar_songs(&self, id: &str, count: usize) -> Result<Vec<Arc<Track>>> {
        let params = [("id", id.to_string()), ("count", count.to_string())];
        if self.extensions.contains("sonicSimilarity")
            && let Ok(value) = self.request("getSonicSimilarTracks", &params).await
        {
            return Ok(value["sonicMatch"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| serde_json::from_value(item["entry"].clone()).ok())
                .collect());
        }
        let value = self.request("getSimilarSongs", &params).await?;
        Ok(serde_json::from_value(value["similarSongs"]["song"].clone()).unwrap_or_default())
    }
    /// Songs like the artist `id`'s, from the server's similar-artists agent.
    pub async fn artist_radio(&self, id: &str, count: usize) -> Result<Vec<Arc<Track>>> {
        let params = [("id", id.to_string()), ("count", count.to_string())];
        let value = self.request("getSimilarSongs2", &params).await?;
        Ok(serde_json::from_value(value["similarSongs2"]["song"].clone()).unwrap_or_default())
    }
    pub async fn lyrics(&self, track: &Track) -> Result<Lyrics> {
        if let Ok(response) = self
            .request("getLyricsBySongId", &[("id", track.id.clone())])
            .await
            && let Some(versions) = response["lyricsList"]["structuredLyrics"].as_array()
        {
            let mut lyrics = versions
                .iter()
                .filter_map(|version| serde_json::from_value::<Lyrics>(version.clone()).ok())
                .filter(|lyrics| !lyrics.is_empty())
                .collect::<Vec<_>>();
            // Prefer one synchronized version rather than concatenating languages/timelines.
            lyrics.sort_by_key(|lyrics| !lyrics.is_timed());
            if let Some(lyrics) = lyrics.into_iter().next() {
                return Ok(lyrics);
            }
        }
        let response = self
            .request(
                "getLyrics",
                &[
                    ("artist", track.artist.clone()),
                    ("title", track.title.clone()),
                ],
            )
            .await?;
        Ok(Lyrics::plain(
            response["lyrics"]["value"].as_str().unwrap_or_default(),
        ))
    }
    pub async fn artwork(&self, id: &str, cache: &Path) -> Result<PathBuf> {
        let dir = cache.join(self.account.namespace());
        tokio::fs::create_dir_all(&dir).await?;
        let path = dir.join(format!("{}.art", blake3::hash(id.as_bytes()).to_hex()));
        if path.exists() {
            return Ok(path);
        }
        let response = self
            .http
            .get(if let Some(remote) = id.strip_prefix("remote:") {
                let url = Url::parse(remote).context("Invalid artist image")?;
                anyhow::ensure!(
                    matches!(url.scheme(), "https" | "http")
                        && url.username().is_empty()
                        && url.password().is_none(),
                    "Invalid artist image"
                );
                url
            } else {
                self.url("getCoverArt", &[("id", id.into()), ("size", "512".into())])?
            })
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Artwork request failed: {}", e.without_url()))?;
        if !response.status().is_success() {
            bail!("Artwork unavailable");
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| anyhow::anyhow!("Artwork download failed"))?;
        if bytes.len() > 10 * 1024 * 1024 {
            bail!("Artwork too large");
        }
        crate::platform::atomic_write(&path, &bytes)?;
        // Listing the whole cache costs a stat per file, so only check the size now and then.
        static WRITES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if WRITES
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .is_multiple_of(64)
        {
            let keep = path.clone();
            tokio::task::spawn_blocking(move || prune_artwork(&dir, &keep));
        }
        Ok(path)
    }
}

/// A bounded FIFO cache; reads don't touch mtime or block the renderer.
/// Covers are evicted together with the copies derived from them.
fn prune_artwork(dir: &Path, keep: &Path) {
    let Ok(listing) = std::fs::read_dir(dir) else {
        return;
    };
    let files = listing
        .filter_map(Result::ok)
        .filter_map(|e| {
            e.metadata()
                .ok()
                .map(|m| (e.path(), m.len(), m.modified().ok()))
        })
        .collect::<Vec<_>>();
    let mut total: u64 = files.iter().map(|e| e.1).sum();
    if total <= 512 * 1024 * 1024 {
        return;
    }
    let sizes = files
        .iter()
        .map(|(path, len, _)| (path.clone(), *len))
        .collect::<std::collections::HashMap<_, _>>();
    let mut covers = files
        .into_iter()
        .filter(|(path, _, _)| path.extension().is_some_and(|ext| ext == "art"))
        .collect::<Vec<_>>();
    covers.sort_by_key(|e| e.2);
    for (cover, _, _) in covers {
        if total <= 480 * 1024 * 1024 {
            break;
        }
        if cover == keep {
            continue;
        }
        let mut group = crate::thumbnail::derived(&cover);
        group.push(crate::backdrop::backdrop_path(&cover));
        group.push(cover);
        for path in group {
            if let Some(len) = sizes.get(&path)
                && std::fs::remove_file(&path).is_ok()
            {
                total = total.saturating_sub(*len);
            }
        }
    }
}

fn image_key(value: &str) -> String {
    let Ok(url) = Url::parse(value) else {
        return String::new();
    };
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || value.contains("2a96cbd8b46e442fc41c2b86b821562f")
    {
        return String::new();
    }
    format!("remote:{url}")
}

#[cfg(test)]
mod tests {
    use super::prune_artwork;
    use std::{
        fs::File,
        path::{Path, PathBuf},
        time::{Duration, SystemTime},
    };

    const MB: u64 = 1024 * 1024;

    /// A sparse file, so a cache over the cap costs no disk space.
    fn file(path: &Path, len: u64, age: u64) {
        let file = File::create(path).unwrap();
        file.set_len(len).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(age))
            .unwrap();
    }

    /// A cover with its thumbnails and backdrop, downloaded `age` seconds ago.
    fn cover(dir: &Path, name: &str, len: u64, age: u64) -> Vec<PathBuf> {
        let art = dir.join(format!("{name}.art"));
        file(&art, len, age);
        let mut group = crate::thumbnail::derived(&art);
        group.push(crate::backdrop::backdrop_path(&art));
        for path in &group {
            file(path, MB, age);
        }
        group.insert(0, art);
        group
    }

    #[test]
    fn evicts_oldest_covers_with_their_copies_down_to_480_mb_but_keeps_the_current_one() {
        let dir = tempfile::tempdir().unwrap();
        let current = cover(dir.path(), "current", 100 * MB, 400);
        let oldest = cover(dir.path(), "oldest", 100 * MB, 300);
        let older = cover(dir.path(), "older", 100 * MB, 200);
        let newer = cover(dir.path(), "newer", 200 * MB, 100);
        let unrelated = dir.path().join("cache.partial");
        file(&unrelated, 30 * MB, 500);
        // 542 MB: 500 MB of covers, 12 MB of copies and 30 MB of other files.
        prune_artwork(dir.path(), &current[0]);
        let exists = |group: &[PathBuf]| group.iter().map(|p| p.exists()).collect::<Vec<_>>();
        assert_eq!(
            exists(&current),
            [true; 4],
            "the current cover is never evicted"
        );
        assert_eq!(exists(&oldest), [false; 4]);
        assert_eq!(
            exists(&older),
            [true; 4],
            "eviction stops once under 480 MB"
        );
        assert_eq!(exists(&newer), [true; 4]);
        assert!(
            unrelated.exists(),
            "only covers and their copies are evicted"
        );
    }

    #[test]
    fn leaves_a_cache_at_the_512_mb_cap_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let old = cover(dir.path(), "old", 300 * MB, 200);
        // Exactly 512 MB including the 6 MB of copies.
        let new = cover(dir.path(), "new", 206 * MB, 100);
        prune_artwork(dir.path(), &new[0]);
        assert!(old.iter().chain(&new).all(|path| path.exists()));
    }
}
