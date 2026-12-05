use crate::{
    artists::{ArtistPageData, ArtistProfile},
    browser::{BrowserView, Facet, NavigatorView},
    listening::ListenReport,
    model::*,
    readings,
    sorting::{self, Scope, SortSpec},
};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter, types::Value};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::Arc,
};

#[derive(Default)]
struct NavigatorIndex(BTreeMap<String, (Facet, HashSet<String>)>);
impl NavigatorIndex {
    fn add(&mut self, key: String, label: &str, detail: &str, track: &Track) {
        if label.trim().is_empty() {
            return;
        }
        let (facet, albums) = self.0.entry(key).or_insert_with(|| {
            (
                Facet {
                    id: label.into(),
                    label: label.into(),
                    ..Default::default()
                },
                HashSet::new(),
            )
        });
        if facet.artwork.is_empty() {
            facet.artwork = track.cover_art.clone();
        }
        if facet.detail.is_empty() {
            facet.detail = detail.into();
        }
        albums.insert(if track.album_id.is_empty() {
            format!("track:{}", track.id)
        } else {
            format!("album:{}", track.album_id)
        });
    }
    fn finish(self) -> Vec<Facet> {
        self.0
            .into_values()
            .map(|(mut facet, albums)| {
                facet.count = albums.len();
                facet
            })
            .collect()
    }
}

#[derive(Clone)]
struct Facets {
    navigator: NavigatorView,
    artists: Vec<String>,
    genres: Vec<String>,
    years: Vec<i32>,
    album_count: usize,
}
pub struct Catalog {
    conn: Connection,
    facets: RefCell<Option<Facets>>,
    revision: u64,
}

#[derive(Clone, Debug, Default)]
pub struct LibraryView {
    pub revision: u64,
    pub sort_fields: Vec<sorting::Field>,
    pub albums: Vec<Arc<Album>>,
    pub browser: BrowserView,
    pub navigator: NavigatorView,
    pub tracks: Vec<Arc<Track>>,
    pub track_count: usize,
    pub album_count: usize,
    pub artists: Vec<String>,
    pub genres: Vec<String>,
    pub years: Vec<i32>,
}

/// Remembers whether an artist label credits a name. A library has far fewer
/// distinct labels than tracks, and a view checks every track several times.
#[derive(Default)]
struct ArtistMatcher(std::sync::Mutex<std::collections::HashMap<(String, String), bool>>);
impl ArtistMatcher {
    fn matches(&self, label: &str, name: &str) -> bool {
        let mut known = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let key = (label.to_string(), name.to_string());
        if let Some(&hit) = known.get(&key) {
            return hit;
        }
        let target = normalize(name);
        let hit = normalize(label) == target
            || split_artist_names(label)
                .iter()
                .any(|part| normalize(part) == target);
        if known.len() >= 50_000 {
            known.clear();
        }
        known.insert(key, hit);
        hit
    }
}
/// The fields of a stored track that the navigator reads. Skipping the rest
/// (paths, contributors, comments and so on) makes building it much cheaper.
#[derive(serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct NavigatorTrack {
    id: String,
    album_id: String,
    artist: String,
    artist_id: String,
    album_artist: String,
    display_album_artist: String,
    display_artist: String,
    artists: Vec<NamedId>,
    album_artists: Vec<NamedId>,
    genre: String,
    genres: Vec<Genre>,
    year: Option<i32>,
    cover_art: String,
}
impl From<NavigatorTrack> for Track {
    fn from(track: NavigatorTrack) -> Self {
        Track {
            id: track.id,
            album_id: track.album_id,
            artist: track.artist,
            artist_id: track.artist_id,
            album_artist: track.album_artist,
            display_album_artist: track.display_album_artist,
            display_artist: track.display_artist,
            artists: track.artists,
            album_artists: track.album_artists,
            genre: track.genre,
            genres: track.genres,
            year: track.year,
            cover_art: track.cover_art,
            ..Default::default()
        }
    }
}

/// Just the artist credits of a stored track or album.
#[derive(serde::Deserialize)]
struct Credits {
    #[serde(default)]
    artists: Option<Vec<Credit>>,
    #[serde(default, rename = "albumArtists")]
    album_artists: Option<Vec<Credit>>,
}
#[derive(serde::Deserialize)]
struct Credit {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

impl Catalog {
    pub fn open(path: &Path) -> Result<Self> {
        Self::from_connection(Connection::open(path)?)
    }
    pub fn memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }
    fn from_connection(conn: Connection) -> Result<Self> {
        conn.create_scalar_function(
            "label_matches",
            2,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            |context| {
                let label = context.get::<Option<String>>(0)?.unwrap_or_default();
                let target = context.get::<String>(1)?;
                Ok(!label.trim().is_empty() && normalize(label.trim()) == normalize(target.trim()))
            },
        )?;
        // reading_rank(text, word, typing): how well the folded search word
        // spells part of the text through kana and Chinese character
        // readings, 1 best; 0 when it doesn't. See readings::rank.
        conn.create_scalar_function(
            "reading_rank",
            3,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            |context| {
                let text = context.get_raw(0).as_str().unwrap_or_default();
                let word = context.get_raw(1).as_str().unwrap_or_default();
                let typing = context.get::<bool>(2)?;
                Ok(readings::rank(text, word, typing).unwrap_or(0))
            },
        )?;
        conn.create_scalar_function(
            "shuffle_key",
            2,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            |context| {
                let seed = context.get::<i64>(0)? as u64;
                let id = context.get::<Option<String>>(1)?.unwrap_or_default();
                Ok(sorting::shuffle_key(seed, &id))
            },
        )?;
        let matcher = Arc::new(ArtistMatcher::default());
        let names = matcher.clone();
        conn.create_scalar_function(
            "artist_matches",
            2,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            move |context| {
                let label = context.get::<String>(0)?;
                let name = context.get::<String>(1)?;
                Ok(names.matches(&label, &name))
            },
        )?;
        // credits_match(data, which, name, id): whether a track or album's
        // `artists` (which=1), `albumArtists` (2) or either (3) credit `name`, or
        // the artist ID `id` when it is not empty. Reads only those lists, which
        // is much cheaper than SQLite's json_each over the whole document.
        conn.create_scalar_function(
            "credits_match",
            4,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
            move |context| {
                let data = context.get_raw(0).as_str().unwrap_or_default();
                let which = context.get::<i64>(1)?;
                let name = context.get::<String>(2)?;
                let id = context.get::<String>(3)?;
                let Ok(credits) = serde_json::from_str::<Credits>(data) else {
                    return Ok(false);
                };
                let lists = [
                    (which & 1 != 0).then_some(credits.artists),
                    (which & 2 != 0).then_some(credits.album_artists),
                ];
                Ok(lists
                    .into_iter()
                    .flatten()
                    .flatten()
                    .flatten()
                    .any(|credit| {
                        (!id.is_empty() && credit.id.as_deref() == Some(id.as_str()))
                            || credit
                                .name
                                .as_deref()
                                .is_some_and(|label| matcher.matches(label, &name))
                    }))
            },
        )?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;
            -- Sorts and GROUP BYs stay in memory instead of spilling to temp files, and
            -- reads come straight from the OS file cache rather than through pread.
            PRAGMA temp_store=MEMORY; PRAGMA mmap_size=268435456;
            CREATE TABLE IF NOT EXISTS tracks (
                rowid INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE, album_id TEXT NOT NULL,
                title TEXT NOT NULL, artist TEXT NOT NULL, album_artist TEXT NOT NULL,
                album TEXT NOT NULL, genre TEXT NOT NULL, year INTEGER, disc INTEGER, track INTEGER,
                duration REAL NOT NULL, format TEXT NOT NULL, starred INTEGER NOT NULL,
                rating INTEGER NOT NULL, plays INTEGER NOT NULL, search TEXT NOT NULL,
                generation INTEGER NOT NULL, data TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS tracks_album ON tracks(album_id,disc,track);
            CREATE INDEX IF NOT EXISTS tracks_album_sort ON tracks(album COLLATE NOCASE,album_id,disc,track,id);
            CREATE INDEX IF NOT EXISTS tracks_title_sort ON tracks(title COLLATE NOCASE,album_id,disc,track,id);
            CREATE INDEX IF NOT EXISTS tracks_artist_sort ON tracks(artist COLLATE NOCASE,album_id,disc,track,id);
            CREATE INDEX IF NOT EXISTS tracks_artist ON tracks(artist);
            CREATE INDEX IF NOT EXISTS tracks_year ON tracks(year);
            CREATE INDEX IF NOT EXISTS tracks_starred ON tracks(starred);
            -- Lets the album browser pick each album's cover without parsing every track's JSON.
            CREATE INDEX IF NOT EXISTS tracks_cover ON tracks(album_id,json_extract(data,'$.coverArt'));
            CREATE TABLE IF NOT EXISTS albums (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, artist TEXT NOT NULL,
                year INTEGER, genre TEXT NOT NULL, generation INTEGER NOT NULL, data TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS albums_name ON albums(name);
            CREATE INDEX IF NOT EXISTS albums_artist ON albums(artist);
            CREATE TABLE IF NOT EXISTS state (key TEXT PRIMARY KEY, data TEXT NOT NULL);
            -- Other spellings of Japanese and Chinese artist names, looked up online.
            -- name is normalised; aliases are normalised, one per line, empty when
            -- nothing was found; checked is when, in Unix seconds.
            CREATE TABLE IF NOT EXISTS name_aliases (name TEXT PRIMARY KEY, display TEXT NOT NULL, aliases TEXT NOT NULL, checked INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS artist_profiles (key TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS listen_submissions (id TEXT PRIMARY KEY, track_id TEXT NOT NULL, started_ms INTEGER NOT NULL, state TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS playlists (id TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS tag_edit_heads (edit INTEGER PRIMARY KEY, length INTEGER NOT NULL, head BLOB NOT NULL);
            CREATE TABLE IF NOT EXISTS tag_edits (id INTEGER PRIMARY KEY, job INTEGER NOT NULL, track_id TEXT NOT NULL, path TEXT NOT NULL, file TEXT NOT NULL, title TEXT NOT NULL, before TEXT NOT NULL, after TEXT NOT NULL, starred INTEGER NOT NULL, rating INTEGER, state TEXT NOT NULL, created INTEGER NOT NULL);
            CREATE VIRTUAL TABLE IF NOT EXISTS track_search USING fts5(search, content='tracks', content_rowid='rowid', tokenize='trigram');
            CREATE TRIGGER IF NOT EXISTS tracks_ai AFTER INSERT ON tracks BEGIN
                INSERT INTO track_search(rowid,search) VALUES (new.rowid,new.search); END;
            CREATE TRIGGER IF NOT EXISTS tracks_ad AFTER DELETE ON tracks BEGIN
                INSERT INTO track_search(track_search,rowid,search) VALUES('delete',old.rowid,old.search); END;
            CREATE TRIGGER IF NOT EXISTS tracks_au AFTER UPDATE ON tracks BEGIN
                INSERT INTO track_search(track_search,rowid,search) VALUES('delete',old.rowid,old.search);
                INSERT INTO track_search(rowid,search) VALUES(new.rowid,new.search); END;
            PRAGMA user_version=1;")?;
        sorting::initialize(&conn)?;
        Ok(Self {
            conn,
            facets: RefCell::new(None),
            revision: 0,
        })
    }
    pub fn put_tracks(&mut self, tracks: &[Track], generation: i64) -> Result<()> {
        let aliases = self.name_aliases()?;
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached("INSERT INTO tracks
                (id,album_id,title,artist,album_artist,album,genre,year,disc,track,duration,format,starred,rating,plays,search,generation,data)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)
                ON CONFLICT(id) DO UPDATE SET album_id=excluded.album_id,title=excluded.title,artist=excluded.artist,
                album_artist=excluded.album_artist,album=excluded.album,genre=excluded.genre,year=excluded.year,
                disc=excluded.disc,track=excluded.track,duration=excluded.duration,format=excluded.format,
                starred=excluded.starred,rating=excluded.rating,plays=excluded.plays,search=excluded.search,generation=excluded.generation,data=excluded.data")?;
            let mut albums = tx.prepare_cached("INSERT INTO albums(id,name,artist,year,genre,generation,data) VALUES(?1,?2,?3,?4,?5,?6,?7)
                ON CONFLICT(id) DO UPDATE SET generation=excluded.generation")?;
            let mut sort_album_ids = HashSet::new();
            for track in tracks {
                if track.id.is_empty() {
                    anyhow::bail!("Server returned a track without an ID");
                }
                let genre = track.genres_label();
                let search = search_text(track, &aliases);
                stmt.execute(params![
                    track.id,
                    track.album_id,
                    track.title,
                    track.artist_label(),
                    track.album_artist_label(),
                    track.album,
                    genre,
                    track.year,
                    track.disc_number,
                    track.track,
                    track.duration,
                    track.suffix,
                    track.starred.is_some(),
                    track.user_rating.unwrap_or(0),
                    track.play_count.unwrap_or(0),
                    search,
                    generation,
                    serde_json::to_string(track)?
                ])?;
                sorting::put_track(&tx, track)?;
                if !track.album_id.is_empty() {
                    let credits = track.album_artist_credits();
                    let album = Album {
                        id: track.album_id.clone(),
                        name: track.album.clone(),
                        artist: track.album_artist_label().into(),
                        artist_id: if credits.len() == 1 {
                            credits[0].id.clone()
                        } else {
                            String::new()
                        },
                        artists: track.album_artists.clone(),
                        cover_art: track.cover_art.clone(),
                        year: track.year,
                        genre: genre.clone(),
                        ..Default::default()
                    };
                    albums.execute(params![
                        album.id,
                        album.name,
                        album.artist,
                        album.year,
                        album.genre,
                        generation,
                        serde_json::to_string(&album)?
                    ])?;
                    // Preserve authoritative album values when a track creates a placeholder.
                    if sort_album_ids.insert(album.id.clone()) {
                        let data: String =
                            tx.query_row("SELECT data FROM albums WHERE id=?", [&album.id], |r| {
                                r.get(0)
                            })?;
                        sorting::put_album(&tx, &serde_json::from_str(&data)?)?;
                    }
                }
            }
        }
        tx.commit()?;
        self.revision += 1;
        *self.facets.borrow_mut() = None;
        Ok(())
    }
    pub fn put_albums(&mut self, albums: &[Album], generation: i64) -> Result<()> {
        let tx = self.conn.transaction()?;
        for a in albums {
            if a.id.is_empty() {
                anyhow::bail!("Server returned an album without an ID");
            }
            tx.execute("INSERT INTO albums(id,name,artist,year,genre,generation,data) VALUES(?1,?2,?3,?4,?5,?6,?7)
                ON CONFLICT(id) DO UPDATE SET name=excluded.name,artist=excluded.artist,year=excluded.year,genre=excluded.genre,generation=excluded.generation,data=excluded.data",
                params![a.id,a.name,a.artist,a.year,a.genre,generation,serde_json::to_string(a)?])?;
            sorting::put_album(&tx, a)?;
        }
        tx.commit()?;
        self.revision += 1;
        *self.facets.borrow_mut() = None;
        Ok(())
    }
    pub fn album(&self, id: &str) -> Result<Option<Arc<Album>>> {
        self.conn
            .query_row("SELECT data FROM albums WHERE id=?", [id], |row| {
                row.get::<_, String>(0)
            })
            .optional()?
            .map(|data| Ok(Arc::new(serde_json::from_str(&data)?)))
            .transpose()
    }
    /// Patch annotations without changing sync ownership, release metadata, or songs.
    pub fn update_album_feedback(
        &mut self,
        id: &str,
        favorite: Option<bool>,
        rating: Option<u8>,
    ) -> Result<Option<Arc<Album>>> {
        let Some(old) = self.album(id)? else {
            return Ok(None);
        };
        let mut album = (*old).clone();
        if let Some(favorite) = favorite {
            album.starred = favorite.then(|| chrono::Utc::now().to_rfc3339());
        }
        if let Some(rating) = rating {
            album.user_rating = Some(rating.min(5));
        }
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE albums SET data=?1 WHERE id=?2",
            params![serde_json::to_string(&album)?, id],
        )?;
        sorting::put_album(&tx, &album)?;
        tx.commit()?;
        self.revision += 1;
        Ok(Some(Arc::new(album)))
    }
    // Only called after every required server page succeeded. Partial syncs never delete.
    pub fn finish_sync(&mut self, generation: i64) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM tracks WHERE generation != ?1", [generation])?;
        tx.execute("DELETE FROM albums WHERE generation != ?1", [generation])?;
        tx.commit()?;
        self.revision += 1;
        *self.facets.borrow_mut() = None;
        Ok(())
    }

    pub(crate) fn remove_deleted_album(&mut self, id: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM tracks WHERE album_id=?1", [id])?;
        tx.execute("DELETE FROM albums WHERE id=?1", [id])?;
        tx.commit()?;
        self.revision += 1;
        *self.facets.borrow_mut() = None;
        Ok(())
    }
    /// Japanese and Chinese artist names whose other spellings are due a
    /// lookup at `now` (Unix seconds): never looked up, found nothing a month
    /// ago, or found something half a year ago.
    pub fn names_to_look_up(&self, now: i64) -> Result<Vec<String>> {
        let mut due_at = HashMap::new();
        let mut statement = self
            .conn
            .prepare("SELECT name, aliases != '', checked FROM name_aliases")?;
        for row in statement.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })? {
            let (name, found, checked) = row?;
            due_at.insert(name, checked + if found { 180 } else { 30 } * 86_400);
        }
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT artist FROM tracks UNION SELECT DISTINCT album_artist FROM tracks",
        )?;
        let mut due = Vec::new();
        let mut seen = HashSet::new();
        for label in statement.query_map([], |r| r.get::<_, String>(0))? {
            for name in credit_names(&label?) {
                let key = normalize(&name);
                if seen.insert(key.clone()) && due_at.get(&key).is_none_or(|at| *at <= now) {
                    due.push(name);
                }
            }
        }
        Ok(due)
    }

    /// Records what a lookup found for each name, an empty list meaning
    /// nothing, and makes the found spellings searchable.
    pub fn save_name_aliases(&mut self, found: &[(String, Vec<String>)], now: i64) -> Result<()> {
        let tx = self.conn.transaction()?;
        let mut changed = Vec::new();
        for (name, aliases) in found {
            let key = normalize(name.trim());
            let mut spellings: Vec<String> = aliases
                .iter()
                .map(|alias| normalize(alias.trim()))
                .filter(|alias| !alias.is_empty() && *alias != key)
                .collect();
            spellings.sort();
            spellings.dedup();
            tx.execute(
                "INSERT INTO name_aliases(name,display,aliases,checked) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(name) DO UPDATE SET display=excluded.display,aliases=excluded.aliases,checked=excluded.checked",
                params![key, name.trim(), spellings.join("\n"), now],
            )?;
            if !spellings.is_empty() {
                changed.push(key);
            }
        }
        tx.commit()?;
        if changed.is_empty() {
            return Ok(());
        }
        let aliases = self.name_aliases()?;
        let tx = self.conn.transaction()?;
        {
            let mut select =
                tx.prepare("SELECT rowid, data FROM tracks WHERE instr(search, ?1) > 0")?;
            let mut update =
                tx.prepare("UPDATE tracks SET search=?2 WHERE rowid=?1 AND search!=?2")?;
            let mut done = HashSet::new();
            for key in changed {
                let rows = select
                    .query_map([&key], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for (rowid, data) in rows {
                    if done.insert(rowid) {
                        let track: Track = serde_json::from_str(&data)?;
                        update.execute(params![rowid, search_text(&track, &aliases)])?;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Found spellings by normalised name, one per line.
    fn name_aliases(&self) -> Result<HashMap<String, String>> {
        let mut statement = self
            .conn
            .prepare("SELECT name, aliases FROM name_aliases WHERE aliases != ''")?;
        Ok(statement
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn count(&self) -> Result<usize> {
        Ok(self
            .conn
            .query_row("SELECT count(*) FROM tracks", [], |r| r.get(0))?)
    }
    pub fn album_count(&self) -> Result<usize> {
        Ok(self
            .conn
            .query_row("SELECT count(*) FROM albums", [], |r| r.get(0))?)
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    fn filters(query: &LibraryQuery) -> (String, Vec<Value>) {
        let mut sql = " WHERE 1=1".to_string();
        let mut values = Vec::new();
        if let Some(condition) = Search::new(&query.text).condition(&mut values) {
            sql.push_str(" AND ");
            sql.push_str(&condition);
        }
        if !query.artist.is_empty() {
            sql.push_str(
                " AND (artist_matches(tracks.artist,?) OR artist_matches(tracks.album_artist,?))",
            );
            values.extend([
                Value::Text(query.artist.clone()),
                Value::Text(query.artist.clone()),
            ]);
        }
        if !query.performer.is_empty() {
            sql.push_str(
                " AND (artist_matches(tracks.artist,?) OR credits_match(tracks.data,1,?,''))",
            );
            values.extend([
                Value::Text(query.performer.clone()),
                Value::Text(query.performer.clone()),
            ]);
        }
        if !query.genre.is_empty() {
            sql.push_str(" AND instr(' · ' || tracks.genre || ' · ',' · ' || ? || ' · ')>0");
            values.push(Value::Text(query.genre.clone()));
        }
        if !query.selection.genres.is_empty() {
            sql.push_str(" AND (");
            for (index, genre) in query.selection.genres.iter().enumerate() {
                if index > 0 {
                    sql.push_str(" OR ");
                }
                sql.push_str("instr(' · ' || tracks.genre || ' · ',' · ' || ? || ' · ')>0");
                values.push(Value::Text(genre.clone()));
            }
            sql.push(')');
        }
        if !query.selection.artists.is_empty() {
            sql.push_str(" AND (");
            for (index, artist) in query.selection.artists.iter().enumerate() {
                if index > 0 {
                    sql.push_str(" OR ");
                }
                sql.push_str(
                    "(artist_matches(tracks.album_artist,?) OR credits_match(tracks.data,2,?,''))",
                );
                values.push(Value::Text(artist.clone()));
                values.push(Value::Text(artist.clone()));
            }
            sql.push(')');
        }
        if !query.selection.albums.is_empty() {
            sql.push_str(" AND tracks.album_id IN (");
            sql.push_str(&vec!["?"; query.selection.albums.len()].join(","));
            sql.push(')');
            values.extend(query.selection.albums.iter().cloned().map(Value::Text));
        }
        if let Some(year) = query.year {
            sql.push_str(" AND tracks.year=?");
            values.push(Value::Integer(year as i64));
        }
        if !query.record_label.trim().is_empty() {
            sql.push_str(" AND tracks.album_id IN (SELECT label_album.id FROM albums label_album WHERE EXISTS (SELECT 1 FROM json_each(label_album.data,'$.recordLabels') record_label WHERE label_matches(json_extract(record_label.value,'$.name'),?)))");
            values.push(Value::Text(query.record_label.trim().into()));
        }
        if query.favorites {
            let albums = query
                .ordering
                .as_ref()
                .is_some_and(|sort| sort.scope == Scope::Albums);
            let filter = &query.favorite_filter;
            let mut rules = Vec::new();
            // With no rule enabled, hearts alone keep the page from listing everything.
            if filter.hearted || filter.min_rating == 0 {
                rules.push(if albums {
                    "(tracks.starred=1 OR tracks.album_id IN (SELECT id FROM albums WHERE json_extract(data,'$.starred') IS NOT NULL))"
                } else {
                    "tracks.starred=1"
                });
            }
            if filter.min_rating > 0 {
                let rating = i64::from(filter.min_rating.min(5));
                if albums {
                    rules.push("(tracks.rating>=? OR tracks.album_id IN (SELECT id FROM albums WHERE coalesce(json_extract(data,'$.userRating'),0)>=?))");
                    values.extend([Value::Integer(rating), Value::Integer(rating)]);
                } else {
                    rules.push("tracks.rating>=?");
                    values.push(Value::Integer(rating));
                }
            }
            sql.push_str(" AND (");
            sql.push_str(&rules.join(if filter.match_all { " AND " } else { " OR " }));
            sql.push(')');
        }
        (sql, values)
    }
    /// Track order for `query`; ranked searches read their rank from the
    /// table `materialize` filled.
    fn order(query: &LibraryQuery) -> String {
        let spec = query
            .ordering
            .clone()
            .unwrap_or_else(|| SortSpec::legacy(query.sort, query.descending, Scope::Tracks));
        let order = sorting::order(&spec, true);
        if Self::ranked(query) {
            rank_first(
                &order,
                "(SELECT tier FROM temp.view_rows WHERE id=tracks.rowid)",
            )
        } else {
            order
        }
    }
    pub fn tracks(
        &self,
        query: &LibraryQuery,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Arc<Track>>> {
        let (filter, values) = self.prepared(query)?;
        self.tracks_where(query, &filter, values, offset, limit)
    }
    fn tracks_where(
        &self,
        query: &LibraryQuery,
        filter: &str,
        mut values: Vec<Value>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Arc<Track>>> {
        let sql = format!(
            "SELECT tracks.data FROM tracks{}{filter}{} LIMIT ? OFFSET ?",
            sorting::TRACK_JOINS,
            Self::order(query)
        );
        values.push(Value::Integer(limit as i64));
        values.push(Value::Integer(offset as i64));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values), |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(Arc::new(serde_json::from_str(&r?)?)))
            .collect()
    }
    pub fn matching_ids(&self, query: &LibraryQuery) -> Result<Vec<String>> {
        let (filter, values) = self.prepared(query)?;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT tracks.id FROM tracks{}{filter}{}",
            sorting::TRACK_JOINS,
            Self::order(query)
        ))?;
        Ok(stmt
            .query_map(params_from_iter(values), |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
    /// Filters that call back into Rust or parse each track's JSON. A view runs
    /// its filter in several queries, so these are worked out once up front.
    fn costly(query: &LibraryQuery) -> bool {
        Self::ranked(query)
            || !query.artist.is_empty()
            || !query.performer.is_empty()
            || !query.selection.artists.is_empty()
            || !query.record_label.trim().is_empty()
    }
    /// Whether search words may match through readings, which rank after
    /// tracks that match every word as written.
    fn ranked(query: &LibraryQuery) -> bool {
        Search::new(&query.text).ranked()
    }
    /// Stores the tracks matching `query` in a temporary in-memory table, with
    /// their rank (see `Search::rank`), and returns a filter that reads from it.
    fn materialize(&self, query: &LibraryQuery) -> Result<(String, Vec<Value>)> {
        let (filter, filter_values) = Self::filters(query);
        let mut values = Vec::new();
        let tier = Search::new(&query.text)
            .rank(&mut values)
            .unwrap_or_else(|| "0".into());
        values.extend(filter_values);
        self.conn.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS view_rows(id INTEGER PRIMARY KEY, tier INTEGER NOT NULL); DELETE FROM temp.view_rows;",
        )?;
        self.conn.execute(
            &format!("INSERT INTO temp.view_rows SELECT tracks.rowid, {tier} FROM tracks{filter}"),
            params_from_iter(values),
        )?;
        Ok((
            " WHERE tracks.rowid IN (SELECT id FROM temp.view_rows)".into(),
            Vec::new(),
        ))
    }
    /// The filter for `query`, worked out once up front when it is costly.
    fn prepared(&self, query: &LibraryQuery) -> Result<(String, Vec<Value>)> {
        if Self::costly(query) {
            self.materialize(query)
        } else {
            Ok(Self::filters(query))
        }
    }
    pub fn view(&self, query: &LibraryQuery) -> Result<LibraryView> {
        let (filter, values) = self.prepared(query)?;
        let track_count = self.conn.query_row(
            &format!("SELECT count(*) FROM tracks{filter}"),
            params_from_iter(values.clone()),
            |r| r.get(0),
        )?;
        let spec = query
            .ordering
            .clone()
            .unwrap_or_else(|| SortSpec::legacy(query.sort, query.descending, Scope::Albums))
            .validated(Scope::Albums);
        let mut order = sorting::order(&spec, false);
        if Self::ranked(query) {
            order = rank_first(
                &order,
                "(SELECT min(v.tier) FROM temp.view_rows v JOIN tracks t ON t.rowid=v.id WHERE t.album_id=albums.id)",
            );
        }
        let mut stmt = self.conn.prepare(&format!("SELECT albums.data FROM albums{} WHERE albums.id IN (SELECT DISTINCT album_id FROM tracks{filter}){order}", sorting::ALBUM_JOINS))?;
        let albums = stmt
            .query_map(params_from_iter(values.clone()), |r| r.get::<_, String>(0))?
            .map(|r| Ok(Arc::new(serde_json::from_str(&r?)?)))
            .collect::<Result<Vec<_>>>()?;
        let facets = self.facets()?;
        let browser = self.browser_view_with(query, Some((&filter, &values)))?;
        let tracks = self.tracks_where(query, &filter, values, 0, 500)?;
        Ok(LibraryView {
            revision: self.revision,
            sort_fields: sorting::available(
                &self.conn,
                query
                    .ordering
                    .as_ref()
                    .map_or(Scope::Albums, |spec| spec.scope),
            )?,
            albums,
            browser,
            navigator: facets.navigator,
            tracks,
            track_count,
            album_count: facets.album_count,
            artists: facets.artists,
            genres: facets.genres,
            years: facets.years,
        })
    }
    pub fn browser_view(&self, query: &LibraryQuery) -> Result<BrowserView> {
        self.browser_view_with(query, None)
    }
    /// `matching` is the filter for `query` itself when the caller already has
    /// it. The album column uses the same filter unless albums are selected.
    fn browser_view_with(
        &self,
        query: &LibraryQuery,
        matching: Option<(&str, &[Value])>,
    ) -> Result<BrowserView> {
        let mut upstream = query.clone();
        upstream.selection = Default::default();
        upstream.artist.clear();
        upstream.genre.clear();
        let (filter, values) = Self::filters(&upstream);
        let mut statement = self.conn.prepare(&format!(
            "SELECT genre,count(*) FROM tracks{filter} GROUP BY genre"
        ))?;
        let rows = statement.query_map(params_from_iter(values), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, usize>(1)?))
        })?;
        let mut counts = std::collections::BTreeMap::<String, usize>::new();
        for row in rows {
            let (genres, count) = row?;
            for genre in genres.split(" · ").filter(|s| !s.is_empty()) {
                *counts.entry(genre.into()).or_default() += count;
            }
        }
        let genres = counts
            .into_iter()
            .map(|(name, count)| Facet {
                id: name.clone(),
                label: name,
                count,
                ..Default::default()
            })
            .collect();
        upstream.selection.genres = query.selection.genres.clone();
        if !query.genre.is_empty() {
            upstream.genre = query.genre.clone();
        }
        let (filter, values) = Self::filters(&upstream);
        // Keep one representative per credit set so guests on later tracks are seen:
        // artist and artistId determine the fallback ID, and albumArtists holds structured credits.
        let mut statement = self.conn.prepare(&format!(
            "SELECT picked.data, groups.album_id
             FROM (
                 SELECT min(id) AS id, album_artist, album_id
                 FROM tracks{filter}
                 AND tracks.album_artist!=''
                 GROUP BY album_artist, album_id, artist,
                          jsonb_extract(data,'$.artistId','$.albumArtists')
             ) groups
             JOIN tracks picked ON picked.id=groups.id
             ORDER BY groups.album_artist, groups.album_id, groups.id"
        ))?;
        let rows = statement.query_map(params_from_iter(values), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut artist_groups =
            std::collections::BTreeMap::<String, (Facet, std::collections::HashSet<String>)>::new();
        for row in rows {
            let (data, album_id) = row?;
            let track: Track = serde_json::from_str(&data)?;
            for credit in track.album_artist_credits() {
                let (facet, albums) =
                    artist_groups
                        .entry(normalize(&credit.name))
                        .or_insert_with(|| {
                            (
                                Facet {
                                    id: credit.name.clone(),
                                    label: credit.name.clone(),
                                    artwork: track.cover_art.clone(),
                                    detail: credit.id.clone(),
                                    ..Default::default()
                                },
                                std::collections::HashSet::new(),
                            )
                        });
                if facet.detail.is_empty() {
                    facet.detail = credit.id;
                }
                if facet.artwork.is_empty() {
                    facet.artwork = track.cover_art.clone();
                }
                albums.insert(album_id.clone());
            }
        }
        let artists = artist_groups
            .into_values()
            .map(|(mut facet, albums)| {
                facet.count = albums.len();
                facet
            })
            .collect();
        upstream.selection.artists = query.selection.artists.clone();
        upstream.artist = query.artist.clone();
        let (filter, values) = match matching {
            Some((filter, values)) if query.selection.albums.is_empty() => {
                (filter.to_string(), values.to_vec())
            }
            _ => Self::filters(&upstream),
        };
        let mut statement=self.conn.prepare(&format!("SELECT album_id,album,count(*),min(json_extract(data,'$.coverArt')),album_artist FROM tracks{filter} GROUP BY album_id ORDER BY album COLLATE NOCASE"))?;
        let albums = statement
            .query_map(params_from_iter(values), |r| {
                Ok(Facet {
                    id: r.get(0)?,
                    label: r.get(1)?,
                    count: r.get(2)?,
                    artwork: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    detail: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(BrowserView {
            genres,
            artists,
            albums,
        })
    }
    pub fn album_tracks_matching(&self, query: &LibraryQuery, id: &str) -> Result<Vec<Arc<Track>>> {
        let mut query = query.clone();
        let scope = query
            .ordering
            .as_ref()
            .map_or(Scope::Tracks, |sort| sort.scope);
        query.selection.albums = vec![id.into()];
        query.sort = Sort::Album;
        query.descending = false;
        query.ordering = Some(SortSpec::legacy(Sort::Album, false, scope));
        self.tracks(&query, 0, i64::MAX as usize)
    }
    fn facets(&self) -> Result<Facets> {
        if let Some(facets) = self.facets.borrow().as_ref() {
            return Ok(facets.clone());
        }
        let mut artists = self.strings(
            "SELECT DISTINCT artist FROM albums WHERE artist!='' ORDER BY artist COLLATE NOCASE",
        )?.into_iter().flat_map(|artist| split_artist_names(&artist)).collect::<Vec<_>>();
        artists.sort_by_key(|artist| normalize(artist));
        artists.dedup_by(|left, right| normalize(left) == normalize(right));
        let genre_strings =
            self.strings("SELECT DISTINCT genre FROM tracks WHERE genre!='' ORDER BY genre")?;
        let mut genres = genre_strings
            .iter()
            .flat_map(|s| s.split(" · ").map(str::to_string))
            .collect::<Vec<_>>();
        genres.sort();
        genres.dedup();
        let mut years_stmt = self.conn.prepare(
            "SELECT DISTINCT year FROM tracks WHERE year IS NOT NULL ORDER BY year DESC",
        )?;
        let years = years_stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let album_count = self.album_count()?;
        let facets = Facets {
            navigator: self.navigator_view()?,
            artists,
            genres,
            years,
            album_count,
        };
        *self.facets.borrow_mut() = Some(facets.clone());
        Ok(facets)
    }
    fn navigator_view(&self) -> Result<NavigatorView> {
        let mut artists = NavigatorIndex::default();
        let mut album_artists = NavigatorIndex::default();
        let mut genres = NavigatorIndex::default();
        let mut years = NavigatorIndex::default();
        let mut statement = self.conn.prepare("SELECT data FROM tracks ORDER BY id")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        // The same few hundred names recur across thousands of tracks.
        let mut keys = std::collections::HashMap::<String, String>::new();
        let mut key = |name: &str| {
            keys.entry(name.to_string())
                .or_insert_with(|| normalize(name))
                .clone()
        };
        for row in rows {
            let track: Track = serde_json::from_str::<NavigatorTrack>(&row?)?.into();
            for credit in track.artist_credits() {
                artists.add(key(&credit.name), &credit.name, &credit.id, &track);
            }
            for credit in track.album_artist_credits() {
                album_artists.add(key(&credit.name), &credit.name, &credit.id, &track);
            }
            for genre in track
                .genres_label()
                .split(" · ")
                .filter(|name| !name.is_empty())
            {
                genres.add(genre.into(), genre, "", &track);
            }
            if let Some(year) = track.year {
                let label = year.to_string();
                years.add(label.clone(), &label, "", &track);
            }
        }
        let mut years = years.finish();
        years.sort_by_key(|facet| std::cmp::Reverse(facet.id.parse::<i32>().unwrap_or_default()));
        Ok(NavigatorView {
            artists: artists.finish(),
            album_artists: album_artists.finish(),
            genres: genres.finish(),
            years,
        })
    }
    fn strings(&self, sql: &str) -> Result<Vec<String>> {
        Ok(self
            .conn
            .prepare(sql)?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn album_tracks(&self, id: &str) -> Result<Vec<Arc<Track>>> {
        let mut stmt = self.conn.prepare(
            "SELECT data FROM tracks WHERE album_id=? ORDER BY coalesce(disc,1),track,title",
        )?;
        stmt.query_map([id], |r| r.get::<_, String>(0))?
            .map(|r| Ok(Arc::new(serde_json::from_str(&r?)?)))
            .collect()
    }
    pub fn artist_releases(&self, name: &str, id: &str) -> Result<Vec<Arc<Album>>> {
        let mut statement = self.conn.prepare(
            "SELECT a.data FROM albums a WHERE artist_matches(a.artist,?1)
             OR (?2!='' AND json_extract(a.data,'$.artistId')=?2)
             OR credits_match(a.data,1,?1,?2)
             OR EXISTS (SELECT 1 FROM tracks t WHERE t.album_id=a.id AND (
                artist_matches(t.album_artist,?1) OR credits_match(t.data,2,?1,?2)))
             ORDER BY a.year DESC,a.name COLLATE NOCASE,a.id",
        )?;
        statement
            .query_map(params![name, id], |row| row.get::<_, String>(0))?
            .map(|row| Ok(Arc::new(serde_json::from_str(&row?)?)))
            .collect()
    }
    /// MusicBrainz release IDs of every album in the library.
    pub fn release_ids(&self) -> Result<std::collections::HashSet<String>> {
        let mut statement = self.conn.prepare(
            "SELECT json_extract(data,'$.musicBrainzId') FROM albums
             WHERE coalesce(json_extract(data,'$.musicBrainzId'),'')!=''",
        )?;
        Ok(statement
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn artist_tracks(&self, name: &str, id: &str) -> Result<Vec<Arc<Track>>> {
        let mut statement = self.conn.prepare("SELECT data FROM tracks WHERE artist_matches(artist,?1) OR artist_matches(album_artist,?1)
            OR credits_match(tracks.data,3,?1,?2)")?;
        statement
            .query_map(params![name, id], |row| row.get::<_, String>(0))?
            .map(|row| Ok(Arc::new(serde_json::from_str(&row?)?)))
            .collect()
    }
    fn tracks_for_albums(&self, ids: &[String]) -> Result<Vec<Arc<Track>>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut statement = self.conn.prepare(
            "SELECT data FROM tracks WHERE album_id IN (SELECT value FROM json_each(?1)) ORDER BY disc,track,title,id",
        )?;
        statement
            .query_map([serde_json::to_string(ids)?], |row| row.get::<_, String>(0))?
            .map(|row| Ok(Arc::new(serde_json::from_str(&row?)?)))
            .collect()
    }
    pub fn artist_page(&self, name: &str, id: &str) -> Result<ArtistPageData> {
        let albums = self.artist_releases(name, id)?;
        let album_ids = albums
            .iter()
            .map(|album| album.id.clone())
            .collect::<Vec<_>>();
        let tracks = self.tracks_for_albums(&album_ids)?;
        let artist_tracks = self.artist_tracks(name, id)?;
        let mut most_played = artist_tracks.clone();
        most_played.retain(|track| track.play_count.unwrap_or(0) > 0);
        most_played.sort_by(|a, b| {
            b.play_count
                .unwrap_or(0)
                .cmp(&a.play_count.unwrap_or(0))
                .then_with(|| normalize(&a.title).cmp(&normalize(&b.title)))
                .then_with(|| a.id.cmp(&b.id))
        });
        most_played.truncate(10);
        let release_ids = albums
            .iter()
            .map(|album| album.id.as_str())
            .collect::<HashSet<_>>();
        let mut counts = BTreeMap::<String, (String, HashSet<String>)>::new();
        for (album_id, genres) in albums
            .iter()
            .map(|album| (album.id.as_str(), album.genre.clone()))
            .chain(
                artist_tracks
                    .iter()
                    .filter(|track| release_ids.contains(track.album_id.as_str()))
                    .map(|track| (track.album_id.as_str(), track.genres_label())),
            )
        {
            for genre in genres.split(" · ").filter(|genre| !genre.is_empty()) {
                counts
                    .entry(normalize(genre))
                    .or_insert_with(|| (genre.into(), HashSet::new()))
                    .1
                    .insert(album_id.into());
            }
        }
        let mut genres = counts
            .into_values()
            .map(|(name, albums)| (name, albums.len()))
            .collect::<Vec<_>>();
        genres.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(ArtistPageData {
            owned_tracks: artist_tracks.len(),
            albums,
            tracks,
            most_played,
            genres: genres.into_iter().take(5).map(|item| item.0).collect(),
        })
    }
    pub fn artist_profile(&self, key: &str) -> Result<Option<ArtistProfile>> {
        let mut statement = self
            .conn
            .prepare("SELECT data FROM artist_profiles WHERE key=?")?;
        let mut rows = statement.query([key])?;
        rows.next()?
            .map(|row| Ok(serde_json::from_str(&row.get::<_, String>(0)?)?))
            .transpose()
    }
    /// Uses primary-key lookups and the cached navigator index; a full track scan
    /// per similar artist made the page wait over a second on large libraries.
    pub fn hydrate_artist_profile(&self, profile: &mut ArtistProfile) -> Result<()> {
        let mut seen = HashSet::new();
        let ids = profile
            .popular
            .iter()
            .filter(|track| seen.insert(track.id.clone()))
            .map(|track| track.id.clone())
            .collect::<Vec<_>>();
        let mut popular = self.by_ids(&ids)?;
        popular.truncate(10);
        profile.popular = popular;
        let mut names = HashSet::new();
        profile.similar.retain(|similar| {
            normalize(&similar.name) != normalize(&profile.name)
                && names.insert(normalize(&similar.name))
        });
        profile.similar.truncate(12);
        if profile.similar.is_empty() {
            return Ok(());
        }
        let navigator = self.facets()?.navigator;
        let credits = navigator.artists.iter().chain(&navigator.album_artists);
        let mut owned_names = HashSet::new();
        let mut owned_ids = HashSet::new();
        for facet in credits {
            owned_names.insert(normalize(&facet.label));
            if !facet.detail.is_empty() {
                owned_ids.insert(facet.detail.as_str());
            }
        }
        for similar in &mut profile.similar {
            similar.in_library = owned_names.contains(&normalize(&similar.name))
                || (!similar.id.is_empty() && owned_ids.contains(similar.id.as_str()));
        }
        Ok(())
    }
    pub fn invalidate_artist_profiles(&self) -> Result<()> {
        self.conn.execute(
            "UPDATE artist_profiles SET data=json_set(data,'$.fetched_ms',0)",
            [],
        )?;
        self.conn.execute(
            "UPDATE state SET data=json_set(data,'$.fetched_ms',0) WHERE key LIKE 'top-songs:%' AND data!='null'",
            [],
        )?;
        Ok(())
    }
    pub fn save_artist_profile(&self, key: &str, profile: &ArtistProfile) -> Result<()> {
        self.conn.execute("INSERT INTO artist_profiles(key,data) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET data=excluded.data", params![key, serde_json::to_string(profile)?])?;
        Ok(())
    }
    pub fn queue_scrobble(&self, report: &ListenReport) -> Result<()> {
        self.conn.execute("INSERT OR IGNORE INTO listen_submissions(id,track_id,started_ms,state) VALUES(?1,?2,?3,'pending')", params![report.id.to_string(), report.track_id, report.started_ms])?;
        Ok(())
    }
    pub fn pending_scrobbles(&self, account: &str) -> Result<Vec<ListenReport>> {
        let mut statement = self.conn.prepare("SELECT id,track_id,started_ms FROM listen_submissions WHERE state='pending' ORDER BY started_ms,id")?;
        Ok(statement
            .query_map([], |row| {
                Ok(ListenReport {
                    id: row.get::<_, String>(0)?.parse().unwrap_or_default(),
                    account: account.into(),
                    track_id: row.get(1)?,
                    started_ms: row.get(2)?,
                    submission: true,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn attempt_scrobble(&self, id: u64) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE listen_submissions SET state='attempted' WHERE id=? AND state='pending'",
            [id.to_string()],
        )? == 1)
    }
    pub fn finish_scrobble(&self, id: u64, confirmed: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE listen_submissions SET state=?1 WHERE id=?2",
            params![
                if confirmed { "confirmed" } else { "uncertain" },
                id.to_string()
            ],
        )?;
        Ok(())
    }
    pub fn refresh_play_count(&mut self, fresh: &Track) -> Result<Option<Arc<Track>>> {
        let Some(old) = self.by_ids(std::slice::from_ref(&fresh.id))?.pop() else {
            return Ok(None);
        };
        let mut track = (*old).clone();
        track.play_count = fresh.play_count;
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE tracks SET plays=?1,data=?2 WHERE id=?3",
            params![
                track.play_count.unwrap_or(0),
                serde_json::to_string(&track)?,
                track.id
            ],
        )?;
        sorting::put_track(&tx, &track)?;
        tx.commit()?;
        self.revision += 1;
        Ok(Some(Arc::new(track)))
    }
    pub fn album_queue_from(&self, track_id: &str) -> Result<Vec<Arc<Track>>> {
        let Some(track) = self.by_ids(&[track_id.into()])?.into_iter().next() else {
            anyhow::bail!("This track is no longer in the library. Refresh and try again.");
        };
        if track.album_id.is_empty() {
            return Ok(vec![track]);
        }
        let tracks = self.album_tracks(&track.album_id)?;
        let start = tracks
            .iter()
            .position(|candidate| candidate.id == track.id)
            .context("Track is missing from its album")?;
        Ok(tracks.into_iter().skip(start).collect())
    }
    pub fn by_ids(&self, ids: &[String]) -> Result<Vec<Arc<Track>>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT data FROM tracks WHERE id=?")?;
        let mut tracks = Vec::with_capacity(ids.len());
        for id in ids {
            let mut rows = stmt.query([id])?;
            if let Some(row) = rows.next()? {
                tracks.push(Arc::new(serde_json::from_str(&row.get::<_, String>(0)?)?));
            }
        }
        Ok(tracks)
    }
    /// Records a file about to be edited, before anything is written.
    pub fn journal_tag_edit(
        &self,
        job: i64,
        track: &Track,
        file: &std::path::Path,
        before: &crate::tags::TagValues,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO tag_edits(job,track_id,path,file,title,before,after,starred,rating,state,created) VALUES(?1,?2,?3,?4,?5,?6,'{}',?7,?8,'pending',?9)",
            params![
                job,
                track.id,
                track.path,
                file.to_string_lossy(),
                track.title,
                serde_json::to_string(before)?,
                track.starred.is_some(),
                track.user_rating,
                chrono::Utc::now().timestamp(),
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }
    /// Keeps the original start of a file a write is about to change in
    /// place, so it can be put back if the write is cut off.
    pub fn keep_tag_head(&self, id: i64, backup: &crate::tags::HeadBackup) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO tag_edit_heads(edit,length,head) VALUES(?1,?2,?3)",
            params![id, backup.length as i64, backup.head],
        )?;
        Ok(())
    }
    pub fn tag_head(&self, id: i64) -> Result<Option<crate::tags::HeadBackup>> {
        Ok(self
            .conn
            .query_row(
                "SELECT length,head FROM tag_edit_heads WHERE edit=?1",
                [id],
                |row| {
                    Ok(crate::tags::HeadBackup {
                        length: row.get::<_, i64>(0)? as u64,
                        head: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }
    pub fn finish_tag_edit(
        &self,
        id: i64,
        after: Option<&crate::tags::TagValues>,
        state: crate::tags::EditState,
    ) -> Result<()> {
        // A finished edit no longer needs the start of its file.
        self.conn
            .execute("DELETE FROM tag_edit_heads WHERE edit=?1", [id])?;
        match after {
            Some(after) => self.conn.execute(
                "UPDATE tag_edits SET after=?1,state=?2 WHERE id=?3",
                params![serde_json::to_string(after)?, state.as_str(), id],
            )?,
            None => self.conn.execute(
                "UPDATE tag_edits SET state=?1 WHERE id=?2",
                params![state.as_str(), id],
            )?,
        };
        Ok(())
    }
    fn tag_edits_where(
        &self,
        filter: &str,
        value: Value,
    ) -> Result<Vec<crate::tags::JournalEntry>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id,job,track_id,path,file,title,before,after,starred,rating,state FROM tag_edits WHERE {filter} ORDER BY id"
        ))?;
        let rows = stmt.query_map([value], |row| {
            Ok((
                crate::tags::JournalEntry {
                    id: row.get(0)?,
                    job: row.get(1)?,
                    track_id: row.get(2)?,
                    path: row.get(3)?,
                    file: row.get(4)?,
                    title: row.get(5)?,
                    starred: row.get(8)?,
                    rating: row.get(9)?,
                    ..Default::default()
                },
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(10)?,
            ))
        })?;
        rows.map(|row| {
            let (mut entry, before, after, state) = row?;
            entry.before = serde_json::from_str(&before)?;
            entry.after = serde_json::from_str(&after)?;
            entry.state = crate::tags::EditState::parse(&state);
            Ok(entry)
        })
        .collect()
    }
    pub fn tag_job(&self, job: i64) -> Result<Vec<crate::tags::JournalEntry>> {
        self.tag_edits_where("job=?1", Value::Integer(job))
    }
    /// Edits written to files whose rescan has not been reconciled yet.
    pub fn unconfirmed_tag_edits(&self) -> Result<Vec<crate::tags::JournalEntry>> {
        self.tag_edits_where("state=?1", Value::Text("written".into()))
    }
    /// Edits a crash interrupted between journaling and writing.
    pub fn interrupted_tag_edits(&self) -> Result<Vec<crate::tags::JournalEntry>> {
        self.tag_edits_where("state=?1", Value::Text("pending".into()))
    }
    /// The newest job with files that can still be put back.
    pub fn last_tag_job(&self) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT max(job) FROM tag_edits WHERE state IN ('written','confirmed')",
            [],
            |row| row.get(0),
        )?)
    }
    pub fn track_by_path(&self, path: &str) -> Result<Option<Arc<Track>>> {
        self.conn
            .query_row(
                "SELECT data FROM tracks WHERE json_extract(data,'$.path')=?1 LIMIT 1",
                [path],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|data| Ok(Arc::new(serde_json::from_str(&data)?)))
            .transpose()
    }
    pub fn set_state<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        self.conn.execute(
            "INSERT INTO state VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET data=excluded.data",
            params![key, serde_json::to_string(value)?],
        )?;
        Ok(())
    }
    pub fn state<T: DeserializeOwned + Default>(&self, key: &str) -> Result<T> {
        let mut stmt = self.conn.prepare("SELECT data FROM state WHERE key=?")?;
        let mut rows = stmt.query([key])?;
        if let Some(row) = rows.next()? {
            Ok(serde_json::from_str(&row.get::<_, String>(0)?)?)
        } else {
            Ok(T::default())
        }
    }
    pub fn save_playlists(&mut self, playlists: &[Playlist]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM playlists", [])?;
        for p in playlists {
            tx.execute(
                "INSERT INTO playlists VALUES(?1,?2)",
                params![p.id, serde_json::to_string(p)?],
            )?;
        }
        tx.commit()?;
        *self.facets.borrow_mut() = None;
        Ok(())
    }
    /// Refresh metadata while retaining previously downloaded offline songs.
    pub fn save_playlist_summaries(
        &mut self,
        playlists: &[Playlist],
        complete: bool,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        for playlist in playlists {
            let mut metadata = serde_json::to_value(playlist)?;
            metadata.as_object_mut().unwrap().remove("entry");
            tx.execute("INSERT INTO playlists(id,data) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET data=json_patch(playlists.data,excluded.data)", params![playlist.id, metadata.to_string()])?;
        }
        if complete {
            let ids = playlists
                .iter()
                .map(|playlist| &playlist.id)
                .collect::<Vec<_>>();
            tx.execute(
                "DELETE FROM playlists WHERE id NOT IN (SELECT value FROM json_each(?1))",
                [serde_json::to_string(&ids)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    /// Sidebar metadata never needs to deserialize every playlist's songs.
    pub fn playlist_summaries(&self) -> Result<Vec<Playlist>> {
        self.conn
            .prepare("SELECT json_remove(data, '$.entry') FROM playlists ORDER BY json_extract(data,'$.name') COLLATE NOCASE")?
            .query_map([], |r| r.get::<_, String>(0))?
            .map(|r| Ok(serde_json::from_str(&r?)?))
            .collect()
    }
    pub fn playlist(&self, id: &str) -> Result<Option<Playlist>> {
        self.conn
            .query_row("SELECT data FROM playlists WHERE id=?", [id], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .map(|data| Ok(serde_json::from_str(&data)?))
            .transpose()
    }
    pub fn cached_playlist_summaries(&self) -> Result<Vec<Playlist>> {
        self.conn
            .prepare("SELECT json_remove(data, '$.entry') FROM playlists WHERE json_type(data, '$.entry')='array'")?
            .query_map([], |row| row.get::<_, String>(0))?
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect()
    }
    pub fn save_playlist(&self, playlist: &Playlist) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO playlists VALUES(?1,?2)",
            params![playlist.id, serde_json::to_string(playlist)?],
        )?;
        Ok(())
    }
    pub fn playlists(&self) -> Result<Vec<Playlist>> {
        self.conn
            .prepare(
                "SELECT data FROM playlists ORDER BY json_extract(data,'$.name') COLLATE NOCASE",
            )?
            .query_map([], |r| r.get::<_, String>(0))?
            .map(|r| Ok(serde_json::from_str(&r?)?))
            .collect()
    }
}

/// One word of a search: how it matches as written, and its folded spelling
/// when it may also match through readings.
struct SearchWord {
    literal: &'static str,
    value: Value,
    reading: Option<String>,
    /// The last word, which may still be half typed.
    typing: bool,
}

/// What a search matches. Each word must match somewhere in a track, in any
/// order, as written or through readings. Several romaji or kana words may
/// also spell one name together, as "zhou jie lun" spells 周杰伦.
struct Search {
    words: Vec<SearchWord>,
    joined: Option<String>,
}

impl Search {
    fn new(text: &str) -> Self {
        let text = normalize(text.trim());
        let count = text.split_whitespace().count();
        let words = text
            .split_whitespace()
            .enumerate()
            .map(|(index, word)| {
                let (literal, value) = if word.chars().count() >= 3 {
                    (
                        "tracks.rowid IN (SELECT rowid FROM track_search WHERE track_search MATCH ?)",
                        format!("\"{}\"", word.replace('"', "\"\"")),
                    )
                } else {
                    ("instr(tracks.search, ?) > 0", word.to_string())
                };
                SearchWord {
                    literal,
                    value: Value::Text(value),
                    reading: readings::search_word(word),
                    typing: index + 1 == count,
                }
            })
            .collect::<Vec<_>>();
        let joined = (count > 1)
            .then(|| readings::search_word(&text.split_whitespace().collect::<String>()))
            .flatten();
        Self { words, joined }
    }

    /// Whether some tracks may match through readings, and so rank lower.
    fn ranked(&self) -> bool {
        self.joined.is_some() || self.words.iter().any(|word| word.reading.is_some())
    }

    /// The SQL condition, with its values pushed onto `values`; None when
    /// the search is empty.
    fn condition(&self, values: &mut Vec<Value>) -> Option<String> {
        if self.words.is_empty() {
            return None;
        }
        let each = self
            .words
            .iter()
            .map(|word| match &word.reading {
                Some(reading) => {
                    values.extend([
                        word.value.clone(),
                        Value::Text(reading.clone()),
                        Value::Integer(word.typing.into()),
                    ]);
                    format!(
                        "({} OR reading_rank(tracks.search, ?, ?) > 0)",
                        word.literal
                    )
                }
                None => {
                    values.push(word.value.clone());
                    word.literal.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" AND ");
        Some(match &self.joined {
            Some(joined) => {
                values.push(Value::Text(joined.clone()));
                format!("(({each}) OR reading_rank(tracks.search, ?, 1) > 0)")
            }
            None => each,
        })
    }

    /// The SQL rank of a matching track, with its values pushed onto
    /// `values`: 0 when every word matches as written, else how well the
    /// readings fit (see readings::rank), the worst word deciding. None when
    /// no word can match through readings.
    fn rank(&self, values: &mut Vec<Value>) -> Option<String> {
        if !self.ranked() {
            return None;
        }
        // A word or spelling that doesn't match ranks below every match.
        const MISS: &str = "99";
        let words = self
            .words
            .iter()
            .map(|word| {
                values.push(word.value.clone());
                match &word.reading {
                    Some(reading) => {
                        values.extend([
                            Value::Text(reading.clone()),
                            Value::Integer(word.typing.into()),
                        ]);
                        format!(
                            "CASE WHEN {} THEN 0 ELSE coalesce(nullif(reading_rank(tracks.search, ?, ?), 0), {MISS}) END",
                            word.literal
                        )
                    }
                    None => format!("CASE WHEN {} THEN 0 ELSE {MISS} END", word.literal),
                }
            })
            .collect::<Vec<_>>();
        let words = match words.len() {
            1 => words[0].clone(),
            _ => format!("max({})", words.join(", ")),
        };
        Some(match &self.joined {
            Some(joined) => {
                values.push(Value::Text(joined.clone()));
                format!(
                    "min({words}, coalesce(nullif(reading_rank(tracks.search, ?, 1), 0), {MISS}))"
                )
            }
            None => words,
        })
    }
}

/// `order` with `rank` as its first, ascending key.
fn rank_first(order: &str, rank: &str) -> String {
    order.replacen(" ORDER BY ", &format!(" ORDER BY {rank} ASC,"), 1)
}

/// What a track's search text holds: its title, credits, album and genres,
/// and the other spellings found for its Japanese and Chinese artist names.
fn search_text(track: &Track, aliases: &HashMap<String, String>) -> String {
    let credits = track
        .contributors
        .iter()
        .map(|c| c.artist.name.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let mut text = format!(
        "{} {} {} {} {} {}",
        track.title,
        track.artist_label(),
        track.album,
        track.album_artist_label(),
        track.genres_label(),
        credits
    );
    if !aliases.is_empty() {
        let mut seen = HashSet::new();
        let names = [track.artist_label(), track.album_artist_label()]
            .into_iter()
            .chain(track.contributors.iter().map(|c| c.artist.name.as_str()))
            .flat_map(credit_names);
        for name in names {
            let key = normalize(&name);
            if let Some(spellings) = aliases.get(&key)
                && seen.insert(key)
            {
                for spelling in spellings.lines() {
                    text.push(' ');
                    text.push_str(spelling);
                }
            }
        }
    }
    normalize(&text)
}

/// The Japanese and Chinese artist names in a credit such as
/// "ツミキ feat. 可不" or "星咲あかり（CV：赤尾ひかる）", as written.
pub fn credit_names(label: &str) -> Vec<String> {
    const SEPARATORS: &[char] = &[
        ',', '、', '，', '/', '／', '×', '&', '＆', '+', '＋', '(', ')', '（', '）', '[', ']',
        '【', '】', '「', '」', ';', '；', '|',
    ];
    const JOINERS: &[&str] = &[
        "feat.",
        "feat",
        "ft.",
        "ft",
        "featuring",
        "vs.",
        "vs",
        "x",
        "with",
        "and",
        "cv:",
        "cv：",
        "cv",
        "-",
        "–",
        "—",
    ];
    let mut names = Vec::new();
    for piece in label.split(SEPARATORS) {
        let mut current: Vec<&str> = Vec::new();
        let mut finish = |current: &mut Vec<&str>| {
            let name = current.join(" ");
            if readings::has_readings(&name) {
                names.push(name);
            }
            current.clear();
        };
        for token in piece.split_whitespace() {
            let lower = token.to_lowercase();
            if JOINERS.contains(&lower.as_str()) {
                finish(&mut current);
                continue;
            }
            // A joiner written against the name: "feat.ウォルピスカーター", "CV:赤尾ひかる".
            let glued = ["feat.", "ft.", "cv:", "cv："]
                .into_iter()
                .find(|joiner| lower.starts_with(joiner) && lower.len() > joiner.len());
            if let Some(joiner) = glued {
                finish(&mut current);
                let skip = joiner.chars().count();
                let start = token
                    .char_indices()
                    .nth(skip)
                    .map_or(token.len(), |(i, _)| i);
                current.push(&token[start..]);
                continue;
            }
            current.push(token);
        }
        finish(&mut current);
    }
    names
}

#[cfg(test)]
mod credit_tests {
    use super::credit_names;

    #[test]
    fn credits_split_into_japanese_and_chinese_names() {
        assert_eq!(credit_names("ツミキ feat. 可不"), ["ツミキ", "可不"]);
        assert_eq!(credit_names("40mP feat.シャノ"), ["シャノ"]);
        assert_eq!(
            credit_names("星咲あかり（CV：赤尾ひかる）、藤沢柚子"),
            ["星咲あかり", "赤尾ひかる", "藤沢柚子"]
        );
        assert_eq!(credit_names("Daoko×米津玄師"), ["米津玄師"]);
        assert_eq!(credit_names("Kenshi Yonezu - 米津玄師"), ["米津玄師"]);
        assert_eq!(credit_names("アイナ・ジ・エンド"), ["アイナ・ジ・エンド"]);
        assert!(credit_names("coldrain").is_empty());
    }
}
