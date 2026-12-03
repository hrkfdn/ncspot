use crate::events::{Event, EventManager};
use crate::model::playable::Playable;
use crate::queue::QueueEvent;
use crate::spotify::{PlayerEvent, PlayerStatus};
use librespot_connect::{
    ConnectConfig, LoadContextOptions, LoadRequest, LoadRequestOptions, Options, PlayingTrack,
    Spirc,
};
use librespot_core::SpotifyUri;
use librespot_core::config::DeviceType;
use librespot_core::session::Session;
use librespot_playback::mixer::Mixer;
use librespot_playback::player::{Player, PlayerEvent as LibrespotPlayerEvent};
use log::{debug, error, info, warn};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use tokio::sync::mpsc;
use tokio::time;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::UnboundedReceiverStream;

#[derive(Debug)]
pub(crate) enum WorkerCommand {
    Load {
        tracks: Vec<Playable>,
        index: usize,
        start_playing: bool,
        position_ms: u32,
        /// Repeat the context, repeat the track
        repeat: (bool, bool),
    },
    Play,
    Pause,
    Next,
    Previous,
    Stop,
    Seek(u32),
    SetVolume(u16),
    SetShuffle(bool),
    SetRepeat {
        context: bool,
        track: bool,
    },
    Preload(Box<Playable>),
    Shutdown,
}

enum LibrespotPlayerStatus {
    Playing,
    Paused,
    Stopped,
}

pub struct Worker {
    events: EventManager,
    player_events: UnboundedReceiverStream<LibrespotPlayerEvent>,
    commands: UnboundedReceiverStream<WorkerCommand>,
    player_status: LibrespotPlayerStatus,
    session: Session,
    /// Kept to stop playback, which Spirc has no command for.
    player: Arc<Player>,
    /// Whether a load was requested that the player has not reported a track for yet.
    loading: bool,
    spirc: Spirc,
    spirc_task: Pin<Box<dyn Future<Output = ()> + Send>>,
}

impl Worker {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new(
        events: EventManager,
        credentials: librespot_core::authentication::Credentials,
        player_events: mpsc::UnboundedReceiver<LibrespotPlayerEvent>,
        commands: mpsc::UnboundedReceiver<WorkerCommand>,
        session: Session,
        player: Arc<Player>,
        mixer: Arc<dyn Mixer>,
        device_name: String,
    ) -> Self {
        let config = ConnectConfig {
            name: device_name,
            device_type: DeviceType::Computer,
            // Spirc sets the mixer to this volume, keep the one restored from the state.
            initial_volume: mixer.volume(),
            ..Default::default()
        };
        let (spirc, spirc_task) =
            Spirc::new(config, session.clone(), credentials, player.clone(), mixer)
                .await
                .expect("Spirc should be initialized");
        Self {
            events,
            player_events: UnboundedReceiverStream::new(player_events),
            commands: UnboundedReceiverStream::new(commands),
            player_status: LibrespotPlayerStatus::Stopped,
            session,
            player,
            loading: false,
            spirc,
            spirc_task: Box::pin(spirc_task),
        }
    }

    fn load_request(
        tracks: &[Playable],
        index: usize,
        start_playing: bool,
        position_ms: u32,
        (repeat, repeat_track): (bool, bool),
    ) -> Result<LoadRequest, PlayerEvent> {
        let mut uris = Vec::new();
        let mut playing_track = None;

        for (track_index, playable) in tracks.iter().enumerate() {
            match SpotifyUri::from_uri(&playable.uri()) {
                Ok(uri) if uri.is_playable() => {
                    if track_index == index {
                        playing_track = Some(uris.len());
                    }
                    match uri.to_uri() {
                        Ok(uri) => uris.push(uri),
                        Err(e) => {
                            error!("error formatting uri: {e:?}");
                            if track_index == index {
                                return Err(PlayerEvent::FinishedTrack);
                            }
                        }
                    }
                }
                Ok(uri) => {
                    warn!("track is not playable: {uri:?}");
                    if track_index == index {
                        return Err(PlayerEvent::FinishedTrack);
                    }
                }
                Err(e) => {
                    error!("error parsing uri: {e:?}");
                    if track_index == index {
                        return Err(PlayerEvent::FinishedTrack);
                    }
                }
            }
        }

        let Some(playing_track) = playing_track else {
            warn!("selected queue item is not part of the playable Spirc context");
            return Err(PlayerEvent::FinishedTrack);
        };

        let options = LoadRequestOptions {
            start_playing,
            seek_to: position_ms,
            // Loading resets Spirc's options. The tracks are already in playback order, so
            // Spirc must not shuffle them.
            context_options: Some(LoadContextOptions::Options(Options {
                shuffle: false,
                repeat,
                repeat_track,
            })),
            playing_track: Some(PlayingTrack::Index(playing_track as u32)),
        };

        Ok(LoadRequest::from_tracks(uris, options))
    }

    pub async fn run_loop(&mut self) {
        let mut ui_refresh = time::interval(Duration::from_millis(400));

        loop {
            if self.session.is_invalid() {
                info!("Librespot session invalidated, terminating worker");
                self.events.send(Event::Player(PlayerEvent::StatusChanged(
                    PlayerStatus::Stopped,
                )));
                break;
            }

            tokio::select! {
                cmd = self.commands.next() => match cmd {
                    Some(WorkerCommand::Load { tracks, index, start_playing, position_ms, repeat }) => {
                        if let Err(e) = self.spirc.activate() {
                            warn!("error activating spirc: {e:?}");
                        }
                        // Becoming the active device reports Spirc's default options, which
                        // are replaced by the ones of this load.
                        self.loading = true;
                        match Self::load_request(&tracks, index, start_playing, position_ms, repeat) {
                            Ok(req) => {
                                info!("player loading queue context at index {index}");
                                if let Err(e) = self.spirc.load(req) {
                                    error!("error loading track into spirc: {e:?}");
                                    self.loading = false;
                                    self.events.send(Event::Player(PlayerEvent::FinishedTrack));
                                }
                            }
                            Err(event) => {
                                self.loading = false;
                                self.events.send(Event::Player(event));
                            }
                        }
                    }
                    Some(WorkerCommand::Play) => {
                        if let Err(e) = self.spirc.play() {
                            error!("error resuming spirc: {e:?}");
                        }
                    }
                    Some(WorkerCommand::Pause) => {
                        if let Err(e) = self.spirc.pause() {
                            error!("error pausing spirc: {e:?}");
                        }
                    }
                    Some(WorkerCommand::Next) => {
                        if let Err(e) = self.spirc.next() {
                            error!("error skipping spirc to next track: {e:?}");
                        }
                    }
                    Some(WorkerCommand::Previous) => {
                        if let Err(e) = self.spirc.prev() {
                            error!("error skipping spirc to previous track: {e:?}");
                        }
                    }
                    Some(WorkerCommand::Stop) => {
                        // Spirc can't stop, so give up being the active device and stop the
                        // player ourselves. Loading something makes us active again.
                        if let Err(e) = self.spirc.disconnect(true) {
                            error!("error disconnecting spirc: {e:?}");
                        }
                        self.player.stop();
                    }
                    Some(WorkerCommand::Seek(pos)) => {
                        if let Err(e) = self.spirc.set_position_ms(pos) {
                            error!("error seeking spirc: {e:?}");
                        }
                    }
                    Some(WorkerCommand::SetVolume(volume)) => {
                        if let Err(e) = self.spirc.set_volume(volume) {
                            error!("error setting spirc volume: {e:?}");
                        }
                    }
                    Some(WorkerCommand::SetShuffle(shuffle)) => {
                        if let Err(e) = self.spirc.shuffle(shuffle) {
                            error!("error setting spirc shuffle: {e:?}");
                        }
                    }
                    Some(WorkerCommand::SetRepeat { context, track }) => {
                        if let Err(e) = self.spirc.repeat(context) {
                            error!("error setting spirc repeat context: {e:?}");
                        }
                        if let Err(e) = self.spirc.repeat_track(track) {
                            error!("error setting spirc repeat track: {e:?}");
                        }
                    }
                    Some(WorkerCommand::Preload(playable)) => {
                        if let Ok(uri) = SpotifyUri::from_uri(&playable.uri()) {
                            debug!("Preloading {uri:?}");
                        }
                    }
                    Some(WorkerCommand::Shutdown) => {
                        if let Err(e) = self.spirc.shutdown() {
                            error!("error shutting down spirc: {e:?}");
                        }
                    }
                    None => info!("empty stream")
                },
                event = self.player_events.next() => match event {
                    Some(LibrespotPlayerEvent::Playing {
                        play_request_id: _,
                        track_id: _,
                        position_ms,
                    }) => {
                        let position = Duration::from_millis(position_ms as u64);
                        let playback_start = SystemTime::now() - position;
                        self.events
                            .send(Event::Player(PlayerEvent::StatusChanged(PlayerStatus::Playing(playback_start))));
                        self.player_status = LibrespotPlayerStatus::Playing;
                    }
                    Some(LibrespotPlayerEvent::Paused {
                        play_request_id: _,
                        track_id: _,
                        position_ms,
                    }) => {
                        let position = Duration::from_millis(position_ms as u64);
                        self.events
                            .send(Event::Player(PlayerEvent::StatusChanged(PlayerStatus::Paused(position))));
                        self.player_status = LibrespotPlayerStatus::Paused;
                    }
                    Some(LibrespotPlayerEvent::Stopped { .. }) => {
                        self.events.send(Event::Player(PlayerEvent::StatusChanged(PlayerStatus::Stopped)));
                        self.player_status = LibrespotPlayerStatus::Stopped;
                    }
                    Some(LibrespotPlayerEvent::EndOfTrack { .. }) => {}
                    Some(LibrespotPlayerEvent::TimeToPreloadNextTrack { .. }) => {
                        self.events
                            .send(Event::Queue(QueueEvent::PreloadTrackRequest));
                    }
                    Some(LibrespotPlayerEvent::Seeked { play_request_id: _, track_id: _, position_ms}) => {
                        let position = Duration::from_millis(position_ms as u64);
                        let status = match self.player_status {
                            LibrespotPlayerStatus::Playing => {
                                let playback_start = SystemTime::now() - position;
                                PlayerStatus::Playing(playback_start)
                            },
                            LibrespotPlayerStatus::Paused => PlayerStatus::Paused(position),
                            LibrespotPlayerStatus::Stopped => PlayerStatus::Stopped,
                        };
                        self.events.send(Event::Player(PlayerEvent::StatusChanged(status)));
                    }
                    Some(LibrespotPlayerEvent::VolumeChanged { volume }) => {
                        let event = PlayerEvent::VolumeChanged(volume);
                        self.events.send(Event::Player(event));
                    }
                    Some(
                        LibrespotPlayerEvent::ShuffleChanged { .. }
                        | LibrespotPlayerEvent::RepeatChanged { .. },
                    ) if self.loading => {
                        debug!("ignoring player options reported while loading");
                    }
                    Some(LibrespotPlayerEvent::ShuffleChanged { shuffle }) => {
                        let event = PlayerEvent::ShuffleChanged(shuffle);
                        self.events.send(Event::Player(event));
                    }
                    Some(LibrespotPlayerEvent::RepeatChanged { context, track }) => {
                        let event = PlayerEvent::RepeatChanged { context, track };
                        self.events.send(Event::Player(event));
                    }
                    Some(LibrespotPlayerEvent::TrackChanged { audio_item }) => {
                        self.loading = false;
                        // Another Connect client may have started this track, in which case the
                        // queue doesn't know it yet.
                        if let Some(playable) = Playable::from_audio_item(&audio_item) {
                            self.events.send(Event::RemoteTrack(Box::new(playable)));
                        }
                        match audio_item.track_id.to_uri() {
                            Ok(uri) => self.events.send(Event::Player(PlayerEvent::TrackChanged(uri))),
                            Err(e) => error!("error formatting changed track uri: {e:?}"),
                        }
                    }
                    Some(event) => {
                        debug!("Unhandled player event: {event:?}");
                    }
                    None => {
                        warn!("Librespot player event channel died, terminating worker");
                        break
                    },
                },
                _ = self.spirc_task.as_mut() => {
                    // Spirc ends when it is shut down or loses its session. It can't be polled
                    // again, the worker is restarted with a new one.
                    info!("Spirc terminated, terminating worker");
                    self.events.send(Event::Player(PlayerEvent::StatusChanged(
                        PlayerStatus::Stopped,
                    )));
                    break;
                },
                // Update animated parts of the UI (e.g. statusbar during playback).
                _ = ui_refresh.tick() => {
                    if !matches!(self.player_status, LibrespotPlayerStatus::Stopped) {
                        self.events.trigger();
                    }
                },
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        debug!("Worker thread is shutting down, stopping player");
        let _ = self.spirc.shutdown();
    }
}
