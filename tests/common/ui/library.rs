use super::{ARTIST, Fixture, SECOND_ARTIST, UNOWNED_ARTIST};
use sonora::{model::LibraryQuery, service::Event};

impl Fixture {
    pub(crate) fn hold_artists(&mut self) {
        self.hold_artists = true;
    }
    pub(crate) fn deliver_artist(&mut self, name: &str) {
        let at = self
            .held_views
            .iter()
            .position(|(key, event)| key == name && matches!(event, Event::Artist(..)))
            .unwrap();
        let (_, event) = self.held_views.remove(at).unwrap();
        self.backend.emit(event);
    }

    pub(crate) fn hold_queries(&mut self) {
        self.hold_queries = true;
    }

    pub(crate) fn deliver_query(&mut self, text: &str) {
        let at = self
            .held_views
            .iter()
            .position(|(query, _)| query == text)
            .expect("held search result");
        let (_, event) = self.held_views.remove(at).unwrap();
        let Event::View(request, _) = &event else {
            unreachable!("held query view")
        };
        self.trace
            .push(format!("delivered held View({request}) for {text:?}"));
        self.backend.emit(event);
    }

    pub(crate) fn last_query(&self) -> &LibraryQuery {
        self.query_requests.last().expect("query sent by UI")
    }

    /// Holds album panel song lists until `deliver_group_tracks`.
    pub(crate) fn hold_group_tracks(&mut self) {
        self.hold_group_tracks = true;
    }

    /// Answers the oldest held song-list request; false when none was held.
    pub(crate) fn deliver_group_tracks(&mut self) -> bool {
        let Some((request, query, id)) = self.held_group_tracks.pop_front() else {
            return false;
        };
        self.hold_group_tracks = false;
        self.respond_group_tracks(request, query, id);
        true
    }

    /// The worker's fresh view of the current query, as it sends after an edit
    /// that can reorder or filter rows, such as an album rating under a rating filter.
    pub(crate) fn refresh_view(&mut self) {
        let request = self.last_view.expect("a view was sent");
        let query = self.last_query().clone();
        self.trace.push(format!("refreshed View({request})"));
        self.backend
            .emit(Event::View(request, self.catalog.view(&query).unwrap()));
    }

    pub(super) fn respond_query(&mut self, request: u64, query: LibraryQuery) {
        self.trace.push(format!("Query({request}) -> View"));
        self.last_view = Some(request);
        let event = Event::View(request, self.catalog.view(&query).unwrap());
        self.query_requests.push(query.clone());
        if self.hold_queries {
            self.held_views.push_back((query.text, event));
        } else {
            self.backend.emit(event);
        }
    }

    pub(super) fn respond_artist(&mut self, request: u64, name: String, id: String) {
        self.trace.push(format!("Artist({request}) -> Artist"));
        assert!(
            [
                (ARTIST, "artist-1"),
                (SECOND_ARTIST, "artist-2"),
                (UNOWNED_ARTIST, ""),
            ]
            .contains(&(name.as_str(), id.as_str()))
        );
        let event = Event::Artist(request, self.catalog.artist_page(&name, &id).unwrap());
        if self.hold_artists {
            self.held_views.push_back((name, event));
        } else {
            self.backend.emit(event);
        }
    }

    pub(super) fn respond_group_tracks(&mut self, request: u64, query: LibraryQuery, id: String) {
        if self.hold_group_tracks {
            self.trace
                .push(format!("held GroupTracks({request}, {id})"));
            self.held_group_tracks.push_back((request, query, id));
            return;
        }
        self.trace
            .push(format!("GroupTracks({request}, {id}) -> GroupTracks"));
        self.backend.emit(Event::GroupTracks(
            request,
            id.clone(),
            self.catalog.album_tracks_matching(&query, &id).unwrap(),
        ));
    }
}
