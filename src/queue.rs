use std::cmp::Ordering;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use log::{debug, info};
#[cfg(feature = "notify")]
use notify_rust::Notification;

use rand::prelude::*;
use strum_macros::Display;

use crate::config::Config;
use crate::library::Library;
use crate::model::playable::Playable;
use crate::spotify::PlayerEvent;
use crate::spotify::PlayerStatus;
use crate::spotify::Spotify;
use crate::traits::ListItem;

/// Repeat behavior for the [Queue].
#[derive(Display, Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum RepeatSetting {
    #[serde(rename = "off")]
    None,
    #[serde(rename = "playlist")]
    RepeatPlaylist,
    #[serde(rename = "track")]
    RepeatTrack,
}

impl RepeatSetting {
    /// Whether Spirc should repeat the context, and whether it should repeat the track.
    pub(crate) fn spirc_flags(self) -> (bool, bool) {
        match self {
            Self::None => (false, false),
            Self::RepeatPlaylist => (true, false),
            Self::RepeatTrack => (true, true),
        }
    }

    fn from_spirc(context: bool, track: bool) -> Self {
        if track {
            Self::RepeatTrack
        } else if context {
            Self::RepeatPlaylist
        } else {
            Self::None
        }
    }
}

/// Events that are specific to the [Queue].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueEvent {
    /// Request the player to 'preload' a track, basically making sure that
    /// transitions between tracks can be uninterrupted.
    PreloadTrackRequest,
}

/// The queue determines the playback order of [Playable] items, and is also used to control
/// playback itself.
pub struct Queue {
    /// The internal data, which doesn't change with shuffle or repeat. This is
    /// the raw data only.
    pub queue: Arc<RwLock<Vec<Playable>>>,
    /// The playback order of the queue, as indices into `self.queue`.
    random_order: RwLock<Option<Vec<usize>>>,
    current_track: RwLock<Option<usize>>,
    /// Position in the current track that was restored at startup, but not loaded into the player
    /// yet. See [Queue::restore].
    restore_position: RwLock<Option<u32>>,
    spotify: Spotify,
    cfg: Arc<Config>,
    library: Arc<Library>,
}

impl Queue {
    pub fn new(spotify: Spotify, cfg: Arc<Config>, library: Arc<Library>) -> Self {
        let queue_state = cfg.state().queuestate.clone();

        Self {
            queue: Arc::new(RwLock::new(queue_state.queue)),
            spotify: spotify.clone(),
            current_track: RwLock::new(queue_state.current_track),
            random_order: RwLock::new(queue_state.random_order),
            restore_position: RwLock::new(None),
            cfg,
            library,
        }
    }

    /// Position of the current track within the play order (shuffle-aware).
    /// None if nothing is playing.
    fn current_order_pos(&self) -> Option<usize> {
        let current = (*self.current_track.read().unwrap())?;
        Some(match self.random_order.read().unwrap().as_ref() {
            Some(order) => order.iter().position(|&i| i == current).unwrap(),
            None => current,
        })
    }

    /// The `self.queue` index at play-order position `pos` (shuffle-aware).
    fn queue_index_at(&self, pos: usize) -> usize {
        match self.random_order.read().unwrap().as_ref() {
            Some(order) => order[pos],
            None => pos,
        }
    }

    /// The index of the next item in `self.queue` that should be played. None
    /// if at the end of the queue.
    pub fn next_index(&self) -> Option<usize> {
        let next = self.current_order_pos()? + 1;
        (next < self.queue.read().unwrap().len()).then(|| self.queue_index_at(next))
    }

    /// The index of the previous item in `self.queue` that should be played.
    /// None if at the start of the queue.
    pub fn previous_index(&self) -> Option<usize> {
        let pos = self.current_order_pos()?;
        (pos > 0).then(|| self.queue_index_at(pos - 1))
    }

    /// The `self.queue` index `offset` items from the current one in play
    /// order (negative = backward), clamped to the queue bounds. None if
    /// nothing is playing or the queue is empty.
    fn skip_index(&self, offset: isize) -> Option<usize> {
        let pos = self.current_order_pos()?;
        let len = self.queue.read().unwrap().len();
        (len > 0).then(|| {
            let target = (pos as isize + offset).clamp(0, len as isize - 1) as usize;
            self.queue_index_at(target)
        })
    }

    /// Skip `offset` items forward (positive) or backward (negative) in play
    /// order and play the destination. Lets a count-prefixed next/previous
    /// load one track instead of stepping through (and loading) `offset`.
    ///
    /// Intentionally ignores repeat mode: it clamps to the queue ends rather
    /// than wrapping like `next()` under `RepeatPlaylist`, and does not flip
    /// `RepeatTrack` the way `next(true)` does. At an end it plays the last
    /// (or first) track rather than stopping as stepping off the end would.
    /// A bulk count-skip is a jump to a position, not a sequence of
    /// end-of-queue transitions.
    pub fn skip(&self, offset: isize) {
        if let Some(index) = self.skip_index(offset) {
            self.play(index, false, false);
        }
    }

    /// The currently playing item from `self.queue`.
    pub fn get_current(&self) -> Option<Playable> {
        self.get_current_index()
            .map(|index| self.queue.read().unwrap()[index].clone())
    }

    /// The index of the currently playing item from `self.queue`.
    pub fn get_current_index(&self) -> Option<usize> {
        *self.current_track.read().unwrap()
    }

    fn playback_context_for(&self, index: usize) -> (Vec<Playable>, usize) {
        let q = self.queue.read().unwrap();
        let order = self
            .random_order
            .read()
            .unwrap()
            .clone()
            .unwrap_or_else(|| (0..q.len()).collect());
        let context_index = order.iter().position(|&i| i == index).unwrap_or(index);
        let tracks = order
            .iter()
            .filter_map(|&i| q.get(i).cloned())
            .collect::<Vec<_>>();

        (tracks, context_index)
    }

    /// Load the currently selected queue item and its surrounding context into the player.
    pub fn load_current(&self, start_playing: bool, position_ms: u32) {
        if let Some(index) = self.get_current_index() {
            let (tracks, context_index) = self.playback_context_for(index);
            self.spotify
                .load_context(&tracks, context_index, start_playing, position_ms);
            self.spotify.update_track();
        }
    }

    #[cfg(feature = "notify")]
    fn notify_track(&self, track: Playable) {
        if !self.cfg.values().notify.unwrap_or(false) {
            return;
        }

        std::thread::spawn({
            // use same parser as track_format, Playable::format
            let format = self
                .cfg
                .values()
                .notification_format
                .clone()
                .unwrap_or_default();
            let default_title = crate::config::NotificationFormat::default().title.unwrap();
            let title = format.title.unwrap_or_else(|| default_title.clone());

            let default_body = crate::config::NotificationFormat::default().body.unwrap();
            let body = format.body.unwrap_or_else(|| default_body.clone());

            let summary_txt = Playable::format(&track, &title, &self.library);
            let body_txt = Playable::format(&track, &body, &self.library);
            let cover_url = track.cover_url();
            move || send_notification(&summary_txt, &body_txt, cover_url)
        });
    }

    /// Restore the current queue item after startup, `position_ms` into the track.
    ///
    /// Loading a track makes ncspot the active Spotify Connect device, which takes playback away
    /// from whichever device is playing. So unless playback should start right away, the track is
    /// only shown as paused, and loaded once playback is resumed.
    pub fn restore(&self, start_playing: bool, position_ms: u32) {
        if self.get_current_index().is_none() {
            return;
        }
        if start_playing {
            self.load_current(true, position_ms);
        } else {
            *self.restore_position.write().unwrap() = Some(position_ms);
            self.spotify
                .handle_player_event(PlayerEvent::StatusChanged(PlayerStatus::Paused(
                    Duration::from_millis(position_ms as u64),
                )));
        }
    }

    /// The index in `self.queue` of the item with the given `uri`. As an item can be queued more
    /// than once, the current and the following item are preferred over earlier ones.
    fn index_of(&self, uri: &str) -> Option<usize> {
        let q = self.queue.read().unwrap();
        let matches = |index: &usize| q.get(*index).is_some_and(|track| track.uri() == uri);
        self.get_current_index()
            .filter(matches)
            .or_else(|| self.next_index().filter(matches))
            .or_else(|| q.iter().position(|track| track.uri() == uri))
    }

    /// Make sure the queue contains `track`, which the player is about to play. Tracks started by
    /// another Spotify Connect client are not part of the queue, they are inserted after the
    /// current item.
    pub fn adopt_remote_track(&self, track: Playable) {
        if self.index_of(&track.uri()).is_none() {
            debug!("adding {track:?} to the queue, it was started by another client");
            self.insert_after_current(track);
        }
    }

    /// Move the local queue cursor to the track Spirc reports as current.
    pub fn sync_current_track(&self, uri: &str) {
        self.restore_position.write().unwrap().take();

        let next = self.index_of(uri).and_then(|index| {
            let q = self.queue.read().unwrap();
            q.get(index).map(|track| (index, track.clone()))
        });

        let Some((index, track)) = next else {
            debug!("Spirc changed to {uri}, which is not in the local queue");
            return;
        };

        let changed = {
            let mut current = self.current_track.write().unwrap();
            if *current == Some(index) {
                false
            } else {
                current.replace(index);
                true
            }
        };

        if changed {
            self.spotify.update_track();

            #[cfg(feature = "notify")]
            self.notify_track(track);

            #[cfg(feature = "mpris")]
            self.spotify.notify_seeked(0);
        }
    }

    /// Mirror Spirc's shuffle state locally.
    pub fn sync_shuffle(&self, new: bool) {
        let was = self.cfg.state().shuffle;
        self.cfg.with_state_mut(|s| s.shuffle = new);
        if new {
            let needs_order = !was || self.random_order.read().unwrap().is_none();
            if needs_order {
                self.generate_random_order();
            }
        } else {
            let mut random_order = self.random_order.write().unwrap();
            *random_order = None;
        }
    }

    /// Mirror Spirc's repeat flags locally.
    pub fn sync_repeat(&self, context: bool, track: bool) {
        self.cfg
            .with_state_mut(|s| s.repeat = RepeatSetting::from_spirc(context, track));
    }

    /// Insert `track` as the item that should logically follow the currently
    /// playing item, taking into account shuffle status.
    pub fn insert_after_current(&self, track: Playable) {
        if let Some(index) = self.get_current_index() {
            let mut random_order = self.random_order.write().unwrap();
            if let Some(order) = random_order.as_mut() {
                let next_i = order.iter().position(|&i| i == index).unwrap();
                // shift everything after the insertion in order
                for item in order.iter_mut() {
                    if *item > index {
                        *item += 1;
                    }
                }
                // finally, add the next track index
                order.insert(next_i + 1, index + 1);
            }
            let mut q = self.queue.write().unwrap();
            q.insert(index + 1, track);
        } else {
            self.append(track);
        }
    }

    /// Add `track` to the end of the queue.
    pub fn append(&self, track: Playable) {
        let mut random_order = self.random_order.write().unwrap();
        if let Some(order) = random_order.as_mut() {
            order.push(order.len());
        }

        let mut q = self.queue.write().unwrap();
        q.push(track);
    }

    /// Append `tracks` after the currently playing item, taking into account
    /// shuffle status. Returns the first index(in `self.queue`) of added items.
    pub fn append_next(&self, tracks: &[Playable]) -> usize {
        let mut q = self.queue.write().unwrap();

        {
            let mut random_order = self.random_order.write().unwrap();
            if let Some(order) = random_order.as_mut() {
                order.extend((q.len().saturating_sub(1))..(q.len() + tracks.len()));
            }
        }

        let first = match *self.current_track.read().unwrap() {
            Some(index) => index + 1,
            None => q.len(),
        };

        for (i, track) in (first..).zip(tracks.iter()) {
            q.insert(i, track.clone());
        }

        first
    }

    /// Remove the item at `index`. This doesn't take into account shuffle
    /// status, and will literally remove the item at `index` in `self.queue`.
    pub fn remove(&self, index: usize) {
        {
            let mut q = self.queue.write().unwrap();
            if q.is_empty() {
                info!("queue is empty");
                return;
            }
            q.remove(index);
        }

        // if the queue is empty stop playback
        let len = self.queue.read().unwrap().len();
        if len == 0 {
            self.stop();
            return;
        }

        // if we are deleting the currently playing track, play the track with
        // the same index again, because the next track is now at the position
        // of the one we deleted
        let current = *self.current_track.read().unwrap();
        if let Some(current_track) = current {
            match current_track.cmp(&index) {
                Ordering::Equal => {
                    // if we have deleted the last item and it was playing
                    // stop playback, unless repeat playlist is on, play next
                    if current_track == len {
                        if self.get_repeat() == RepeatSetting::RepeatPlaylist {
                            self.next(false);
                        } else {
                            self.stop();
                        }
                    } else {
                        self.play(index, false, false);
                    }
                }
                Ordering::Greater => {
                    let mut current = self.current_track.write().unwrap();
                    current.replace(current_track - 1);
                }
                _ => (),
            }
        }

        if self.get_shuffle() {
            self.generate_random_order();
        }
    }

    /// Clear all the items from the queue and stop playback.
    pub fn clear(&self) {
        self.stop();

        let mut q = self.queue.write().unwrap();
        q.clear();

        let mut random_order = self.random_order.write().unwrap();
        if let Some(o) = random_order.as_mut() {
            o.clear()
        }
    }

    /// The amount of items in `self.queue`.
    pub fn len(&self) -> usize {
        self.queue.read().unwrap().len()
    }

    /// Shift the item at `from` in `self.queue` to `to`.
    pub fn shift(&self, from: usize, to: usize) {
        let mut queue = self.queue.write().unwrap();
        let item = queue.remove(from);
        queue.insert(to, item);

        // if the currently playing track is affected by the shift, update its
        // index
        let mut current = self.current_track.write().unwrap();
        if let Some(index) = *current {
            if index == from {
                current.replace(to);
            } else if index == to && from > index {
                current.replace(to + 1);
            } else if index == to && from < index {
                current.replace(to - 1);
            }
        }
    }

    /// Insert `tracks` after the current track and play them. Does nothing for an empty list,
    /// which would otherwise play the track after the current one.
    pub fn play_all(&self, tracks: &[Playable], reshuffle: bool, shuffle_index: bool) {
        if tracks.is_empty() {
            return;
        }
        let index = self.append_next(tracks);
        self.play(index, reshuffle, shuffle_index);
    }

    /// Play the item at `index` in `self.queue`.
    ///
    /// `reshuffle`: Reshuffle the current order of the queue.
    /// `shuffle_index`: If this is true, `index` isn't actually used, but is
    /// chosen at random as a valid index in the queue.
    pub fn play(&self, mut index: usize, reshuffle: bool, shuffle_index: bool) {
        let queue_length = self.queue.read().unwrap().len();
        // The length of the queue must be bigger than 0 or gen_range panics!
        if queue_length > 0 && shuffle_index && self.get_shuffle() {
            let mut rng = rand::rng();
            index = rng.random_range(0..queue_length);
        }

        self.restore_position.write().unwrap().take();

        if let Some(track) = self.queue.read().unwrap().get(index).cloned() {
            let (tracks, context_index) = self.playback_context_for(index);
            self.spotify.load_context(&tracks, context_index, true, 0);
            let mut current = self.current_track.write().unwrap();
            current.replace(index);
            self.spotify.update_track();

            #[cfg(feature = "notify")]
            self.notify_track(track);

            // Send a Seeked signal at start of new track
            #[cfg(feature = "mpris")]
            self.spotify.notify_seeked(0);
        }

        if reshuffle && self.get_shuffle() {
            self.generate_random_order()
        }
    }

    /// Toggle the playback. If playback is currently stopped, this will either
    /// play the next song if one is available, or restart from the start.
    pub fn toggleplayback(&self) {
        let restore_position = self.restore_position.write().unwrap().take();
        if let Some(position_ms) = restore_position
            && self.get_current_index().is_some()
        {
            self.load_current(true, position_ms);
            return;
        }

        match self.spotify.get_current_status() {
            PlayerStatus::Playing(_) | PlayerStatus::Paused(_) => {
                self.spotify.toggleplayback();
            }
            PlayerStatus::Stopped => match self.next_index() {
                Some(_) => self.next(false),
                None => self.play(0, false, false),
            },
        }
    }

    /// Stop playback.
    pub fn stop(&self) {
        self.restore_position.write().unwrap().take();
        let mut current = self.current_track.write().unwrap();
        *current = None;
        self.spotify.stop();
    }

    /// Play the next song in the queue. Stops playback if there are no playable tracks
    /// remaining.
    ///
    /// `manual`: If this is true, normal queue logic like repeat will not be
    /// used, and the next track will actually be played. This should be used
    /// when going to the next entry in the queue is the wanted behavior.
    pub fn next(&self, manual: bool) {
        if manual {
            let repeat = self.cfg.state().repeat;
            self.spotify.next();
            if repeat == RepeatSetting::RepeatTrack {
                self.set_repeat(RepeatSetting::RepeatPlaylist);
            }
            return;
        }

        let q = self.queue.read().unwrap();
        let current = *self.current_track.read().unwrap();
        let repeat = self.cfg.state().repeat;

        if repeat == RepeatSetting::RepeatTrack {
            if let Some(index) = current
                && q[index].is_playable()
            {
                self.play(index, false, false);
            }
        } else if let Some(index) = self.next_index() {
            self.play(index, false, false);
        } else if repeat == RepeatSetting::RepeatPlaylist
            && !q.is_empty()
            && q.iter().any(|track| track.is_playable())
        {
            let random_order = self.random_order.read().unwrap();
            self.play(
                random_order.as_ref().map(|o| o[0]).unwrap_or(0),
                false,
                false,
            );
        } else {
            self.spotify.stop();
        }
    }

    /// Play the previous item in the queue.
    pub fn previous(&self) {
        self.spotify.previous();
    }

    /// Get the current repeat behavior.
    pub fn get_repeat(&self) -> RepeatSetting {
        self.cfg.state().repeat
    }

    /// Set the current repeat behavior and save it to the configuration.
    pub fn set_repeat(&self, new: RepeatSetting) {
        self.cfg.with_state_mut(|s| s.repeat = new);
        let (context, track) = new.spirc_flags();
        self.spotify.set_repeat(context, track);
    }

    /// Get the current shuffle behavior.
    pub fn get_shuffle(&self) -> bool {
        self.cfg.state().shuffle
    }

    /// Get the current order that is used to shuffle.
    pub fn get_random_order(&self) -> Option<Vec<usize>> {
        self.random_order.read().unwrap().clone()
    }

    /// (Re)generate the random shuffle order.
    fn generate_random_order(&self) {
        let q = self.queue.read().unwrap();
        let mut order: Vec<usize> = Vec::with_capacity(q.len());
        let mut random: Vec<usize> = (0..q.len()).collect();

        if let Some(current) = *self.current_track.read().unwrap() {
            order.push(current);
            random.remove(current);
        }

        let mut rng = rand::rng();
        random.shuffle(&mut rng);
        order.extend(random);

        let mut random_order = self.random_order.write().unwrap();
        *random_order = Some(order);
    }

    /// Set the current shuffle behavior.
    pub fn set_shuffle(&self, new: bool) {
        self.sync_shuffle(new);
        self.spotify.set_shuffle(new);
    }

    /// Handle events that are specific to the queue.
    pub fn handle_event(&self, event: QueueEvent) {
        match event {
            QueueEvent::PreloadTrackRequest => {
                if let Some(next_index) = self.next_index() {
                    let track = self.queue.read().unwrap()[next_index].clone();
                    debug!("Preloading track {track} as requested by librespot");
                    self.spotify.preload(&track);
                }
            }
        }
    }

    /// Get the spotify session.
    pub fn get_spotify(&self) -> Spotify {
        self.spotify.clone()
    }
}

/// Id of the last notification shown by ncspot
#[cfg(all(unix, not(target_os = "macos")))]
static LAST_NOTIFICATION_ID: std::sync::Mutex<Option<u32>> = std::sync::Mutex::new(None);

/// Send a notification using the desktops default notification method.
///
/// `summary_txt`: A short title for the notification.
/// `body_txt`: The actual content of the notification.
/// `cover_url`: A URL to an image to show in the notification.
///
/// reuses the id of the last notification shown if possible
#[cfg(feature = "notify")]
pub fn send_notification(summary_txt: &str, body_txt: &str, cover_url: Option<String>) {
    let mut n = Notification::new();
    n.appname("ncspot").summary(summary_txt).body(body_txt);

    // album cover image
    if let Some(u) = cover_url {
        let path = crate::utils::cache_path_for_url(u.to_string());
        if !path.exists()
            && let Err(e) = crate::utils::download(u, path.clone())
        {
            log::error!("Failed to download cover: {e}");
        }
        n.icon(path.to_str().unwrap());
    }

    // XDG desktop entry hints
    #[cfg(all(unix, not(target_os = "macos")))]
    n.urgency(notify_rust::Urgency::Low)
        .hint(notify_rust::Hint::Transient(true))
        .hint(notify_rust::Hint::DesktopEntry("ncspot".into()));

    // reuse the id of the previous notification
    // so we replace it and not create a new one
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Some(notification_id) = *LAST_NOTIFICATION_ID.lock().unwrap() {
        n.id(notification_id);
    }

    match n.show() {
        Ok(handle) => {
            // only available for XDG
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                info!("Created notification: {}", handle.id());
                *LAST_NOTIFICATION_ID.lock().unwrap() = Some(handle.id());
            }
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            drop(handle);
        }
        Err(e) => log::error!("Failed to send notification cover: {e}"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, RwLock};

    use super::*;
    use crate::config::Config;
    use crate::events::EventManager;
    use crate::library::Library;
    use crate::model::track::Track;
    use crate::spotify::Spotify;

    pub(crate) fn make_track(id: u32) -> Playable {
        Playable::Track(Track {
            id: Some(format!("id_{id}")),
            uri: format!("spotify:track:id_{id}"),
            title: format!("Track {id}"),
            track_number: id,
            disc_number: 1,
            duration: 180_000,
            artists: vec!["Artist".to_string()],
            artist_ids: vec![],
            album: Some("Album".to_string()),
            album_id: None,
            album_artists: vec![],
            cover_url: None,
            url: String::new(),
            added_at: None,
            list_index: 0,
            is_local: false,
            // Must be Some(true) so Spotify::load() doesn't fire events.
            is_playable: Some(true),
        })
    }

    fn track_id(p: &Playable) -> &str {
        match p {
            Playable::Track(t) => t.id.as_deref().unwrap_or(""),
            Playable::Episode(_) => "",
        }
    }

    fn make_queue(tracks: Vec<Playable>, current: Option<usize>) -> Queue {
        let cfg = Config::new_for_test();
        let ev = EventManager::new_for_test();
        let spotify = Spotify::new_for_test(cfg.clone(), ev.clone());
        let library = Library::new_for_test(ev, spotify.clone(), cfg.clone());
        Queue {
            queue: Arc::new(RwLock::new(tracks)),
            random_order: RwLock::new(None),
            current_track: RwLock::new(current),
            restore_position: RwLock::new(None),
            spotify,
            cfg,
            library,
        }
    }

    // --- next_index / previous_index ---

    #[test]
    fn test_next_index_basic() {
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], Some(0));
        assert_eq!(q.next_index(), Some(1));
    }

    #[test]
    fn test_next_index_at_end_returns_none() {
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], Some(2));
        assert_eq!(q.next_index(), None);
    }

    #[test]
    fn test_next_index_no_current_returns_none() {
        let q = make_queue(vec![make_track(0), make_track(1)], None);
        assert_eq!(q.next_index(), None);
    }

    #[test]
    fn test_previous_index_basic() {
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], Some(2));
        assert_eq!(q.previous_index(), Some(1));
    }

    #[test]
    fn test_previous_index_at_start_returns_none() {
        let q = make_queue(vec![make_track(0), make_track(1)], Some(0));
        assert_eq!(q.previous_index(), None);
    }

    #[test]
    fn test_previous_index_no_current_returns_none() {
        let q = make_queue(vec![make_track(0)], None);
        assert_eq!(q.previous_index(), None);
    }

    // --- next / previous with shuffle ---

    #[test]
    fn test_next_index_respects_random_order() {
        // Queue [0,1,2,3], current_track=2, random_order=[2,0,3,1]
        // Position of 2 in order = 0, next position = 1, order[1] = 0 → Some(0)
        let q = make_queue(
            vec![make_track(0), make_track(1), make_track(2), make_track(3)],
            Some(2),
        );
        *q.random_order.write().unwrap() = Some(vec![2, 0, 3, 1]);
        assert_eq!(q.next_index(), Some(0));
    }

    #[test]
    fn test_previous_index_respects_random_order() {
        // Queue [0,1,2,3], current_track=0, random_order=[2,0,3,1]
        // Position of 0 in order = 1, prev position = 0, order[0] = 2 → Some(2)
        let q = make_queue(
            vec![make_track(0), make_track(1), make_track(2), make_track(3)],
            Some(0),
        );
        *q.random_order.write().unwrap() = Some(vec![2, 0, 3, 1]);
        assert_eq!(q.previous_index(), Some(2));
    }

    #[test]
    fn test_next_index_at_end_of_shuffle_order_returns_none() {
        // Queue [0,1,2,3], current_track=1, random_order=[2,0,3,1]
        // Position of 1 in order = 3 (last), next = 4 → None
        let q = make_queue(
            vec![make_track(0), make_track(1), make_track(2), make_track(3)],
            Some(1),
        );
        *q.random_order.write().unwrap() = Some(vec![2, 0, 3, 1]);
        assert_eq!(q.next_index(), None);
    }

    // --- skip_index (count-prefixed next/previous) ---

    #[test]
    fn test_skip_index_forward_and_backward() {
        let q = make_queue(
            vec![make_track(0), make_track(1), make_track(2), make_track(3)],
            Some(1),
        );
        assert_eq!(q.skip_index(2), Some(3));
        assert_eq!(q.skip_index(-1), Some(0));
    }

    #[test]
    fn test_skip_index_clamps_to_queue_bounds() {
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], Some(1));
        assert_eq!(q.skip_index(100), Some(2));
        assert_eq!(q.skip_index(-100), Some(0));
    }

    #[test]
    fn test_skip_index_no_current_returns_none() {
        let q = make_queue(vec![make_track(0), make_track(1)], None);
        assert_eq!(q.skip_index(1), None);
    }

    #[test]
    fn test_skip_index_respects_random_order() {
        // Queue [0,1,2,3], current_track=2, random_order=[2,0,3,1]
        // Position of 2 in order = 0, +2 = 2, order[2] = 3 → Some(3)
        let q = make_queue(
            vec![make_track(0), make_track(1), make_track(2), make_track(3)],
            Some(2),
        );
        *q.random_order.write().unwrap() = Some(vec![2, 0, 3, 1]);
        assert_eq!(q.skip_index(2), Some(3));
    }

    // --- len, get_current ---

    #[test]
    fn test_len() {
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], None);
        assert_eq!(q.len(), 3);
    }

    #[test]
    fn test_get_current_returns_right_track() {
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], Some(1));
        let current = q.get_current().expect("should have current");
        assert_eq!(track_id(&current), "id_1");
    }

    #[test]
    fn test_get_current_none_when_no_current() {
        let q = make_queue(vec![make_track(0)], None);
        assert!(q.get_current().is_none());
    }

    // --- append / append_next / insert_after_current ---

    #[test]
    fn test_append_increases_len() {
        let q = make_queue(vec![make_track(0)], None);
        q.append(make_track(1));
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn test_append_adds_to_end() {
        let q = make_queue(vec![make_track(0), make_track(1)], None);
        q.append(make_track(2));
        let queue = q.queue.read().unwrap();
        assert_eq!(track_id(&queue[2]), "id_2");
    }

    #[test]
    fn test_append_next_inserts_after_current() {
        // [0, 1, 2], current=1 → append_next([3, 4]) → [0, 1, 3, 4, 2]
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], Some(1));
        let first = q.append_next(&[make_track(3), make_track(4)]);
        assert_eq!(first, 2);
        let queue = q.queue.read().unwrap();
        let ids: Vec<&str> = queue.iter().map(track_id).collect();
        assert_eq!(ids, ["id_0", "id_1", "id_3", "id_4", "id_2"]);
    }

    // --- Spotify Connect: tracks started by other clients, restore ---

    #[test]
    fn test_adopt_remote_track_inserts_after_current() {
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], Some(1));
        q.adopt_remote_track(make_track(9));
        let ids: Vec<_> = q.queue.read().unwrap().iter().map(|t| t.uri()).collect();
        assert_eq!(
            ids,
            [
                "spotify:track:id_0",
                "spotify:track:id_1",
                "spotify:track:id_9",
                "spotify:track:id_2"
            ]
        );
        // the cursor only moves once the player reports the track
        assert_eq!(q.get_current_index(), Some(1));
        q.sync_current_track("spotify:track:id_9");
        assert_eq!(q.get_current_index(), Some(2));
    }

    #[test]
    fn test_adopt_remote_track_keeps_known_track() {
        let q = make_queue(vec![make_track(0), make_track(1)], Some(0));
        q.adopt_remote_track(make_track(1));
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn test_adopt_remote_track_respects_random_order() {
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], Some(0));
        *q.random_order.write().unwrap() = Some(vec![2, 0, 1]);
        q.adopt_remote_track(make_track(9));
        q.sync_current_track("spotify:track:id_9");
        // inserted behind the current track, in the queue and in the play order
        assert_eq!(q.get_current_index(), Some(1));
        assert_eq!(q.get_random_order(), Some(vec![3, 0, 1, 2]));
    }

    #[test]
    fn test_adopt_remote_track_into_empty_queue() {
        let q = make_queue(vec![], None);
        q.adopt_remote_track(make_track(4));
        q.sync_current_track("spotify:track:id_4");
        assert_eq!(q.get_current_index(), Some(0));
    }

    #[test]
    fn test_sync_current_track_unknown_keeps_cursor() {
        let q = make_queue(vec![make_track(0), make_track(1)], Some(1));
        q.sync_current_track("spotify:track:id_7");
        assert_eq!(q.get_current_index(), Some(1));
    }

    #[test]
    fn test_sync_current_track_prefers_following_duplicate() {
        // the same track is queued twice, the player moves on to the second one
        let q = make_queue(
            vec![make_track(5), make_track(0), make_track(5), make_track(1)],
            Some(1),
        );
        q.sync_current_track("spotify:track:id_5");
        assert_eq!(q.get_current_index(), Some(2));
        // and stays there when the same track is reported again
        q.sync_current_track("spotify:track:id_5");
        assert_eq!(q.get_current_index(), Some(2));
    }

    #[test]
    fn test_restore_paused_does_not_load_until_playback_is_toggled() {
        let q = make_queue(vec![make_track(0), make_track(1)], Some(1));
        q.restore(false, 42_000);
        assert_eq!(
            q.get_spotify().get_current_status(),
            PlayerStatus::Paused(Duration::from_secs(42))
        );
        assert_eq!(*q.restore_position.read().unwrap(), Some(42_000));

        q.toggleplayback();
        assert_eq!(*q.restore_position.read().unwrap(), None);
        assert_eq!(q.get_current_index(), Some(1));
    }

    #[test]
    fn test_restore_without_current_track_does_nothing() {
        let q = make_queue(vec![make_track(0)], None);
        q.restore(false, 42_000);
        assert_eq!(q.get_spotify().get_current_status(), PlayerStatus::Stopped);
        assert_eq!(*q.restore_position.read().unwrap(), None);
    }

    #[test]
    fn test_play_all_empty_keeps_current() {
        let q = make_queue(vec![make_track(0), make_track(1)], Some(0));
        q.play_all(&[], true, true);
        assert_eq!(q.get_current_index(), Some(0));
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn test_append_next_no_current_appends_at_end() {
        let q = make_queue(vec![make_track(0), make_track(1)], None);
        let first = q.append_next(&[make_track(2)]);
        assert_eq!(first, 2);
        assert_eq!(q.len(), 3);
    }

    #[test]
    fn test_insert_after_current() {
        // [0, 1], current=0 → insert 99 → [0, 99, 1], current still 0, next is 99
        let q = make_queue(vec![make_track(0), make_track(1)], Some(0));
        q.insert_after_current(make_track(99));
        assert_eq!(q.len(), 3);
        assert_eq!(q.get_current_index(), Some(0));
        let queue = q.queue.read().unwrap();
        assert_eq!(track_id(&queue[1]), "id_99");
        assert_eq!(track_id(&queue[2]), "id_1");
    }

    #[test]
    fn test_insert_after_current_no_current_appends() {
        let q = make_queue(vec![make_track(0)], None);
        q.insert_after_current(make_track(1));
        assert_eq!(q.len(), 2);
    }

    // --- remove ---

    #[test]
    fn test_remove_item_after_current_keeps_index() {
        // [0, 1, 2], current=0, remove(2) → current stays 0
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], Some(0));
        q.remove(2);
        assert_eq!(q.len(), 2);
        assert_eq!(q.get_current_index(), Some(0));
    }

    #[test]
    fn test_remove_item_before_current_adjusts_index() {
        // [0, 1, 2], current=2, remove(0) → current becomes 1
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], Some(2));
        q.remove(0);
        assert_eq!(q.len(), 2);
        assert_eq!(q.get_current_index(), Some(1));
    }

    // --- shift ---

    #[test]
    fn test_shift_moves_item() {
        // [0, 1, 2], shift(2, 0) → [2, 0, 1]
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], None);
        q.shift(2, 0);
        let queue = q.queue.read().unwrap();
        let ids: Vec<&str> = queue.iter().map(track_id).collect();
        assert_eq!(ids, ["id_2", "id_0", "id_1"]);
    }

    #[test]
    fn test_shift_updates_current_when_current_is_moved() {
        // [0, 1, 2], current=2, shift(2, 0) → current becomes 0
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], Some(2));
        q.shift(2, 0);
        assert_eq!(q.get_current_index(), Some(0));
    }

    // --- shuffle ---

    #[test]
    fn test_shuffle_generates_random_order() {
        let q = make_queue(
            vec![make_track(0), make_track(1), make_track(2), make_track(3)],
            Some(1),
        );
        q.set_shuffle(true);
        let order = q.get_random_order().expect("random_order should be Some");
        assert_eq!(order.len(), 4);
        // Current track (index 1) must be first.
        assert_eq!(order[0], 1);
        // All queue indices appear exactly once.
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, [0, 1, 2, 3]);
    }

    #[test]
    fn test_shuffle_disable_clears_order() {
        let q = make_queue(vec![make_track(0), make_track(1)], Some(0));
        q.set_shuffle(true);
        assert!(q.get_random_order().is_some());
        q.set_shuffle(false);
        assert!(q.get_random_order().is_none());
    }

    #[test]
    fn test_append_in_shuffle_mode_maintains_valid_order() {
        // After appending to a shuffled queue, random_order must contain every
        // queue index exactly once.
        let q = make_queue(vec![make_track(0), make_track(1)], Some(0));
        q.set_shuffle(true);
        q.append(make_track(2));
        let order = q.get_random_order().expect("random_order should be Some");
        assert_eq!(order.len(), 3);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            [0, 1, 2],
            "random_order must contain every queue index once"
        );
    }

    // --- clear ---

    #[test]
    fn test_clear_empties_queue() {
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], Some(1));
        q.clear();
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn test_clear_empties_random_order_when_shuffled() {
        let q = make_queue(vec![make_track(0), make_track(1), make_track(2)], Some(1));
        q.set_shuffle(true);
        q.clear();
        // clear() clears the order contents but leaves it as Some([]).
        assert_eq!(q.get_random_order(), Some(vec![]));
    }
}
