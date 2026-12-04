//! The songs open album panels show, loaded per album for the current query.
use crate::model::Track;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

#[derive(Default)]
pub struct PanelSongs {
    songs: HashMap<String, Vec<Arc<Track>>>,
    requested: HashSet<String>,
}

impl PanelSongs {
    /// Whether to ask for the album's songs: true once per album for each
    /// query or refresh, so a reload never repeats while it is in flight.
    pub fn request(&mut self, album: &str) -> bool {
        self.requested.insert(album.into())
    }

    pub fn loaded(&mut self, album: String, songs: Vec<Arc<Track>>) {
        self.songs.insert(album, songs);
    }

    pub fn get(&self, album: &str) -> Option<&Vec<Arc<Track>>> {
        self.songs.get(album)
    }

    /// A different query: no panel's songs carry over.
    pub fn clear(&mut self) {
        self.songs.clear();
        self.requested.clear();
    }

    /// A fresh view of the same query. Albums it still shows keep their songs
    /// on screen while they reload, so open panels don't blank; others go.
    pub fn refresh(&mut self, shown: impl Fn(&str) -> bool) {
        self.requested.clear();
        self.songs.retain(|album, _| shown(album));
    }

    pub fn tracks(&self) -> impl Iterator<Item = &Arc<Track>> {
        self.songs.values().flatten()
    }

    pub fn tracks_mut(&mut self) -> impl Iterator<Item = &mut Arc<Track>> {
        self.songs.values_mut().flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str) -> Arc<Track> {
        Arc::new(Track {
            id: id.into(),
            ..Default::default()
        })
    }

    #[test]
    fn each_album_is_requested_once_until_a_refresh_or_new_query() {
        let mut panels = PanelSongs::default();
        assert!(panels.request("a"));
        assert!(!panels.request("a"));
        panels.loaded("a".into(), vec![song("1")]);
        assert!(!panels.request("a"));

        // A refresh keeps what is shown and asks again.
        panels.refresh(|album| album == "a");
        assert_eq!(panels.get("a").unwrap()[0].id, "1");
        assert!(panels.request("a"));
        assert!(!panels.request("a"));

        // A new query starts empty.
        panels.clear();
        assert!(panels.get("a").is_none());
        assert!(panels.request("a"));
    }

    #[test]
    fn a_refresh_drops_albums_the_view_no_longer_shows() {
        let mut panels = PanelSongs::default();
        panels.loaded("kept".into(), vec![song("1")]);
        panels.loaded("gone".into(), vec![song("2")]);
        panels.refresh(|album| album == "kept");
        assert!(panels.get("kept").is_some());
        assert!(panels.get("gone").is_none());
        assert_eq!(panels.tracks().count(), 1);
    }
}
