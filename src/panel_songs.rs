//! The songs open album panels show, loaded per album for the current query.
use crate::model::{NamedId, Track, normalize};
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

/// The artists a song credits besides its album's own: guests such as the
/// B of "A feat. B", or each song's artist on a compilation.
pub fn featured_artists(track: &Track, album_artists: &[NamedId]) -> Vec<NamedId> {
    let mut seen: HashSet<String> = album_artists.iter().map(|a| normalize(&a.name)).collect();
    let mut featured = Vec::new();
    for credit in track.artist_credits() {
        let names = split_featuring(&credit.name);
        let single = names.len() == 1;
        for name in names {
            if seen.insert(normalize(&name)) {
                featured.push(NamedId {
                    id: if single {
                        credit.id.clone()
                    } else {
                        String::new()
                    },
                    name,
                });
            }
        }
    }
    featured
}

/// The names in a credit such as "A feat. B" or "A (ft. B)".
fn split_featuring(label: &str) -> Vec<String> {
    const JOINERS: &[&str] = &["feat.", "feat", "ft.", "ft", "featuring", "vs.", "vs"];
    let mut names = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for token in label.split_whitespace() {
        let bare = token.trim_matches(['(', ')', '（', '）']);
        if JOINERS.contains(&bare.to_lowercase().as_str()) {
            names.push(current.join(" "));
            current.clear();
        } else if !bare.is_empty() {
            current.push(bare);
        }
    }
    names.push(current.join(" "));
    names.retain(|name| !name.is_empty());
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credit(id: &str, name: &str) -> NamedId {
        NamedId {
            id: id.into(),
            name: name.into(),
        }
    }

    fn names(credits: Vec<NamedId>) -> Vec<(String, String)> {
        credits.into_iter().map(|c| (c.id, c.name)).collect()
    }

    #[test]
    fn featured_artists_leave_out_the_album_artist() {
        let album = [credit("a1", "ONE OK ROCK")];
        let duet = Track {
            display_artist: "ONE OK ROCK feat. Ed Sheeran".into(),
            artists: vec![credit("a1", "ONE OK ROCK"), credit("a2", "Ed Sheeran")],
            ..Default::default()
        };
        assert_eq!(
            names(featured_artists(&duet, &album)),
            [("a2".into(), "Ed Sheeran".into())]
        );

        // Without separate credits the label is split, without IDs.
        let tagged = Track {
            artist: "one ok rock (ft. Aimer)".into(),
            ..Default::default()
        };
        assert_eq!(
            names(featured_artists(&tagged, &album)),
            [(String::new(), "Aimer".into())]
        );

        let solo = Track {
            artist: "ONE OK ROCK".into(),
            artist_id: "a1".into(),
            ..Default::default()
        };
        assert!(featured_artists(&solo, &album).is_empty());

        // On a compilation each song names its own artist.
        let various = [credit("va", "Various Artists")];
        let song = Track {
            artist: "Aimer".into(),
            artist_id: "a3".into(),
            ..Default::default()
        };
        assert_eq!(
            names(featured_artists(&song, &various)),
            [("a3".into(), "Aimer".into())]
        );
    }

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
