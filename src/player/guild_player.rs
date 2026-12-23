use crate::player::manager::PlayerDeps;
use crate::player::pipeline::{
    create_audio_pipeline, create_crossfade_pipeline, has_fresh_stream_url,
};
use crate::services::lyrics::LyricResult;
use crate::services::youtube_errors::{YoutubeErrorKind, classify_youtube_text};
use crate::services::ytdlp::{ResolveKind, Track, Requester};
use crate::utils::format::{
    display_title, format_duration, format_progress, is_transient_network_error, now_unix_ms,
    now_unix_plus, truncate,
};
use rand::seq::SliceRandom;
use serenity::async_trait;
use serenity::builder::{
    CreateActionRow, CreateButton, CreateEmbed, CreateEmbedAuthor, CreateEmbedFooter,
    CreateMessage, EditMessage,
};
use serenity::model::channel::ReactionType;
use serenity::model::colour::Colour;
use serenity::model::id::{ChannelId, GuildId, MessageId, UserId};
use serenity::model::prelude::ButtonStyle;
use songbird::error::JoinError;
use songbird::events::context_data::DisconnectReason;
use songbird::events::{CoreEvent, Event, EventContext, EventHandler as VoiceEventHandler, TrackEvent};
use songbird::tracks::{PlayMode, TrackHandle};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

const NOW_PLAYING_PROGRESS_INTERVAL_MS: u64 = 15_000;
const VOICE_RECONNECT_BASE_DELAY_MS: u64 = 5_000;
const VOICE_RECONNECT_MAX_DELAY_MS: u64 = 60_000;
const VOICE_RECONNECT_MAX_ATTEMPTS: u32 = 12;
const YOUTUBE_PROBE_COOLDOWN_MS: u64 = 2 * 60 * 1000;
const TRACK_PREPARE_TIMEOUT_MS: u64 = 45_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopMode {
    Off,
    Track,
    Queue,
}

impl LoopMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Track => "track",
            Self::Queue => "queue",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Track => "Lagu",
            Self::Queue => "Antrean",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YoutubeHealth {
    Unknown,
    Up,
    Down,
}

impl YoutubeHealth {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Up => "up",
            Self::Down => "down",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlayerStatus {
    pub connected: bool,
    pub queue_size: usize,
    pub paused: bool,
    pub loop_mode: LoopMode,
    pub autoplay: bool,
    pub shuffle_active: bool,
    pub current: Option<Track>,
    pub sleep_until: Option<u64>,
    pub youtube_status: YoutubeHealth,
    pub youtube_failure_reason: Option<String>,
    pub youtube_last_failure_reason: Option<String>,
    pub youtube_last_failure_kind: Option<YoutubeErrorKind>,
    pub youtube_last_checked_at: u64,
    pub youtube_last_failure_at: Option<u64>,
    pub youtube_next_probe_at: Option<u64>,
    pub offline_mode: bool,
    pub offline_mode_query: Option<String>,
    pub offline_mode_started_at: Option<u64>,
    pub mode_247: bool,
}

#[derive(Debug, Clone)]
pub struct EnqueueOutcome {
    pub kind: ResolveKind,
    pub playlist_title: Option<String>,
    pub tracks: Vec<Track>,
    pub is_first_play: bool,
    pub from_cache: bool,
    pub failover: bool,
    pub queue_len: usize,
}

#[derive(Debug, Clone)]
pub struct TrackMetrics {
    pub request_started_at: u64,
    pub play_next_started_at: u64,
    pub hydrate_ms: u64,
    pub pipeline_ms: u64,
    pub request_to_audio_ms: Option<u64>,
    pub metric_published: bool,
    pub logged: bool,
}

#[derive(Debug, Clone)]
pub struct MessageRef {
    pub channel_id: ChannelId,
    pub message_id: MessageId,
}

pub struct PlayerState {
    pub mode_247: bool,
    pub skip_votes: HashSet<u64>,
    pub queue: Vec<Track>,
    pub history: Vec<Track>,
    pub current: Option<Track>,
    pub active_handle: Option<TrackHandle>,
    pub paused: bool,
    pub current_message: Option<MessageRef>,
    pub play_nonce: u64,
    pub loop_mode: LoopMode,
    pub autoplay: bool,
    pub shuffle_active: bool,
    pub last_text_channel_id: Option<ChannelId>,
    pub lyric_messages: Vec<MessageRef>,
    pub consecutive_errors: u32,
    pub skip_requested: bool,
    pub skip_transition_active: bool,
    pub stop_requested: bool,
    pub autoplay_in_flight: bool,
    pub autoplay_seed_id: Option<String>,
    pub autoplay_candidates: Vec<Track>,
    pub current_metrics: Option<TrackMetrics>,
    pub preload_in_flight: HashSet<String>,
    pub voice_channel_id: Option<ChannelId>,
    pub voice_connected: bool,
    pub voice_reconnecting: u32,
    pub voice_reconnect_attempts: u32,
    pub voice_disconnect_notified: bool,
    pub paused_for_voice_reconnect: bool,
    pub youtube_status: YoutubeHealth,
    pub youtube_failure_reason: Option<String>,
    pub youtube_failure_kind: Option<YoutubeErrorKind>,
    pub youtube_last_failure_reason: Option<String>,
    pub youtube_last_failure_kind: Option<YoutubeErrorKind>,
    pub youtube_probe_in_flight: bool,
    pub youtube_last_checked_at: u64,
    pub youtube_last_failure_at: Option<u64>,
    pub youtube_next_probe_at: Option<u64>,
    pub offline_mode: bool,
    pub offline_mode_query: Option<String>,
    pub offline_mode_started_at: Option<u64>,
    pub playback_started_at: Option<u64>,
    pub finished_track: Option<Track>,
    pub sleep_until: Option<u64>,
    // Background task handles
    pub idle_timer: Option<JoinHandle<()>>,
    pub empty_channel_timer: Option<JoinHandle<()>>,
    pub sleep_timer: Option<JoinHandle<()>>,
    pub progress_timer: Option<JoinHandle<()>>,
    pub youtube_probe_timer: Option<JoinHandle<()>>,
    pub voice_reconnect_timer: Option<JoinHandle<()>>,
    pub skip_transition_timer: Option<JoinHandle<()>>,
}

impl PlayerState {
    fn new(mode_247: bool) -> Self {
        Self {
            mode_247,
            skip_votes: HashSet::new(),
            queue: Vec::new(),
            history: Vec::new(),
            current: None,
            active_handle: None,
            paused: false,
            current_message: None,
            play_nonce: 0,
            loop_mode: LoopMode::Off,
            autoplay: false,
            shuffle_active: false,
            last_text_channel_id: None,
            lyric_messages: Vec::new(),
            consecutive_errors: 0,
            skip_requested: false,
            skip_transition_active: false,
            stop_requested: false,
            autoplay_in_flight: false,
            autoplay_seed_id: None,
            autoplay_candidates: Vec::new(),
            current_metrics: None,
            preload_in_flight: HashSet::new(),
            voice_channel_id: None,
            voice_connected: false,
            voice_reconnecting: 0,
            voice_reconnect_attempts: 0,
            voice_disconnect_notified: false,
            paused_for_voice_reconnect: false,
            youtube_status: YoutubeHealth::Unknown,
            youtube_failure_reason: None,
            youtube_failure_kind: None,
            youtube_last_failure_reason: None,
            youtube_last_failure_kind: None,
            youtube_probe_in_flight: false,
            youtube_last_checked_at: 0,
            youtube_last_failure_at: None,
            youtube_next_probe_at: None,
            offline_mode: false,
            offline_mode_query: None,
            offline_mode_started_at: None,
            playback_started_at: None,
            finished_track: None,
            sleep_until: None,
            idle_timer: None,
            empty_channel_timer: None,
            sleep_timer: None,
            progress_timer: None,
            youtube_probe_timer: None,
            voice_reconnect_timer: None,
            skip_transition_timer: None,
        }
    }
}

pub struct GuildPlayer {
    pub guild_id: GuildId,
    pub deps: Arc<PlayerDeps>,
    pub state: Mutex<PlayerState>,
    play_next_mutex: Mutex<()>,
    now_playing_mutex: Mutex<()>,
    voice_mutex: Mutex<()>,
    core_handlers_attached: AtomicBool,
}

fn is_url(v: &str) -> bool {
    let l = v.trim().to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

fn track_identity(t: &Track) -> Option<String> {
    if !t.id.is_empty() {
        return Some(t.id.clone());
    }
    t.canonical_key
        .clone()
        .or_else(|| t.webpage_url.clone())
        .or_else(|| t.url.clone())
        .or_else(|| (!t.title.is_empty()).then(|| t.title.clone()))
}

fn clone_for_loop(track: &Track) -> Track {
    let mut c = track.clone();
    c.prepared_at = None;
    c.seek_seconds = 0;
    c
}

fn needs_autoplay_seed_hydration(track: &Track) -> bool {
    track.metadata_pending
        || track.id.is_empty()
        || track.uploader.is_empty()
        || track.uploader == "Loading..."
        || is_url(&track.title)
        || (track.url.as_deref().is_some_and(is_url) && track.id.len() != 11)
}

fn abort_timer(handle: &mut Option<JoinHandle<()>>) {
    if let Some(h) = handle.take()
        && tokio::task::try_id() != Some(h.id())
    {
        h.abort();
    }
}

fn format_timeout_duration_id(timeout_ms: u64) -> String {
    if timeout_ms < 60_000 {
        format!(
            "{} detik",
            (timeout_ms as f64 / 1_000.0).round().max(1.0) as u64
        )
    } else {
        format!(
            "{} menit",
            (timeout_ms as f64 / 60_000.0).round().max(1.0) as u64
        )
    }
}

fn classify_voice_channel_members(
    bot_id: UserId,
    members: impl IntoIterator<Item = (UserId, Option<bool>)>,
) -> (bool, Vec<UserId>) {
    let mut unknown = Vec::new();
    for (uid, is_bot) in members {
        if uid == bot_id {
            continue;
        }
        match is_bot {
            Some(false) => return (true, Vec::new()),
            Some(true) => {}
            None => unknown.push(uid),
        }
    }
    (false, unknown)
}

struct TrackEndHandler {
    player: Weak<GuildPlayer>,
    nonce: u64,
}

#[async_trait]
impl VoiceEventHandler for TrackEndHandler {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        let Some(player) = self.player.upgrade() else {
            return Some(Event::Cancel);
        };
        if let EventContext::Track(tracks) = ctx {
            for (track_state, _) in *tracks {
                match &track_state.playing {
                    PlayMode::Errored(err) => {
                        player.on_track_error(self.nonce, format!("{err:?}")).await;
                    }
                    PlayMode::End | PlayMode::Stop => {
                        player.on_track_end(self.nonce).await;
                    }
                    _ => {}
                }
            }
        }
        Some(Event::Cancel)
    }
}

struct TrackPlayableHandler {
    player: Weak<GuildPlayer>,
    nonce: u64,
}

#[async_trait]
impl VoiceEventHandler for TrackPlayableHandler {
    async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
        let Some(player) = self.player.upgrade() else {
            return Some(Event::Cancel);
        };
        player.on_track_playable(self.nonce).await;
        Some(Event::Cancel)
    }
}

struct CoreVoiceHandler {
    player: Weak<GuildPlayer>,
}

#[async_trait]
impl VoiceEventHandler for CoreVoiceHandler {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        let Some(player) = self.player.upgrade() else {
            return Some(Event::Cancel);
        };
        match ctx {
            EventContext::DriverConnect(_) | EventContext::DriverReconnect(_) => {
                player.on_driver_ready().await;
            }
            EventContext::DriverDisconnect(data) => {
                player.on_driver_disconnect(data.reason).await;
            }
            _ => {}
        }
        None
    }
}

impl GuildPlayer {
    pub fn new(guild_id: GuildId, deps: Arc<PlayerDeps>) -> Arc<Self> {
        tracing::info!("[GUILDPLAYER:{guild_id}] Creating GuildPlayer instance");
        let mode_247 = deps
            .playlists
            .get_guild_settings(&guild_id.to_string())
            .map(|s| s.mode_247)
            .unwrap_or(false);
        Arc::new(Self {
            guild_id,
            deps,
            state: Mutex::new(PlayerState::new(mode_247)),
            play_next_mutex: Mutex::new(()),
            now_playing_mutex: Mutex::new(()),
            voice_mutex: Mutex::new(()),
            core_handlers_attached: AtomicBool::new(false),
        })
    }

    pub async fn status(&self) -> PlayerStatus {
        let s = self.state.lock().await;
        PlayerStatus {
            connected: s.voice_connected && self.deps.songbird.get(self.guild_id).is_some(),
            queue_size: s.queue.len(),
            paused: s.paused,
            loop_mode: s.loop_mode,
            autoplay: s.autoplay,
            shuffle_active: s.shuffle_active,
            current: s.current.clone(),
            sleep_until: s.sleep_until,
            youtube_status: s.youtube_status,
            youtube_failure_reason: s.youtube_failure_reason.clone(),
            youtube_last_failure_reason: s.youtube_last_failure_reason.clone(),
            youtube_last_failure_kind: s.youtube_last_failure_kind,
            youtube_last_checked_at: s.youtube_last_checked_at,
            youtube_last_failure_at: s.youtube_last_failure_at,
            youtube_next_probe_at: s.youtube_next_probe_at,
            offline_mode: s.offline_mode,
            offline_mode_query: s.offline_mode_query.clone(),
            offline_mode_started_at: s.offline_mode_started_at,
            mode_247: s.mode_247,
        }
    }

    pub async fn current_voice_channel_id(&self) -> Option<ChannelId> {
        self.state.lock().await.voice_channel_id
    }

    pub async fn set_mode_247(self: &Arc<Self>, enabled: bool) -> bool {
        let should_reset_idle;
        let should_refresh_empty;
        {
            let mut s = self.state.lock().await;
            s.mode_247 = enabled;
            if enabled {
                abort_timer(&mut s.idle_timer);
                abort_timer(&mut s.empty_channel_timer);
                should_reset_idle = false;
                should_refresh_empty = false;
            } else {
                should_reset_idle = s.current.is_none() && s.voice_channel_id.is_some();
                should_refresh_empty = true;
            }
        }
        if should_reset_idle {
            self.reset_idle_timer().await;
        }
        if should_refresh_empty {
            self.refresh_empty_channel_timeout().await;
        }
        enabled
    }

    pub async fn set_normal_mode(self: &Arc<Self>, reason: &str) -> bool {
        let was_offline = {
            let mut s = self.state.lock().await;
            let prev = s.offline_mode;
            s.offline_mode = false;
            s.offline_mode_query = None;
            s.offline_mode_started_at = None;
            prev
        };
        if was_offline {
            tracing::info!("[MODE:{}] Offline mode disabled | reason={reason}", self.guild_id);
            let me = Arc::clone(self);
            tokio::spawn(async move {
                me.publish_now_playing("mode-update", false).await;
            });
        }
        was_offline
    }

    pub async fn enable_offline_mode(
        self: &Arc<Self>,
        voice_channel_id: ChannelId,
        text_channel_id: ChannelId,
        requester: Requester,
        query: &str,
    ) -> Result<Vec<Track>, String> {
        let request_started_at = now_unix_ms();
        let mut tracks = self
            .deps
            .audio_cache
            .resolve_query_to_tracks(
                query,
                Some(requester),
                Some(format!("Offline: {query}")),
                self.deps.config.max_playlist_tracks,
                true,
            )
            .await;

        if tracks.is_empty() {
            return Err(format!(
                "Cache lokal tidak menemukan lagu atau artis untuk \"{}\".",
                truncate(query, 120)
            ));
        }

        for t in &mut tracks {
            t.request_started_at = request_started_at;
        }

        {
            let mut s = self.state.lock().await;
            s.last_text_channel_id = Some(text_channel_id);
        }
        self.ensure_voice(voice_channel_id).await?;
        self.stop(false, false).await;

        {
            let mut s = self.state.lock().await;
            s.offline_mode = true;
            s.offline_mode_query = Some(query.to_string());
            s.offline_mode_started_at = Some(now_unix_ms());
            s.stop_requested = false;
            Self::insert_user_tracks_locked(&mut s, tracks.clone());
        }

        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.publish_now_playing("offline-mode", false).await;
            me.queue_play_next("offline-mode").await;
        });

        Ok(tracks)
    }

    pub async fn play_playlist(
        self: &Arc<Self>,
        voice_channel_id: ChannelId,
        text_channel_id: ChannelId,
        requester: Requester,
        name: &str,
        mut tracks: Vec<Track>,
    ) -> Result<Vec<Track>, String> {
        if tracks.is_empty() {
            return Err(format!("Playlist \"{name}\" tidak memiliki lagu."));
        }

        let request_started_at = now_unix_ms();
        {
            let mut s = self.state.lock().await;
            s.last_text_channel_id = Some(text_channel_id);
        }
        self.ensure_voice(voice_channel_id).await?;

        let now = now_unix_ms();
        for t in &mut tracks {
            t.requester = Some(requester.clone());
            t.added_at = now;
            t.original_query = Some(format!("Playlist: {name}"));
            t.request_started_at = request_started_at;
        }

        if let Some(first) = tracks.first_mut()
            && first.stream_url.is_none()
            && first.local_path.is_none()
        {
            if let Err(err) = self.deps.ytdlp.hydrate(first).await {
                tracing::warn!(
                    "[PLAYLIST:{}] first track pre-hydrate failed: {}",
                    self.guild_id,
                    err.message
                );
            }
        }

        let is_first = {
            let mut s = self.state.lock().await;
            let first = s.current.is_none();
            Self::insert_user_tracks_locked(&mut s, tracks.clone());
            first
        };

        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.publish_now_playing("queue-update", false).await;
            if is_first {
                me.queue_play_next("enqueue-playlist").await;
            } else {
                me.preload_upcoming_tracks().await;
            }
        });

        Ok(tracks)
    }

    pub async fn enqueue(
        self: &Arc<Self>,
        voice_channel_id: ChannelId,
        text_channel_id: ChannelId,
        requester: Requester,
        query: &str,
    ) -> Result<EnqueueOutcome, String> {
        let request_started_at = now_unix_ms();
        {
            let mut s = self.state.lock().await;
            s.last_text_channel_id = Some(text_channel_id);
        }

        let query_is_url = is_url(query);
        if !query_is_url {
            if let Some(mut local_track) = self
                .deps
                .audio_cache
                .resolve_query_to_track(
                    query,
                    Some(requester.clone()),
                    Some(query.to_string()),
                )
                .await
            {
                local_track.request_started_at = request_started_at;
                self.ensure_voice(voice_channel_id).await?;
                let (is_first_play, queue_len) = {
                    let mut s = self.state.lock().await;
                    let first = s.current.is_none();
                    Self::insert_user_tracks_locked(&mut s, vec![local_track.clone()]);
                    (first, s.queue.len())
                };
                let me = Arc::clone(self);
                tokio::spawn(async move {
                    me.publish_now_playing("queue-update", false).await;
                    if is_first_play {
                        me.queue_play_next("enqueue").await;
                    } else {
                        me.preload_upcoming_tracks().await;
                    }
                });
                return Ok(EnqueueOutcome {
                    kind: ResolveKind::Single,
                    playlist_title: None,
                    tracks: vec![local_track],
                    is_first_play,
                    from_cache: true,
                    failover: false,
                    queue_len,
                });
            }

            let (is_offline, yt_down) = {
                let s = self.state.lock().await;
                (s.offline_mode, s.youtube_status == YoutubeHealth::Down)
            };
            if is_offline {
                return Err(format!(
                    "Mode offline aktif dan cache lokal tidak menemukan \"{}\".",
                    truncate(query, 120)
                ));
            }
            if yt_down {
                if let Some(fb) = self
                    .build_cache_fallback_track(
                        requester.clone(),
                        format!("Cache failover untuk: {query}"),
                        query,
                        false,
                    )
                    .await
                {
                    self.ensure_voice(voice_channel_id).await?;
                    let (is_first_play, queue_len) = {
                        let mut s = self.state.lock().await;
                        let first = s.current.is_none();
                        Self::insert_user_tracks_locked(&mut s, vec![fb.clone()]);
                        (first, s.queue.len())
                    };
                    let me = Arc::clone(self);
                    tokio::spawn(async move {
                        me.publish_now_playing("queue-update", false).await;
                        if is_first_play {
                            me.queue_play_next("enqueue-failover").await;
                        } else {
                            me.preload_upcoming_tracks().await;
                        }
                    });
                    return Ok(EnqueueOutcome {
                        kind: ResolveKind::Single,
                        playlist_title: None,
                        tracks: vec![fb],
                        is_first_play,
                        from_cache: true,
                        failover: true,
                        queue_len,
                    });
                }
            }
        } else {
            let is_offline = self.state.lock().await.offline_mode;
            if is_offline {
                return Err("Mode offline aktif. URL YouTube tidak dapat digunakan.".into());
            }
        }

        {
            let mut s = self.state.lock().await;
            s.youtube_status = YoutubeHealth::Unknown;
            s.youtube_failure_reason = None;
        }

        let player_idle = self.state.lock().await.current.is_none();

        if let Ok(Some(hist)) = self
            .deps
            .playlists
            .find_history_match(&self.guild_id.to_string(), query)
        {
            let now = now_unix_ms();
            let mut track = Track {
                id: hist.track_id,
                title: hist.title,
                url: Some(hist.url.clone()),
                webpage_url: Some(hist.url),
                stream_url: None,
                local_path: None,
                duration: hist.duration,
                uploader: if hist.uploader.is_empty() {
                    "Unknown".into()
                } else {
                    hist.uploader
                },
                thumbnail: hist.thumbnail,
                source: hist.source,
                search_query: None,
                prepared_at: None,
                seek_seconds: 0,
                http_headers: None,
                metadata_pending: false,
                canonical_key: None,
                requester: Some(requester),
                added_at: now,
                original_query: Some(query.to_string()),
                request_started_at,
                offline_mode_track: false,
                failover_from_youtube: false,
                cache_status: None,
                cache_error: None,
            };
            if player_idle {
                let (voice_res, _) = tokio::join!(
                    self.ensure_voice(voice_channel_id),
                    self.deps.ytdlp.hydrate(&mut track)
                );
                voice_res?;
            } else {
                self.ensure_voice(voice_channel_id).await?;
            }
            let (is_first_play, queue_len) = {
                let mut s = self.state.lock().await;
                let first = s.current.is_none();
                Self::insert_user_tracks_locked(&mut s, vec![track.clone()]);
                (first, s.queue.len())
            };
            let me = Arc::clone(self);
            tokio::spawn(async move {
                me.publish_now_playing("queue-update", false).await;
                if is_first_play {
                    me.queue_play_next("enqueue-history").await;
                } else {
                    me.preload_upcoming_tracks().await;
                }
            });
            return Ok(EnqueueOutcome {
                kind: ResolveKind::Single,
                playlist_title: None,
                tracks: vec![track],
                is_first_play,
                from_cache: false,
                failover: false,
                queue_len,
            });
        }

        let (voice_res, resolve_res) = tokio::join!(
            self.ensure_voice(voice_channel_id),
            async {
                let mut res = self.deps.ytdlp.resolve(query, false).await;
                if player_idle
                    && let Ok(ref mut r) = res
                    && let Some(first) = r.tracks.first_mut()
                    && !has_fresh_stream_url(first)
                {
                    let _ = self.deps.ytdlp.hydrate(first).await;
                }
                res
            }
        );
        voice_res?;

        let resolved = match resolve_res {
            Ok(r) => {
                self.set_youtube_healthy().await;
                r
            }
            Err(err) => {
                if err.kind == YoutubeErrorKind::TrackUnavailable {
                    self.set_youtube_healthy().await;
                    return Err(format!(
                        "Lagu tidak tersedia atau dibatasi oleh YouTube: {}",
                        truncate(&err.message, 250)
                    ));
                }
                if err.kind != YoutubeErrorKind::ServiceUnavailable {
                    return Err(err.message);
                }

                self.set_youtube_unavailable(&err.message, err.kind).await;
                let Some(mut fb) = self
                    .build_cache_fallback_track(
                        requester,
                        format!("Cache failover untuk: {query}"),
                        query,
                        false,
                    )
                    .await
                else {
                    return Err(format!(
                        "YouTube sedang error dan cache lokal kosong: {}",
                        truncate(&err.message, 250)
                    ));
                };
                fb.request_started_at = request_started_at;

                let (is_first_play, queue_len) = {
                    let mut s = self.state.lock().await;
                    let first = s.current.is_none();
                    Self::insert_user_tracks_locked(&mut s, vec![fb.clone()]);
                    (first, s.queue.len())
                };
                let me = Arc::clone(self);
                tokio::spawn(async move {
                    me.publish_now_playing("queue-update", false).await;
                    if is_first_play {
                        me.queue_play_next("enqueue-failover").await;
                    } else {
                        me.preload_upcoming_tracks().await;
                    }
                });
                return Ok(EnqueueOutcome {
                    kind: ResolveKind::Single,
                    playlist_title: None,
                    tracks: vec![fb],
                    is_first_play,
                    from_cache: true,
                    failover: true,
                    queue_len,
                });
            }
        };

        let now = now_unix_ms();
        let mut tracks: Vec<Track> = resolved
            .tracks
            .into_iter()
            .map(|mut t| {
                t.requester = Some(requester.clone());
                t.added_at = now;
                t.original_query = Some(query.to_string());
                t.request_started_at = request_started_at;
                t
            })
            .collect();

        if resolved.kind == ResolveKind::Playlist
            && let Some(first) = tracks.first_mut()
            && let Err(err) = self.deps.ytdlp.hydrate(first).await
        {
            tracing::warn!(
                "[ENQUEUE:{}] first playlist track pre-hydrate failed: {}",
                self.guild_id,
                err.message
            );
        }

        let (is_first_play, queue_len) = {
            let mut s = self.state.lock().await;
            let first = s.current.is_none();
            Self::insert_user_tracks_locked(&mut s, tracks.clone());
            (first, s.queue.len())
        };

        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.publish_now_playing("queue-update", false).await;
            if is_first_play {
                me.queue_play_next("enqueue").await;
            } else {
                me.preload_upcoming_tracks().await;
            }
        });

        Ok(EnqueueOutcome {
            kind: resolved.kind,
            playlist_title: resolved.playlist_title,
            tracks,
            is_first_play,
            from_cache: false,
            failover: false,
            queue_len,
        })
    }

    fn insert_user_tracks_locked(s: &mut PlayerState, tracks: Vec<Track>) {
        s.stop_requested = false;
        s.shuffle_active = false;
        s.queue
            .retain(|t| t.requester.as_ref().map(|r| r.id.as_str()) != Some("autoplay"));
        s.autoplay_seed_id = None;
        s.autoplay_candidates.clear();
        s.queue.extend(tracks);
    }

    async fn build_cache_fallback_track(
        &self,
        requester: Requester,
        original_query: String,
        preferred_query: &str,
        allow_random: bool,
    ) -> Option<Track> {
        let exclude = {
            let s = self.state.lock().await;
            let mut set = HashSet::new();
            if let Some(c) = &s.current
                && let Some(k) = &c.canonical_key
            {
                set.insert(k.clone());
            }
            for t in &s.queue {
                if let Some(k) = &t.canonical_key {
                    set.insert(k.clone());
                }
            }
            for t in &s.history {
                if let Some(k) = &t.canonical_key {
                    set.insert(k.clone());
                }
            }
            set
        };

        let q = if preferred_query.is_empty() {
            original_query.as_str()
        } else {
            preferred_query
        };
        if let Some(best) = self
            .deps
            .audio_cache
            .get_best_match_track(q, &exclude, Some(requester.clone()), Some(original_query.clone()))
            .await
        {
            return Some(best);
        }
        if !allow_random {
            return None;
        }
        self.deps
            .audio_cache
            .get_autoplay_candidate(&exclude, Some(requester), Some(original_query))
            .await
    }

    pub async fn ensure_voice(self: &Arc<Self>, voice_channel_id: ChannelId) -> Result<(), String> {
        let _voice_guard = self.voice_mutex.lock().await;
        let already_in_channel = {
            let mut s = self.state.lock().await;
            s.voice_channel_id = Some(voice_channel_id);
            abort_timer(&mut s.voice_reconnect_timer);
            if s.voice_connected
                && let Some(call) = self.deps.songbird.get(self.guild_id)
            {
                let ch = call.lock().await.current_channel();
                ch.map(|c| c.0.get()) == Some(voice_channel_id.get())
            } else {
                false
            }
        };
        if already_in_channel {
            self.refresh_empty_channel_timeout().await;
            return Ok(());
        }

        {
            let mut s = self.state.lock().await;
            s.voice_reconnecting = s.voice_reconnecting.saturating_add(1);
        }

        let max_attempts = 2;
        let mut last_err = String::new();

        for attempt in 1..=max_attempts {
            match tokio::time::timeout(
                Duration::from_secs(25),
                self.deps.songbird.join(self.guild_id, voice_channel_id),
            )
            .await
            {
                Ok(Ok(call)) => {
                    if !self.core_handlers_attached.swap(true, Ordering::SeqCst) {
                        let mut handler = call.lock().await;
                        handler.add_global_event(
                            Event::Core(CoreEvent::DriverDisconnect),
                            CoreVoiceHandler {
                                player: Arc::downgrade(self),
                            },
                        );
                        handler.add_global_event(
                            Event::Core(CoreEvent::DriverConnect),
                            CoreVoiceHandler {
                                player: Arc::downgrade(self),
                            },
                        );
                        handler.add_global_event(
                            Event::Core(CoreEvent::DriverReconnect),
                            CoreVoiceHandler {
                                player: Arc::downgrade(self),
                            },
                        );
                    }
                    {
                        let mut s = self.state.lock().await;
                        s.voice_reconnecting = s.voice_reconnecting.saturating_sub(1);
                        s.voice_connected = true;
                        s.stop_requested = false;
                        s.voice_reconnect_attempts = 0;
                        s.voice_disconnect_notified = false;
                    }
                    self.reset_idle_timer().await;
                    self.refresh_empty_channel_timeout().await;
                    return Ok(());
                }
                Ok(Err(e)) => {
                    last_err = format!("{e:?}");
                }
                Err(_) => {
                    last_err = "The operation was aborted".to_string();
                }
            }

            let _ = self.deps.songbird.leave(self.guild_id).await;
            if attempt < max_attempts {
                tracing::warn!(
                    "[VOICE:{}] Join attempt {attempt} failed ({last_err}), retrying after 800ms...",
                    self.guild_id
                );
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
        }

        {
            let mut s = self.state.lock().await;
            s.voice_reconnecting = s.voice_reconnecting.saturating_sub(1);
            s.voice_connected = false;
            s.voice_channel_id = None;
        }

        if last_err.contains("aborted") {
            Err("Voice connection gagal siap dalam 25 detik. Handshake DAVE/E2EE belum selesai — coba lagi atau hubungi server Discord.".into())
        } else {
            Err(format!("Voice connection gagal: {last_err}"))
        }
    }

    async fn on_driver_ready(self: &Arc<Self>) {
        let handle_to_resume = {
            let mut s = self.state.lock().await;
            s.voice_connected = true;
            s.voice_reconnect_attempts = 0;
            s.voice_disconnect_notified = false;
            abort_timer(&mut s.voice_reconnect_timer);
            let should_resume = s.current.is_some() && (s.paused_for_voice_reconnect || s.paused);
            s.paused_for_voice_reconnect = false;
            if should_resume {
                s.paused = false;
                s.active_handle.clone()
            } else {
                None
            }
        };
        if let Some(h) = handle_to_resume {
            let _ = h.play();
        }
        self.refresh_empty_channel_timeout().await;
    }

    async fn on_driver_disconnect(self: &Arc<Self>, reason: Option<DisconnectReason>) {
        if matches!(
            reason,
            Some(DisconnectReason::Requested | DisconnectReason::AttemptDiscarded)
        ) {
            return;
        }
        let (stop_req, should_pause) = {
            let mut s = self.state.lock().await;
            s.voice_connected = false;
            if s.stop_requested || s.voice_reconnecting > 0 {
                return;
            }
            let pause = !s.paused_for_voice_reconnect && !s.paused && s.current.is_some();
            if pause {
                s.paused_for_voice_reconnect = true;
                s.paused = true;
            }
            (s.stop_requested, if pause { s.active_handle.clone() } else { None })
        };
        if stop_req {
            return;
        }
        if let Some(h) = should_pause {
            let _ = h.pause();
        }
        self.schedule_voice_reconnect().await;
    }

    fn schedule_voice_reconnect(
        self: &Arc<Self>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let me = Arc::clone(self);
        Box::pin(async move {
            let (delay_ms, notify, attempt) = {
                let mut s = me.state.lock().await;
                if s.voice_reconnect_timer.is_some()
                    || s.stop_requested
                    || s.voice_channel_id.is_none()
                {
                    return;
                }
                let next_attempt = s.voice_reconnect_attempts + 1;
                let shift = next_attempt.saturating_sub(1).min(10);
                let delay = (VOICE_RECONNECT_BASE_DELAY_MS * (1u64 << shift))
                    .min(VOICE_RECONNECT_MAX_DELAY_MS);
                let should_notify = !s.voice_disconnect_notified;
                s.voice_disconnect_notified = true;
                (delay, should_notify, next_attempt)
            };

            if notify {
                me.send_status_message(
                    "Koneksi voice terputus. Bot akan mencoba reconnect otomatis.",
                )
                .await;
            }

            let me2 = Arc::clone(&me);
            let handle = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                me2.recover_voice_connection(attempt).await;
            });

            let mut s = me.state.lock().await;
            s.voice_reconnect_timer = Some(handle);
        })
    }

    async fn recover_voice_connection(self: &Arc<Self>, attempt: u32) {
        let channel_id = {
            let mut s = self.state.lock().await;
            s.voice_reconnect_timer = None;
            if s.stop_requested {
                return;
            }
            s.voice_reconnect_attempts = attempt;
            s.voice_channel_id
        };

        let Some(ch_id) = channel_id else {
            return;
        };

        {
            let mut s = self.state.lock().await;
            s.voice_reconnecting = s.voice_reconnecting.saturating_add(1);
        }
        let _ = self.deps.songbird.leave(self.guild_id).await;
        tokio::time::sleep(Duration::from_millis(800)).await;

        let join_res = self.ensure_voice(ch_id).await;
        {
            let mut s = self.state.lock().await;
            s.voice_reconnecting = s.voice_reconnecting.saturating_sub(1);
        }

        match join_res {
            Ok(()) => {
                let handle = {
                    let mut s = self.state.lock().await;
                    let resume = s.current.is_some() && (s.paused_for_voice_reconnect || s.paused);
                    s.paused_for_voice_reconnect = false;
                    if resume {
                        s.paused = false;
                        s.active_handle.clone()
                    } else {
                        None
                    }
                };
                if let Some(h) = handle {
                    let _ = h.play();
                }
                self.send_status_message("Koneksi voice terputus. Berhasil reconnect otomatis.")
                    .await;
            }
            Err(err) => {
                let stop_req = self.state.lock().await.stop_requested;
                if attempt < VOICE_RECONNECT_MAX_ATTEMPTS && !stop_req {
                    self.send_status_message(&format!(
                        "Reconnect voice otomatis gagal ({attempt}/{VOICE_RECONNECT_MAX_ATTEMPTS}): {}. Akan coba lagi.",
                        truncate(&err, 160)
                    ))
                    .await;
                    self.schedule_voice_reconnect().await;
                } else {
                    {
                        let mut s = self.state.lock().await;
                        s.paused_for_voice_reconnect = false;
                    }
                    self.set_normal_mode("voice-reconnect-failed").await;
                    self.send_status_message(&format!(
                        "Reconnect voice otomatis gagal setelah {attempt} percobaan: {}. Gunakan /reconnect atau /play lagi.",
                        truncate(&err, 300)
                    ))
                    .await;
                }
            }
        }
    }

    pub async fn reset_idle_timer(self: &Arc<Self>) {
        let mut s = self.state.lock().await;
        abort_timer(&mut s.idle_timer);
        if s.mode_247 || s.voice_channel_id.is_none() {
            return;
        }
        let timeout_ms = self.deps.config.default_idle_timeout_ms;
        let me = Arc::clone(self);
        s.idle_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
            let still_idle = {
                let st = me.state.lock().await;
                !st.mode_247
                    && st.current.is_none()
                    && st.queue.is_empty()
                    && st.voice_channel_id.is_some()
            };
            if !still_idle {
                return;
            }
            tracing::info!("[VOICE:{}] Idle timeout elapsed, disconnecting", me.guild_id);
            me.stop(true, true).await;
            me.send_status_message(&format!(
                "Tidak ada lagu yang diputar selama {}. Bot disconnect otomatis.",
                format_timeout_duration_id(timeout_ms)
            ))
            .await;
        }));
    }

    pub async fn clear_empty_channel_timeout(&self) {
        let mut s = self.state.lock().await;
        abort_timer(&mut s.empty_channel_timer);
    }

    fn bot_user_id(&self) -> UserId {
        let cached = self.deps.cache.current_user().id;
        if cached.get() != 0 {
            cached
        } else {
            UserId::new(self.deps.config.client_id)
        }
    }

    fn cached_bot_voice_channel(&self) -> Option<ChannelId> {
        let bot_id = self.bot_user_id();
        self.deps
            .cache
            .guild(self.guild_id)?
            .voice_states
            .get(&bot_id)
            .and_then(|vs| vs.channel_id)
    }

    async fn resolve_effective_voice_channel(&self) -> Option<ChannelId> {
        let cached_vc = self.cached_bot_voice_channel();
        let mut s = self.state.lock().await;
        if let Some(ch) = cached_vc {
            if s.voice_channel_id != Some(ch) {
                tracing::info!(
                    "[VOICE:{}] Synced bot voice channel from cache: {:?} -> {}",
                    self.guild_id,
                    s.voice_channel_id,
                    ch
                );
                s.voice_channel_id = Some(ch);
            }
            return Some(ch);
        }
        if s.voice_connected {
            return s.voice_channel_id;
        }
        None
    }

    async fn has_human_listeners(&self, ch_id: ChannelId) -> bool {
        let bot_id = self.bot_user_id();
        let unknown_ids = {
            let Some(guild) = self.deps.cache.guild(self.guild_id) else {
                return true;
            };
            let members = guild
                .voice_states
                .values()
                .filter(|vs| vs.channel_id == Some(ch_id))
                .map(|vs| {
                    let is_bot = vs
                        .member
                        .as_ref()
                        .map(|m| m.user.bot)
                        .or_else(|| guild.members.get(&vs.user_id).map(|m| m.user.bot))
                        .or_else(|| self.deps.cache.user(vs.user_id).map(|u| u.bot));
                    (vs.user_id, is_bot)
                });
            let (has_human, unknown) = classify_voice_channel_members(bot_id, members);
            if has_human {
                return true;
            }
            unknown
        };

        for uid in unknown_ids {
            match self.guild_id.member(&self.deps.http, uid).await {
                Ok(member) => {
                    if !member.user.bot {
                        return true;
                    }
                }
                Err(_) => match uid.to_user(&self.deps.http).await {
                    Ok(user) => {
                        if !user.bot {
                            return true;
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            "[VOICE:{}] Failed to resolve voice member {uid} bot status: {err}",
                            self.guild_id
                        );
                        return true;
                    }
                },
            }
        }
        false
    }

    pub async fn on_bot_voice_state_update(self: &Arc<Self>, new_channel_id: Option<ChannelId>) {
        match new_channel_id {
            Some(new_ch) => {
                {
                    let mut s = self.state.lock().await;
                    if s.voice_channel_id != Some(new_ch) {
                        tracing::info!(
                            "[VOICE:{}] Bot moved voice channel: {:?} -> {}",
                            self.guild_id,
                            s.voice_channel_id,
                            new_ch
                        );
                        s.voice_channel_id = Some(new_ch);
                        abort_timer(&mut s.empty_channel_timer);
                    }
                }
                self.refresh_empty_channel_timeout().await;
            }
            None => {
                let should_stop = {
                    let s = self.state.lock().await;
                    s.voice_reconnecting == 0
                        && !s.stop_requested
                        && (s.voice_connected || s.voice_channel_id.is_some())
                };
                if should_stop {
                    tracing::info!(
                        "[VOICE:{}] Bot disconnected from voice channel externally; stopping playback",
                        self.guild_id
                    );
                    self.stop(true, true).await;
                }
            }
        }
    }

    pub async fn refresh_empty_channel_timeout(self: &Arc<Self>) {
        let mode_247 = self.state.lock().await.mode_247;
        let ch_id = self.resolve_effective_voice_channel().await;
        if mode_247 || ch_id.is_none() {
            self.clear_empty_channel_timeout().await;
            return;
        }
        let ch_id = ch_id.unwrap();
        if self.has_human_listeners(ch_id).await {
            self.clear_empty_channel_timeout().await;
            return;
        }

        let mut s = self.state.lock().await;
        if s.mode_247 {
            abort_timer(&mut s.empty_channel_timer);
            return;
        }
        if s.empty_channel_timer
            .as_ref()
            .is_some_and(|h| !h.is_finished())
        {
            return;
        }
        let timeout_ms = self.deps.config.empty_channel_timeout_ms;
        tracing::info!(
            "[VOICE:{}] Channel {} has no human listeners; scheduling auto-disconnect in {}ms",
            self.guild_id,
            ch_id,
            timeout_ms
        );
        let me = Arc::clone(self);
        s.empty_channel_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
            if me.state.lock().await.mode_247 {
                return;
            }
            let Some(current_ch) = me.resolve_effective_voice_channel().await else {
                return;
            };
            if me.has_human_listeners(current_ch).await {
                let mut st = me.state.lock().await;
                abort_timer(&mut st.empty_channel_timer);
                return;
            }
            tracing::info!(
                "[VOICE:{}] Channel {} stayed empty for {}ms; disconnecting",
                me.guild_id,
                current_ch,
                timeout_ms
            );
            me.stop(true, true).await;
            me.send_status_message(&format!(
                "Tidak ada listener di voice channel selama {}. Playback dihentikan dan bot disconnect.",
                format_timeout_duration_id(timeout_ms)
            ))
            .await;
        }));
    }

    async fn set_youtube_healthy(&self) {
        let mut s = self.state.lock().await;
        s.youtube_status = YoutubeHealth::Up;
        s.youtube_failure_reason = None;
        s.youtube_failure_kind = None;
        s.youtube_next_probe_at = None;
        abort_timer(&mut s.youtube_probe_timer);
    }

    fn set_youtube_unavailable(
        self: &Arc<Self>,
        reason: &str,
        kind: YoutubeErrorKind,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let me = Arc::clone(self);
        let reason_str = reason.to_string();
        Box::pin(async move {
            let mut s = me.state.lock().await;
            let msg = if reason_str.is_empty() {
                "YouTube sedang bermasalah".to_string()
            } else {
                reason_str
            };
            s.youtube_status = YoutubeHealth::Down;
            s.youtube_failure_reason = Some(msg.clone());
            s.youtube_failure_kind = Some(kind);
            s.youtube_last_failure_reason = Some(msg);
            s.youtube_last_failure_kind = Some(kind);
            s.youtube_last_failure_at = Some(now_unix_ms());
            s.youtube_next_probe_at = Some(now_unix_ms() + YOUTUBE_PROBE_COOLDOWN_MS);
            abort_timer(&mut s.youtube_probe_timer);

            let me2 = Arc::clone(&me);
            s.youtube_probe_timer = Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(YOUTUBE_PROBE_COOLDOWN_MS)).await;
                me2.probe_youtube_availability(true).await;
            }));
        })
    }

    async fn probe_youtube_availability(self: &Arc<Self>, force: bool) {
        {
            let mut s = self.state.lock().await;
            if s.offline_mode || s.youtube_probe_in_flight {
                return;
            }
            if !force && now_unix_ms().saturating_sub(s.youtube_last_checked_at) < YOUTUBE_PROBE_COOLDOWN_MS {
                return;
            }
            s.youtube_probe_in_flight = true;
        }

        match self.deps.ytdlp.resolve("music", true).await {
            Ok(_) => self.set_youtube_healthy().await,
            Err(err) => match err.kind {
                YoutubeErrorKind::ServiceUnavailable => {
                    self.set_youtube_unavailable(&err.message, err.kind).await;
                }
                YoutubeErrorKind::TrackUnavailable => self.set_youtube_healthy().await,
                YoutubeErrorKind::Unknown => {
                    tracing::warn!("[player:{}] youtube probe failed: {}", self.guild_id, err.message);
                }
            },
        }

        let has_current = {
            let mut s = self.state.lock().await;
            s.youtube_last_checked_at = now_unix_ms();
            s.youtube_probe_in_flight = false;
            s.current.is_some()
        };
        if has_current {
            self.publish_now_playing("youtube-probe", false).await;
        }
    }

    pub async fn get_youtube_status_label(&self) -> String {
        let s = self.state.lock().await;
        if s.offline_mode {
            return "Tidak digunakan (offline cache-only)".to_string();
        }
        match s.youtube_status {
            YoutubeHealth::Down => match &s.youtube_failure_reason {
                Some(r) => format!("Error, failover ke cache: {}", truncate(r, 120)),
                None => "Error, failover ke cache".to_string(),
            },
            YoutubeHealth::Up => "Normal".to_string(),
            YoutubeHealth::Unknown => "Belum diperiksa".to_string(),
        }
    }

    pub async fn get_elapsed_seconds(&self) -> f64 {
        let (current, handle, started_at) = {
            let s = self.state.lock().await;
            (s.current.clone(), s.active_handle.clone(), s.playback_started_at)
        };
        let Some(track) = current else {
            return 0.0;
        };
        if let Some(h) = handle
            && let Ok(info) = h.get_info().await
        {
            return info.position.as_secs_f64() + track.seek_seconds as f64;
        }
        if let Some(started) = started_at {
            let diff = now_unix_ms().saturating_sub(started) as f64 / 1000.0;
            return diff + track.seek_seconds as f64;
        }
        0.0
    }

    fn attach_track_events(self: &Arc<Self>, handle: &TrackHandle, nonce: u64) {
        let _ = handle.add_event(
            Event::Track(TrackEvent::End),
            TrackEndHandler {
                player: Arc::downgrade(self),
                nonce,
            },
        );
        let _ = handle.add_event(
            Event::Track(TrackEvent::Error),
            TrackEndHandler {
                player: Arc::downgrade(self),
                nonce,
            },
        );
        let _ = handle.add_event(
            Event::Track(TrackEvent::Playable),
            TrackPlayableHandler {
                player: Arc::downgrade(self),
                nonce,
            },
        );
    }

    async fn on_track_playable(self: &Arc<Self>, nonce: u64) {
        let should_publish = {
            let mut s = self.state.lock().await;
            if s.play_nonce != nonce {
                return;
            }
            let Some(ref mut metrics) = s.current_metrics else {
                return;
            };
            if metrics.request_to_audio_ms.is_some() {
                return;
            }
            let elapsed = now_unix_ms().saturating_sub(metrics.request_started_at);
            metrics.request_to_audio_ms = Some(elapsed);
            metrics.logged = true;
            tracing::info!(
                "[PLAYABLE:{}] request_to_audio={}ms hydrate={}ms pipeline={}ms",
                self.guild_id,
                elapsed,
                metrics.hydrate_ms,
                metrics.pipeline_ms
            );
            !metrics.metric_published
        };
        if should_publish {
            let me = Arc::clone(self);
            tokio::spawn(async move {
                me.publish_now_playing("playable", false).await;
            });
        }
    }

    async fn on_track_end(self: &Arc<Self>, nonce: u64) {
        let should_queue_next = {
            let mut s = self.state.lock().await;
            if s.play_nonce != nonce {
                return;
            }
            if s.skip_transition_active {
                s.skip_requested = false;
                s.stop_requested = false;
                s.playback_started_at = None;
                return;
            }

            abort_timer(&mut s.progress_timer);
            s.active_handle = None;
            s.paused = false;

            let finished = s.current.take();
            let was_skipped = s.skip_requested;
            let was_stopped = s.stop_requested;
            s.skip_requested = false;
            s.stop_requested = false;
            s.playback_started_at = None;

            if let Some(mut tr) = finished {
                s.consecutive_errors = 0;
                if was_stopped {
                    tr.seek_seconds = 0;
                } else if was_skipped {
                    tr.seek_seconds = 0;
                    s.history.push(tr.clone());
                    if s.history.len() > 25 {
                        let drop_n = s.history.len() - 25;
                        s.history.drain(0..drop_n);
                    }
                } else {
                    Self::handle_track_completion_locked(&mut s, &mut tr);
                }
                s.finished_track = Some(tr);
            }

            if was_stopped {
                s.skip_transition_active = false;
                false
            } else {
                true
            }
        };

        if !should_queue_next {
            self.reset_idle_timer().await;
        } else {
            self.queue_play_next("idle").await;
        }
    }

    async fn on_track_error(self: &Arc<Self>, nonce: u64, err_msg: String) {
        let action = {
            let mut s = self.state.lock().await;
            if s.play_nonce != nonce {
                return;
            }
            abort_timer(&mut s.progress_timer);
            s.active_handle = None;
            s.paused = false;
            s.consecutive_errors += 1;
            let count = s.consecutive_errors;
            (count, s.youtube_status)
        };

        let kind = classify_youtube_text(&err_msg);
        let is_service = kind == YoutubeErrorKind::ServiceUnavailable
            || is_transient_network_error(&err_msg);
        let is_track_unavail = kind == YoutubeErrorKind::TrackUnavailable;

        if is_service {
            self.set_youtube_unavailable(&err_msg, kind).await;
        } else if is_track_unavail {
            self.set_youtube_healthy().await;
            self.state.lock().await.consecutive_errors = 0;
        }

        let msg = if is_service {
            "Gangguan akses YouTube terdeteksi. Beralih ke cache lokal...".to_string()
        } else if is_track_unavail {
            "Lagu ini tidak tersedia atau dibatasi oleh YouTube. Melewati...".to_string()
        } else {
            format!("Playback error: {err_msg}. Mencoba lagu berikutnya...")
        };

        if action.0 < 3 {
            self.send_status_message(&msg).await;
            self.queue_play_next(if is_service { "youtube-failover" } else { "error" })
                .await;
        } else {
            {
                let mut s = self.state.lock().await;
                s.skip_transition_active = false;
            }
            self.send_status_message("Terlalu banyak error berturut-turut. Playback dihentikan.")
                .await;
            self.stop(false, true).await;
        }
    }

    pub fn handle_track_completion_locked(s: &mut PlayerState, track: &mut Track) {
        match s.loop_mode {
            LoopMode::Track => s.queue.insert(0, clone_for_loop(track)),
            LoopMode::Queue => s.queue.push(clone_for_loop(track)),
            LoopMode::Off => {}
        }
        track.seek_seconds = 0;
        s.history.push(track.clone());
        if s.history.len() > 25 {
            let drop_n = s.history.len() - 25;
            s.history.drain(0..drop_n);
        }
        if s.queue.len() <= 1 {
            s.shuffle_active = false;
        }
    }

    pub fn queue_play_next(
        self: &Arc<Self>,
        reason: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let me = Arc::clone(self);
        let reason_str = reason.to_string();
        Box::pin(async move {
            let _guard = me.play_next_mutex.lock().await;
            me.play_next_inner(&reason_str).await;
        })
    }

    async fn play_next_inner(self: &Arc<Self>, reason: &str) {
        let play_next_entered_at = now_unix_ms();
        let (skip_due_to_active, sleep_expired, need_autoplay) = {
            let mut s = self.state.lock().await;
            if is_resume_only_reason(reason) && (s.current.is_some() || s.stop_requested) {
                (true, false, false)
            } else {
                abort_timer(&mut s.idle_timer);
                let expired = s.sleep_until.is_some_and(|u| now_unix_ms() >= u);
                let need_auto = s.queue.is_empty() && s.autoplay;
                (false, expired, need_auto)
            }
        };

        if skip_due_to_active {
            return;
        }

        if sleep_expired {
            self.stop(true, true).await;
            return;
        }

        if need_autoplay {
            // Wait briefly if autoplay preparation is already running
            let wait_start = now_unix_ms();
            while self.state.lock().await.autoplay_in_flight {
                if now_unix_ms().saturating_sub(wait_start) > 15_000 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            if self.state.lock().await.queue.is_empty() {
                {
                    self.state.lock().await.autoplay_seed_id = None;
                }
                Box::pin(self.prepare_autoplay_track()).await;
            }
        }

        let (next_opt, nonce, use_fade_in) = {
            let mut s = self.state.lock().await;
            if s.queue.is_empty() {
                s.current = None;
                s.skip_transition_active = false;
                (None, s.play_nonce, false)
            } else {
                let next = s.queue.remove(0);
                s.current = Some(next.clone());
                s.play_nonce += 1;
                let fade = s.finished_track.is_some() && reason == "idle";
                s.finished_track = None;
                (Some(next), s.play_nonce, fade)
            }
        };

        let Some(mut next) = next_opt else {
            self.set_normal_mode("queue-finished").await;
            self.publish_idle_message().await;
            self.reset_idle_timer().await;
            return;
        };

        let play_next_started_at = now_unix_ms();
        let is_queue_advance = matches!(
            reason,
            "idle" | "track-unavailable" | "error" | "youtube-failover"
        );
        let is_autoplay_track = next
            .requester
            .as_ref()
            .is_some_and(|r| r.id == "autoplay");
        let mut metrics = TrackMetrics {
            request_started_at: if !is_queue_advance && !is_autoplay_track && next.request_started_at > 0 {
                next.request_started_at
            } else {
                play_next_entered_at
            },
            play_next_started_at,
            hydrate_ms: 0,
            pipeline_ms: 0,
            request_to_audio_ms: None,
            metric_published: false,
            logged: false,
        };

        // Wait if next track is currently preloading
        if !next.id.is_empty() {
            let wait_start = now_unix_ms();
            while self.state.lock().await.preload_in_flight.contains(&next.id) {
                if now_unix_ms().saturating_sub(wait_start) > 30_000 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }

        let hydrate_start = now_unix_ms();
        let prep_res = tokio::time::timeout(
            Duration::from_millis(TRACK_PREPARE_TIMEOUT_MS),
            self.prepare_track_for_playback(&mut next),
        )
        .await;

        let prep_err = match prep_res {
            Ok(Ok(())) => None,
            Ok(Err(msg)) => Some(msg),
            Err(_) => Some("persiapan track timeout setelah 45 detik".to_string()),
        };

        if let Some(err_msg) = prep_err {
            self.handle_play_next_failure(&next, &err_msg).await;
            return;
        }
        metrics.hydrate_ms = now_unix_ms().saturating_sub(hydrate_start);

        let pipeline_start = now_unix_ms();
        let preferred_client = self.deps.ytdlp.preferred_client();
        let (input, fallback_used) = match create_audio_pipeline(
            &self.deps.config,
            self.deps.ytdlp.http_client(),
            &next,
            use_fade_in,
            preferred_client,
        )
        .await
        {
            Ok(res) => res,
            Err(err) => {
                self.deps.ytdlp.invalidate_hydrate_cache(&next);
                self.handle_play_next_failure(&next, &err.message).await;
                return;
            }
        };
        if let Some(used_client) = fallback_used {
            self.deps.ytdlp.set_preferred_client(used_client);
        }
        metrics.pipeline_ms = now_unix_ms().saturating_sub(pipeline_start);

        if self.state.lock().await.play_nonce != nonce {
            return;
        }

        let Some(call) = self.deps.songbird.get(self.guild_id) else {
            self.handle_play_next_failure(&next, "Voice connection tidak tersedia")
                .await;
            return;
        };

        let already_playable = input.is_playable();
        let handle = {
            let mut driver = call.lock().await;
            let h = driver.play_only_input(input);
            if self.deps.config.default_volume != 100 {
                let _ = h.set_volume(self.deps.config.default_volume as f32 / 100.0);
            }
            self.attach_track_events(&h, nonce);
            h
        };
        if already_playable {
            let elapsed = now_unix_ms().saturating_sub(metrics.request_started_at);
            metrics.request_to_audio_ms = Some(elapsed);
            tracing::info!(
                "[PLAYABLE:{}] request_to_audio={}ms hydrate={}ms pipeline={}ms (direct)",
                self.guild_id,
                elapsed,
                metrics.hydrate_ms,
                metrics.pipeline_ms
            );
        }

        self.clear_lyric_messages().await;

        // Record history & metrics
        if let Some(url) = next.webpage_url.as_deref().or(next.url.as_deref()) {
            let _ = self.deps.playlists.record_history(
                &self.guild_id.to_string(),
                &next.id,
                &next.title,
                url,
                &next.uploader,
                next.duration,
                next.thumbnail.as_deref(),
                &next.source,
            );
        }
        metrics.logged = true;
        tracing::info!(
            "[timing:{}] \"{}\" hydrate={}ms pipeline={}ms",
            self.guild_id,
            truncate(&next.title, 80),
            metrics.hydrate_ms,
            metrics.pipeline_ms
        );

        let meta_pending = next.metadata_pending;
        {
            let mut s = self.state.lock().await;
            s.skip_votes.clear();
            s.skip_transition_active = false;
            abort_timer(&mut s.skip_transition_timer);
            s.stop_requested = false;
            s.paused = false;
            s.playback_started_at = Some(now_unix_ms());
            s.current = Some(next.clone());
            s.active_handle = Some(handle);
            s.current_metrics = Some(metrics);
        }

        let me = Arc::clone(self);
        let reason_owned = reason.to_string();
        tokio::spawn(async move {
            me.publish_now_playing(&reason_owned, true).await;
            me.start_progress_timer().await;
        });

        let me_bg = Arc::clone(self);
        tokio::spawn(async move {
            if meta_pending {
                let mut cloned = {
                    let s = me_bg.state.lock().await;
                    s.current.clone()
                };
                if let Some(ref mut tr) = cloned
                    && me_bg.deps.ytdlp.hydrate_metadata(tr).await.is_ok()
                {
                    let mut s = me_bg.state.lock().await;
                    if s.current.as_ref().map(|c| &c.id) == Some(&tr.id) {
                        s.current = Some(tr.clone());
                    }
                    drop(s);
                    me_bg.publish_now_playing("metadata", false).await;
                }
            }
            me_bg.preload_upcoming_tracks().await;
            let need_auto = {
                let s = me_bg.state.lock().await;
                s.autoplay && s.queue.is_empty()
            };
            if need_auto {
                Box::pin(me_bg.prepare_autoplay_track()).await;
            }
        });
    }

    async fn handle_play_next_failure(self: &Arc<Self>, failed_track: &Track, err_msg: &str) {
        let kind = classify_youtube_text(err_msg);
        let is_track_unavail = kind == YoutubeErrorKind::TrackUnavailable;
        let is_network = is_transient_network_error(err_msg);
        let is_service = kind == YoutubeErrorKind::ServiceUnavailable || is_network;

        if is_track_unavail {
            self.set_youtube_healthy().await;
            {
                let mut s = self.state.lock().await;
                s.consecutive_errors = 0;
                s.current = None;
            }
            self.send_status_message(&format!(
                "Lagu \"{}\" tidak tersedia, dihapus, atau dibatasi oleh YouTube. Melewati lagu ini...",
                failed_track.title
            ))
            .await;
            let me = Arc::clone(self);
            tokio::spawn(async move { me.queue_play_next("track-unavailable").await });
            return;
        }

        if is_service {
            if is_network {
                self.send_status_message(
                    "⚠️ Gangguan jaringan terdeteksi saat menyiapkan lagu. Mencoba beralih ke cache...",
                )
                .await;
            }
            self.set_youtube_unavailable(err_msg, kind).await;
            let allow_rand = failed_track
                .requester
                .as_ref()
                .is_some_and(|r| r.id == "autoplay");
            let pref = format!(
                "{} {} {}",
                failed_track.title,
                failed_track.uploader,
                failed_track.original_query.as_deref().unwrap_or("")
            );
            if let Some(fb) = self
                .build_cache_fallback_track(
                    failed_track.requester.clone().unwrap_or(Requester {
                        id: "autoplay".into(),
                        name: "Cache Failover".into(),
                    }),
                    format!("Cache failover untuk: {}", failed_track.title),
                    pref.trim(),
                    allow_rand,
                )
                .await
            {
                if !is_network {
                    self.send_status_message(
                        "YouTube sedang error. Bot beralih memutar lagu dari cache lokal yang tersedia.",
                    )
                    .await;
                }
                {
                    let mut s = self.state.lock().await;
                    s.current = None;
                    s.queue.insert(0, fb);
                }
                let me = Arc::clone(self);
                tokio::spawn(async move { me.queue_play_next("youtube-failover").await });
                return;
            }
        }

        let err_count = {
            let mut s = self.state.lock().await;
            s.consecutive_errors += 1;
            s.current = None;
            s.consecutive_errors
        };

        if err_count < 3 {
            let msg = if is_network {
                "⚠️ Gagal memutar karena gangguan jaringan. Mencoba lagu berikutnya...".to_string()
            } else {
                format!(
                    "Gagal memutar \"{}\": {}. Melewati...",
                    failed_track.title, err_msg
                )
            };
            self.send_status_message(&msg).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let me = Arc::clone(self);
            tokio::spawn(async move { me.queue_play_next("fallback").await });
        } else {
            self.send_status_message(&format!(
                "❌ Terjadi kesalahan berulang ({err_count}x). Menghentikan playback."
            ))
            .await;
            self.stop(false, true).await;
        }
    }

    async fn prepare_track_for_playback(&self, track: &mut Track) -> Result<(), String> {
        if track.local_path.is_some() {
            track.cache_status = Some("cached".into());
            track.cache_error = None;
            return Ok(());
        }
        if self.deps.audio_cache.hydrate_local_reference(track).await && track.local_path.is_some() {
            track.cache_status = Some("cached".into());
            track.cache_error = None;
            return Ok(());
        }
        let (offline, yt_down) = {
            let s = self.state.lock().await;
            (s.offline_mode, s.youtube_status == YoutubeHealth::Down)
        };
        if offline {
            return Err(format!(
                "Mode offline aktif dan \"{}\" tidak tersedia di cache lokal.",
                truncate(&track.title, 80)
            ));
        }
        if yt_down {
            return Err("YouTube sedang error, playback dibatasi ke lagu cache lokal.".into());
        }
        if track.metadata_pending {
            self.deps
                .ytdlp
                .hydrate_metadata(track)
                .await
                .map_err(|e| e.message)?;
        } else if !has_fresh_stream_url(track) {
            self.deps
                .ytdlp
                .hydrate(track)
                .await
                .map_err(|e| e.message)?;
        }
        track.cache_status = Some(
            if track.local_path.is_some() {
                "cached"
            } else {
                "skipped"
            }
            .into(),
        );
        track.cache_error = None;
        Ok(())
    }

    async fn preload_upcoming_tracks(self: &Arc<Self>) {
        let next_opt = {
            let mut s = self.state.lock().await;
            let Some(next) = s.queue.first().cloned() else {
                return;
            };
            if next.id.is_empty() || s.preload_in_flight.contains(&next.id) {
                return;
            }
            s.preload_in_flight.insert(next.id.clone());
            Some(next)
        };
        let Some(mut next) = next_opt else { return };
        let id = next.id.clone();

        if let Err(err) = self.prepare_track_for_playback(&mut next).await {
            tracing::warn!("[PRELOAD:{}] preload failed for {}: {err}", self.guild_id, next.title);
        } else {
            let mut s = self.state.lock().await;
            if let Some(slot) = s.queue.iter_mut().find(|t| t.id == id) {
                *slot = next;
            }
        }
        self.state.lock().await.preload_in_flight.remove(&id);
    }

    fn pop_cached_autoplay_candidate_locked(s: &mut PlayerState, seed_id: &str) -> Option<Track> {
        while !s.autoplay_candidates.is_empty() {
            let cand = s.autoplay_candidates.remove(0);
            let is_dup = cand.id == seed_id
                || s.queue.iter().any(|t| t.id == cand.id)
                || s.history.iter().any(|t| t.id == cand.id)
                || s.current.as_ref().is_some_and(|c| c.id == cand.id);
            if !is_dup {
                return Some(cand);
            }
        }
        None
    }

    async fn finalize_and_push_autoplay(
        self: &Arc<Self>,
        mut prepared: Track,
        seed_key: &Option<String>,
    ) {
        prepared.requester = Some(Requester {
            id: "autoplay".into(),
            name: "Autoplay".into(),
        });
        prepared.added_at = now_unix_ms();
        prepared.original_query = Some("Autoplay Suggestion".into());
        let _ = self.deps.ytdlp.hydrate(&mut prepared).await;

        let (pushed, should_resume) = {
            let mut s = self.state.lock().await;
            if &s.autoplay_seed_id != seed_key {
                (false, false)
            } else {
                let is_dup = s.queue.iter().any(|t| t.id == prepared.id)
                    || s.history.iter().any(|t| t.id == prepared.id)
                    || s.current.as_ref().is_some_and(|c| c.id == prepared.id);
                if !is_dup {
                    s.queue.push(prepared);
                    s.shuffle_active = false;
                    (true, s.current.is_none() && !s.stop_requested)
                } else {
                    (false, false)
                }
            }
        };
        if pushed {
            self.publish_now_playing("queue-update", false).await;
            if should_resume && self.play_next_mutex.try_lock().is_ok() {
                let me = Arc::clone(self);
                tokio::spawn(async move { me.queue_play_next("autoplay-ready").await });
            }
        }
    }

    pub async fn prepare_autoplay_track(self: &Arc<Self>) {
        let (seed, seed_key, offline, yt_down) = {
            let mut s = self.state.lock().await;
            let seed = s.current.clone().or_else(|| s.history.last().cloned());
            let Some(seed) = seed else { return };
            if !s.autoplay {
                return;
            }
            if !s.queue.is_empty() {
                drop(s);
                self.preload_upcoming_tracks().await;
                return;
            }
            let key = track_identity(&seed);
            if s.autoplay_in_flight && s.autoplay_seed_id == key {
                return;
            }
            s.autoplay_in_flight = true;
            s.autoplay_seed_id = key.clone();
            (seed, key, s.offline_mode, s.youtube_status == YoutubeHealth::Down)
        };

        let mut seed_mut = seed;
        let finish_guard = || async {
            let mut s = self.state.lock().await;
            if s.autoplay_seed_id == seed_key || s.autoplay_seed_id.is_none() {
                s.autoplay_in_flight = false;
            }
        };

        if offline || yt_down {
            if let Some(cached) = self
                .build_cache_fallback_track(
                    Requester {
                        id: "autoplay".into(),
                        name: "Autoplay Cache".into(),
                    },
                    "Cache Autoplay".into(),
                    &format!("{} {}", seed_mut.title, seed_mut.uploader),
                    true,
                )
                .await
            {
                let should_resume = {
                    let mut s = self.state.lock().await;
                    if s.autoplay_seed_id == seed_key {
                        s.queue.push(cached);
                        s.shuffle_active = false;
                        s.current.is_none() && !s.stop_requested
                    } else {
                        false
                    }
                };
                self.publish_now_playing("queue-update", false).await;
                if should_resume && self.play_next_mutex.try_lock().is_ok() {
                    let me = Arc::clone(self);
                    tokio::spawn(async move { me.queue_play_next("autoplay-cache-ready").await });
                }
            }
            finish_guard().await;
            return;
        }

        let cached_cand = {
            let mut s = self.state.lock().await;
            Self::pop_cached_autoplay_candidate_locked(&mut s, &seed_mut.id)
        };

        if let Some(prepared) = cached_cand {
            self.finalize_and_push_autoplay(prepared, &seed_key).await;
            finish_guard().await;
            return;
        }

        if needs_autoplay_seed_hydration(&seed_mut) {
            let _ = self.deps.ytdlp.hydrate_metadata(&mut seed_mut).await;
        }

        let query = if seed_mut.source == "youtube" && seed_mut.id.len() == 11 {
            format!("https://www.youtube.com/watch?v={}&list=RD{}", seed_mut.id, seed_mut.id)
        } else {
            let seed_hint = if seed_mut.uploader.is_empty() || seed_mut.uploader == "Unknown" {
                seed_mut.title.as_str()
            } else {
                seed_mut.uploader.as_str()
            };
            format!("ytsearch5:{seed_hint} best hits audio")
        };

        match self.deps.ytdlp.resolve(&query, false).await {
            Ok(auto) => {
                let history_ids: HashSet<String> = {
                    let s = self.state.lock().await;
                    s.history.iter().map(|h| h.id.clone()).collect()
                };
                let candidates: Vec<Track> = auto
                    .tracks
                    .iter()
                    .filter(|t| t.id != seed_mut.id && !history_ids.contains(&t.id))
                    .cloned()
                    .collect();
                let chosen = if !candidates.is_empty() {
                    let top_n = candidates.len().min(5);
                    let pick_idx = rand::Rng::gen_range(&mut rand::thread_rng(), 0..top_n);
                    let chosen_track = candidates[pick_idx].clone();
                    let remaining: Vec<Track> = candidates
                        .into_iter()
                        .enumerate()
                        .filter_map(|(idx, tr)| (idx != pick_idx).then_some(tr))
                        .take(12)
                        .collect();
                    let mut s = self.state.lock().await;
                    if s.autoplay_seed_id == seed_key {
                        s.autoplay_candidates = remaining;
                    }
                    Some(chosen_track)
                } else {
                    auto.tracks.into_iter().next()
                };

                if let Some(prepared) = chosen {
                    self.finalize_and_push_autoplay(prepared, &seed_key).await;
                }
            }
            Err(err) => {
                let is_service = err.kind == YoutubeErrorKind::ServiceUnavailable;
                if is_service {
                    self.set_youtube_unavailable(&err.message, err.kind).await;
                    if let Some(cached) = self
                        .build_cache_fallback_track(
                            Requester {
                                id: "autoplay".into(),
                                name: "Autoplay Cache".into(),
                            },
                            format!("Cache failover autoplay: {}", seed_mut.title),
                            &format!("{} {}", seed_mut.title, seed_mut.uploader),
                            true,
                        )
                        .await
                    {
                        let should_resume = {
                            let mut s = self.state.lock().await;
                            if s.autoplay_seed_id == seed_key {
                                s.queue.push(cached);
                                s.shuffle_active = false;
                                s.current.is_none() && !s.stop_requested
                            } else {
                                false
                            }
                        };
                        self.publish_now_playing("queue-update", false).await;
                        if should_resume && self.play_next_mutex.try_lock().is_ok() {
                            let me = Arc::clone(self);
                            tokio::spawn(async move {
                                me.queue_play_next("autoplay-failover-ready").await
                            });
                        }
                    }
                } else {
                    tracing::warn!("[AUTOPLAY:{}] autoplay prepare failed: {}", self.guild_id, err.message);
                }
            }
        }

        finish_guard().await;
    }

    pub async fn skip(self: &Arc<Self>) -> Result<bool, String> {
        let request_started_at = now_unix_ms();
        let (has_current, skip_active, is_idle, can_crossfade, cur_track, next_track) = {
            let mut s = self.state.lock().await;
            if s.current.is_none() {
                return Err("Tidak ada lagu yang sedang diputar".into());
            }
            if s.skip_transition_active {
                return Ok(false);
            }
            s.consecutive_errors = 0;
            s.skip_requested = true;
            s.skip_transition_active = true;
            s.play_nonce += 1;

            let me = Arc::clone(self);
            abort_timer(&mut s.skip_transition_timer);
            s.skip_transition_timer = Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(8)).await;
                me.state.lock().await.skip_transition_active = false;
            }));

            let idle = s.active_handle.is_none();
            let cur = s.current.clone();
            if let Some(first) = s.queue.first_mut() {
                first.request_started_at = request_started_at;
            }
            let nxt = s.queue.first().cloned();
            let cross = cur.as_ref().is_some_and(|c| c.local_path.is_some())
                && nxt.as_ref().is_some_and(|n| n.local_path.is_some());
            (true, false, idle, cross, cur, nxt)
        };
        let _ = (has_current, skip_active);

        if is_idle {
            {
                let mut s = self.state.lock().await;
                if let Some(mut cur) = s.current.take() {
                    cur.seek_seconds = 0;
                    s.history.push(cur);
                    if s.history.len() > 25 {
                        let d = s.history.len() - 25;
                        s.history.drain(0..d);
                    }
                }
                s.skip_requested = false;
                s.skip_transition_active = false;
                abort_timer(&mut s.skip_transition_timer);
            }
            let me = Arc::clone(self);
            tokio::spawn(async move { me.queue_play_next("skip").await });
            return Ok(true);
        }

        if can_crossfade
            && let (Some(cur), Some(mut nxt)) = (cur_track, next_track)
        {
            let pos = self.get_elapsed_seconds().await;
            let remaining = if cur.duration > 0 {
                cur.duration as f64 - pos
            } else {
                4.0
            };
            if remaining >= 1.0
                && self.prepare_track_for_playback(&mut nxt).await.is_ok()
                && let Ok(input) =
                    create_crossfade_pipeline(&self.deps.config, &cur, &nxt, pos).await
                && let Some(call) = self.deps.songbird.get(self.guild_id)
            {
                let started_ms = now_unix_ms();
                let nonce = {
                    let mut s = self.state.lock().await;
                    if !s.queue.is_empty() {
                        s.queue.remove(0);
                    }
                    let mut cur_done = cur.clone();
                    cur_done.seek_seconds = 0;
                    s.history.push(cur_done);
                    if s.history.len() > 25 {
                        let d = s.history.len() - 25;
                        s.history.drain(0..d);
                    }
                    s.current = Some(nxt.clone());
                    s.skip_votes.clear();
                    s.playback_started_at = Some(started_ms);
                    s.current_metrics = Some(TrackMetrics {
                        request_started_at,
                        play_next_started_at: request_started_at,
                        hydrate_ms: 0,
                        pipeline_ms: started_ms.saturating_sub(request_started_at),
                        request_to_audio_ms: None,
                        metric_published: false,
                        logged: false,
                    });
                    s.play_nonce
                };

                let handle = {
                    let mut driver = call.lock().await;
                    let h = driver.play_only_input(input);
                    self.attach_track_events(&h, nonce);
                    h
                };
                {
                    let mut s = self.state.lock().await;
                    s.active_handle = Some(handle);
                    s.skip_transition_active = false;
                    abort_timer(&mut s.skip_transition_timer);
                }
                self.clear_lyric_messages().await;
                self.publish_now_playing("skip-crossfade", true).await;
                self.start_progress_timer().await;
                return Ok(true);
            }
        }

        // Standard skip: stop active track and trigger queue_play_next.
        // Keep skip_transition_active=true until play_next_inner starts the next track (or 8s timer).
        let handle = {
            let mut s = self.state.lock().await;
            s.skip_requested = true;
            if let Some(mut cur) = s.current.take() {
                cur.seek_seconds = 0;
                s.history.push(cur);
                if s.history.len() > 25 {
                    let d = s.history.len() - 25;
                    s.history.drain(0..d);
                }
            }
            s.skip_requested = false;
            s.paused = false;
            s.playback_started_at = None;
            abort_timer(&mut s.progress_timer);
            s.active_handle.take()
        };
        if let Some(h) = handle {
            let _ = h.stop();
        }
        let me = Arc::clone(self);
        tokio::spawn(async move { me.queue_play_next("skip").await });
        Ok(true)
    }

    pub fn stop(
        self: &Arc<Self>,
        disconnect: bool,
        reset_playback_mode: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let me = Arc::clone(self);
        Box::pin(async move {
            let (handle, current_msg, keep_voice_timers) = {
                let mut s = me.state.lock().await;
                s.queue.clear();
                s.current = None;
                s.finished_track = None;
                s.current_metrics = None;
                s.playback_started_at = None;
                s.loop_mode = LoopMode::Off;
                s.autoplay = false;
                s.autoplay_candidates.clear();
                s.shuffle_active = false;
                s.consecutive_errors = 0;
                s.play_nonce += 1;
                s.stop_requested = true;
                s.skip_transition_active = false;
                abort_timer(&mut s.skip_transition_timer);
                abort_timer(&mut s.voice_reconnect_timer);
                s.voice_reconnect_attempts = 0;
                s.voice_disconnect_notified = false;
                s.paused_for_voice_reconnect = false;
                abort_timer(&mut s.idle_timer);
                abort_timer(&mut s.empty_channel_timer);
                abort_timer(&mut s.progress_timer);
                abort_timer(&mut s.sleep_timer);
                s.sleep_until = None;
                s.paused = false;
                s.preload_in_flight.clear();
                if disconnect {
                    s.voice_connected = false;
                    s.voice_channel_id = None;
                }
                let keep = !disconnect && !s.mode_247 && s.voice_channel_id.is_some();
                (s.active_handle.take(), s.current_message.take(), keep)
            };

            if reset_playback_mode {
                me.set_normal_mode(if disconnect { "disconnect" } else { "stop" })
                    .await;
            }
            if let Some(h) = handle {
                let _ = h.stop();
            }
            me.clear_lyric_messages().await;
            if let Some(m) = current_msg {
                let _ = m.channel_id.delete_message(&me.deps.http, m.message_id).await;
            }
            if disconnect {
                if let Err(err) = me.deps.songbird.leave(me.guild_id).await
                    && !matches!(err, JoinError::NoCall)
                {
                    tracing::warn!("[VOICE:{}] songbird.leave failed: {err:?}", me.guild_id);
                }
            } else if keep_voice_timers {
                me.reset_idle_timer().await;
                me.refresh_empty_channel_timeout().await;
            }
        })
    }

    pub async fn toggle_pause(self: &Arc<Self>) -> Result<bool, String> {
        let (handle, new_paused) = {
            let mut s = self.state.lock().await;
            if s.current.is_none() {
                return Err("Tidak ada lagu yang sedang diputar".into());
            }
            s.paused = !s.paused;
            (s.active_handle.clone(), s.paused)
        };
        if let Some(h) = handle {
            if new_paused {
                let _ = h.pause();
            } else {
                let _ = h.play();
            }
        }
        let me = Arc::clone(self);
        tokio::spawn(async move { me.publish_now_playing("update", false).await });
        Ok(new_paused)
    }

    pub async fn pause(self: &Arc<Self>) -> Result<bool, String> {
        let (handle, changed) = {
            let mut s = self.state.lock().await;
            if s.current.is_none() {
                return Err("Tidak ada lagu yang sedang diputar".into());
            }
            if s.paused {
                return Ok(false);
            }
            s.paused = true;
            (s.active_handle.clone(), true)
        };
        if let Some(h) = handle {
            let _ = h.pause();
        }
        let me = Arc::clone(self);
        tokio::spawn(async move { me.publish_now_playing("update", false).await });
        Ok(changed)
    }

    pub async fn resume(self: &Arc<Self>) -> Result<bool, String> {
        let (handle, changed) = {
            let mut s = self.state.lock().await;
            if s.current.is_none() {
                return Err("Tidak ada lagu yang sedang diputar".into());
            }
            if !s.paused {
                return Ok(false);
            }
            s.paused = false;
            (s.active_handle.clone(), true)
        };
        if let Some(h) = handle {
            let _ = h.play();
        }
        let me = Arc::clone(self);
        tokio::spawn(async move { me.publish_now_playing("update", false).await });
        Ok(changed)
    }

    pub async fn seek(self: &Arc<Self>, seconds: i64) -> Result<(), String> {
        let request_started_at = now_unix_ms();
        let handle = {
            let mut s = self.state.lock().await;
            let Some(mut cur) = s.current.take() else {
                return Err("Tidak ada lagu yang sedang diputar".into());
            };
            cur.seek_seconds = seconds.max(0) as u64;
            cur.request_started_at = request_started_at;
            s.queue.insert(0, cur);
            s.play_nonce += 1;
            abort_timer(&mut s.progress_timer);
            s.active_handle.take()
        };
        if let Some(h) = handle {
            let _ = h.stop();
        }
        let me = Arc::clone(self);
        tokio::spawn(async move { me.queue_play_next("seek").await });
        Ok(())
    }

    pub async fn replay(self: &Arc<Self>) -> Result<Track, String> {
        let track = {
            let s = self.state.lock().await;
            s.current
                .clone()
                .ok_or_else(|| "Tidak ada lagu yang sedang diputar".to_string())?
        };
        self.seek(0).await?;
        Ok(track)
    }

    pub async fn skipto(self: &Arc<Self>, position: usize) -> Result<Track, String> {
        let request_started_at = now_unix_ms();
        let (target, has_current) = {
            let mut s = self.state.lock().await;
            if position < 1 || position > s.queue.len() {
                return Err("Posisi queue tidak valid".into());
            }
            if position > 1 {
                s.queue.drain(0..(position - 1));
            }
            s.queue[0].request_started_at = request_started_at;
            (s.queue[0].clone(), s.current.is_some())
        };

        if has_current {
            if !self.skip().await? {
                return Err("Transisi skip sebelumnya masih diproses".into());
            }
        } else {
            let me = Arc::clone(self);
            tokio::spawn(async move { me.queue_play_next("skipto").await });
        }
        Ok(target)
    }

    pub async fn previous(self: &Arc<Self>) -> Result<Track, String> {
        let request_started_at = now_unix_ms();
        let (prev_track, handle) = {
            let mut s = self.state.lock().await;
            let Some(mut prev) = s.history.pop() else {
                return Err("Tidak ada riwayat lagu sebelumnya".into());
            };
            prev.seek_seconds = 0;
            prev.request_started_at = request_started_at;
            if let Some(mut cur) = s.current.take() {
                cur.seek_seconds = 0;
                s.queue.insert(0, cur);
            }
            s.queue.insert(0, prev.clone());
            s.play_nonce += 1;
            abort_timer(&mut s.progress_timer);
            (prev, s.active_handle.take())
        };
        if let Some(h) = handle {
            let _ = h.stop();
        }
        let me = Arc::clone(self);
        tokio::spawn(async move { me.queue_play_next("previous").await });
        Ok(prev_track)
    }

    pub async fn shuffle(self: &Arc<Self>) -> usize {
        let len = {
            let mut s = self.state.lock().await;
            s.queue.shuffle(&mut rand::thread_rng());
            s.shuffle_active = s.queue.len() > 1;
            s.queue.len()
        };
        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.preload_upcoming_tracks().await;
            me.publish_now_playing("queue-update", false).await;
        });
        len
    }

    pub async fn move_track(self: &Arc<Self>, from: usize, to: usize) -> Result<(), String> {
        {
            let mut s = self.state.lock().await;
            s.shuffle_active = false;
            if from < 1 || from > s.queue.len() || to < 1 || to > s.queue.len() {
                return Err("Posisi queue tidak valid".into());
            }
            let track = s.queue.remove(from - 1);
            s.queue.insert(to - 1, track);
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.preload_upcoming_tracks().await;
            me.publish_now_playing("queue-update", false).await;
        });
        Ok(())
    }

    pub async fn remove(self: &Arc<Self>, position: usize) -> Result<Track, String> {
        let track = {
            let mut s = self.state.lock().await;
            s.shuffle_active = false;
            if position < 1 || position > s.queue.len() {
                return Err("Posisi queue tidak valid".into());
            }
            s.queue.remove(position - 1)
        };
        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.preload_upcoming_tracks().await;
            me.publish_now_playing("queue-update", false).await;
        });
        Ok(track)
    }

    pub async fn clear_queue(self: &Arc<Self>) -> usize {
        let count = {
            let mut s = self.state.lock().await;
            let c = s.queue.len();
            s.queue.clear();
            s.shuffle_active = false;
            c
        };
        let me = Arc::clone(self);
        tokio::spawn(async move { me.publish_now_playing("queue-update", false).await });
        count
    }

    pub async fn set_loop_mode(self: &Arc<Self>, mode: LoopMode) {
        self.state.lock().await.loop_mode = mode;
        let me = Arc::clone(self);
        tokio::spawn(async move { me.publish_now_playing("update", false).await });
    }

    pub async fn next_loop_mode(self: &Arc<Self>) -> LoopMode {
        let mode = {
            let mut s = self.state.lock().await;
            s.loop_mode = match s.loop_mode {
                LoopMode::Off => LoopMode::Track,
                LoopMode::Track => LoopMode::Queue,
                LoopMode::Queue => LoopMode::Off,
            };
            s.loop_mode
        };
        let me = Arc::clone(self);
        tokio::spawn(async move { me.publish_now_playing("update", false).await });
        mode
    }

    pub async fn toggle_autoplay(self: &Arc<Self>) -> bool {
        let (enabled, should_prep) = {
            let mut s = self.state.lock().await;
            s.autoplay = !s.autoplay;
            if !s.autoplay {
                s.autoplay_candidates.clear();
            }
            let prep = s.autoplay && s.queue.is_empty() && !s.autoplay_in_flight;
            (s.autoplay, prep)
        };
        let me_ui = Arc::clone(self);
        tokio::spawn(async move {
            me_ui.publish_now_playing("update", false).await;
        });
        if should_prep {
            let me_prep = Arc::clone(self);
            tokio::spawn(async move {
                me_prep.prepare_autoplay_track().await;
            });
        }
        enabled
    }

    pub async fn set_sleep(self: &Arc<Self>, minutes: i64) -> Result<u64, String> {
        if minutes <= 0 {
            return Err("Jumlah menit harus lebih dari 0.".into());
        }
        let ms = (minutes as u64) * 60 * 1000;
        let until = now_unix_ms() + ms;
        let mut s = self.state.lock().await;
        abort_timer(&mut s.sleep_timer);
        s.sleep_until = Some(until);
        let me = Arc::clone(self);
        s.sleep_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            me.stop(true, true).await;
        }));
        Ok(until)
    }

    pub async fn reconnect(self: &Arc<Self>, voice_channel_id: ChannelId) -> Result<(), String> {
        {
            let mut s = self.state.lock().await;
            s.voice_reconnecting = s.voice_reconnecting.saturating_add(1);
            s.voice_connected = false;
        }
        let _ = self.deps.songbird.leave(self.guild_id).await;
        let res = self.ensure_voice(voice_channel_id).await;
        {
            let mut s = self.state.lock().await;
            s.voice_reconnecting = s.voice_reconnecting.saturating_sub(1);
        }
        res
    }

    pub async fn lyrics_for_current(&self) -> Result<Option<LyricResult>, String> {
        let current = {
            let s = self.state.lock().await;
            s.current
                .clone()
                .ok_or_else(|| "Tidak ada lagu yang sedang diputar".to_string())?
        };
        self.deps.lyrics.search(&current.title, &current.uploader).await
    }

    pub async fn add_lyric_message(&self, channel_id: ChannelId, message_id: MessageId) {
        let oldest = {
            let mut s = self.state.lock().await;
            s.lyric_messages.push(MessageRef {
                channel_id,
                message_id,
            });
            if s.lyric_messages.len() > 10 {
                Some(s.lyric_messages.remove(0))
            } else {
                None
            }
        };
        if let Some(m) = oldest {
            let _ = m.channel_id.delete_message(&self.deps.http, m.message_id).await;
        }
    }

    pub async fn clear_lyric_messages(&self) {
        let msgs: Vec<MessageRef> = {
            let mut s = self.state.lock().await;
            std::mem::take(&mut s.lyric_messages)
        };
        for m in msgs {
            let _ = m.channel_id.delete_message(&self.deps.http, m.message_id).await;
        }
    }

    pub async fn queue_lines(&self, limit: usize) -> (Vec<String>, usize, u64, LoopMode) {
        let s = self.state.lock().await;
        let mut lines = Vec::new();
        if let Some(c) = &s.current {
            lines.push(format!("Sedang diputar: **{}**", c.title));
        }
        let total_secs: u64 = s.queue.iter().map(|t| t.duration).sum();
        if s.queue.is_empty() {
            lines.push("Queue kosong.".to_string());
        } else {
            for (idx, t) in s.queue.iter().take(limit).enumerate() {
                lines.push(format!("{}. {}", idx + 1, t.title));
            }
            if s.queue.len() > limit {
                lines.push(format!("...dan {} lagu lain.", s.queue.len() - limit));
            }
        }
        (lines, s.queue.len(), total_secs, s.loop_mode)
    }

    pub async fn history_lines(&self, limit: usize) -> Vec<String> {
        let s = self.state.lock().await;
        if s.history.is_empty() {
            return vec!["Belum ada riwayat lagu yang diputar.".to_string()];
        }
        s.history
            .iter()
            .rev()
            .take(limit)
            .enumerate()
            .map(|(i, t)| format!("{}. {} (`{}`)", i + 1, t.title, format_duration(t.duration)))
            .collect()
    }

    pub async fn notify_network_restored(self: &Arc<Self>) {
        let (has_work, idle_with_queue) = {
            let s = self.state.lock().await;
            let work = s.last_text_channel_id.is_some()
                && (s.current.is_some() || !s.queue.is_empty());
            let idle = s.current.is_none() && !s.queue.is_empty() && !s.stop_requested;
            (work, idle)
        };
        if !has_work {
            return;
        }
        self.send_status_message(
            "⚠️ **Koneksi internet terganggu.** Barusan terjadi gangguan jaringan (*network outage*) yang menyebabkan playback/pencarian terganggu. Sekarang koneksi sudah kembali normal.",
        )
        .await;
        if idle_with_queue {
            self.queue_play_next("network-recovery").await;
        }
    }

    async fn send_status_message(&self, content: &str) {
        let ch_id = self.state.lock().await.last_text_channel_id;
        let Some(ch) = ch_id else { return };
        let _ = ch
            .send_message(
                &self.deps.http,
                CreateMessage::new().content(truncate(content, 1900)),
            )
            .await;
    }

    async fn start_progress_timer(self: &Arc<Self>) {
        let mut s = self.state.lock().await;
        abort_timer(&mut s.progress_timer);
        let me = Arc::clone(self);
        s.progress_timer = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(NOW_PLAYING_PROGRESS_INTERVAL_MS)).await;
                let should_tick = {
                    let st = me.state.lock().await;
                    st.current.is_some() && st.current_message.is_some() && !st.paused
                };
                if should_tick {
                    me.publish_now_playing("progress", false).await;
                }
                me.refresh_empty_channel_timeout().await;
            }
        }));
    }

    pub async fn build_now_playing_embed(&self, with_progress: bool) -> Option<CreateEmbed> {
        self.build_now_playing_embed_with_meta(with_progress)
            .await
            .map(|(embed, _)| embed)
    }

    async fn build_now_playing_embed_with_meta(
        &self,
        with_progress: bool,
    ) -> Option<(CreateEmbed, bool)> {
        let elapsed = if with_progress {
            self.get_elapsed_seconds().await
        } else {
            0.0
        };
        let s = self.state.lock().await;
        let track = s.current.as_ref()?;
        let requester = track
            .requester
            .as_ref()
            .map(|r| r.name.as_str())
            .unwrap_or("Unknown");
        let request_to_audio_ms = s.current_metrics.as_ref().and_then(|m| m.request_to_audio_ms);
        let next = s.queue.first();

        let duration_line = if with_progress {
            format!("⏱️ **Duration:** {}", format_progress(elapsed, track.duration))
        } else {
            format!("⏱️ **Duration:** `{}`", format_duration(track.duration))
        };
        let mut lines = vec![
            format!("👤 **Uploader:** {}", truncate(&track.uploader, 50)),
            duration_line,
        ];
        lines.push(format!(
            "⚙️ **Settings:** Loop `{}` | Autoplay `{}` | Queue `{}`",
            s.loop_mode.label(),
            if s.autoplay { "On" } else { "Off" },
            s.queue.len()
        ));
        if let Some(n) = next {
            lines.push(format!(
                "⏭️ **Berikutnya:** {}",
                truncate(&display_title(&n.title), 70)
            ));
        }

        let color = if s.paused {
            0xf1c40f
        } else if track.local_path.is_some() {
            0x1abc9c
        } else {
            0x5865f2
        };
        let author_name = if s.paused {
            "⏸️ Dijeda"
        } else if s.offline_mode {
            "💾 Now Playing • Offline"
        } else if track.local_path.is_some() {
            "💾 Now Playing • Cache"
        } else {
            "🎶 Now Playing"
        };

        let title = {
            let d = truncate(&display_title(&track.title), 256);
            if d.is_empty() {
                "Unknown".to_string()
            } else {
                d
            }
        };

        let mut embed = CreateEmbed::new()
            .colour(Colour::new(color))
            .author(CreateEmbedAuthor::new(author_name))
            .title(title)
            .description(lines.join("\n"))
            .footer(CreateEmbedFooter::new(format_now_playing_footer(
                requester,
                request_to_audio_ms,
            )));

        if let Some(wp) = track.webpage_url.as_deref() {
            embed = embed.url(wp);
        }
        if let Some(thumb) = track.thumbnail.as_deref() {
            embed = embed.thumbnail(thumb);
        }
        Some((embed, request_to_audio_ms.is_some()))
    }

    pub async fn build_control_rows(&self) -> Vec<CreateActionRow> {
        let s = self.state.lock().await;
        let is_paused = s.paused;
        let shuffle_active = s.shuffle_active;
        let autoplay = s.autoplay;
        let loop_mode = s.loop_mode;

        vec![
            CreateActionRow::Buttons(vec![
                CreateButton::new("player:toggle")
                    .emoji(ReactionType::Unicode(if is_paused { "▶️" } else { "⏸️" }.into()))
                    .style(if is_paused {
                        ButtonStyle::Success
                    } else {
                        ButtonStyle::Primary
                    }),
                CreateButton::new("player:skip")
                    .emoji(ReactionType::Unicode("⏭️".into()))
                    .style(ButtonStyle::Secondary),
                CreateButton::new("player:stop")
                    .emoji(ReactionType::Unicode("⏹️".into()))
                    .style(ButtonStyle::Danger),
                CreateButton::new("player:shuffle")
                    .emoji(ReactionType::Unicode("🔀".into()))
                    .style(if shuffle_active {
                        ButtonStyle::Success
                    } else {
                        ButtonStyle::Secondary
                    }),
            ]),
            CreateActionRow::Buttons(vec![
                CreateButton::new("player:autoplay")
                    .emoji(ReactionType::Unicode("✨".into()))
                    .style(if autoplay {
                        ButtonStyle::Success
                    } else {
                        ButtonStyle::Secondary
                    }),
                CreateButton::new("player:loop")
                    .emoji(ReactionType::Unicode(
                        if loop_mode == LoopMode::Track {
                            "🔂"
                        } else {
                            "🔁"
                        }
                        .into(),
                    ))
                    .style(if loop_mode != LoopMode::Off {
                        ButtonStyle::Success
                    } else {
                        ButtonStyle::Secondary
                    }),
                CreateButton::new("player:queue")
                    .emoji(ReactionType::Unicode("📋".into()))
                    .style(ButtonStyle::Secondary),
                CreateButton::new("player:lyrics")
                    .emoji(ReactionType::Unicode("🎤".into()))
                    .style(ButtonStyle::Secondary),
            ]),
        ]
    }

    pub fn build_disabled_control_rows() -> Vec<CreateActionRow> {
        vec![
            CreateActionRow::Buttons(vec![
                CreateButton::new("player:toggle")
                    .emoji(ReactionType::Unicode("⏸️".into()))
                    .style(ButtonStyle::Primary)
                    .disabled(true),
                CreateButton::new("player:skip")
                    .emoji(ReactionType::Unicode("⏭️".into()))
                    .style(ButtonStyle::Secondary)
                    .disabled(true),
                CreateButton::new("player:stop")
                    .emoji(ReactionType::Unicode("⏹️".into()))
                    .style(ButtonStyle::Danger)
                    .disabled(true),
                CreateButton::new("player:shuffle")
                    .emoji(ReactionType::Unicode("🔀".into()))
                    .style(ButtonStyle::Secondary)
                    .disabled(true),
            ]),
            CreateActionRow::Buttons(vec![
                CreateButton::new("player:autoplay")
                    .emoji(ReactionType::Unicode("✨".into()))
                    .style(ButtonStyle::Secondary)
                    .disabled(true),
                CreateButton::new("player:loop")
                    .emoji(ReactionType::Unicode("🔁".into()))
                    .style(ButtonStyle::Secondary)
                    .disabled(true),
                CreateButton::new("player:queue")
                    .emoji(ReactionType::Unicode("📋".into()))
                    .style(ButtonStyle::Secondary)
                    .disabled(true),
                CreateButton::new("player:lyrics")
                    .emoji(ReactionType::Unicode("🎤".into()))
                    .style(ButtonStyle::Secondary)
                    .disabled(true),
            ]),
        ]
    }

    pub async fn publish_now_playing(&self, reason: &str, fresh: bool) {
        let _guard = self.now_playing_mutex.lock().await;
        let is_progress = reason == "progress";
        let (ch_id, cur_msg, paused) = {
            let s = self.state.lock().await;
            if s.current.is_none() || s.last_text_channel_id.is_none() {
                return;
            }
            if reason == "playable"
                && s.current_metrics
                    .as_ref()
                    .is_some_and(|m| m.metric_published)
            {
                return;
            }
            (s.last_text_channel_id.unwrap(), s.current_message.clone(), s.paused)
        };
        if is_progress && (cur_msg.is_none() || paused) {
            return;
        }

        let Some((embed, has_metric)) = self.build_now_playing_embed_with_meta(true).await else {
            return;
        };
        let components = self.build_control_rows().await;

        let mut reusable_msg = cur_msg;
        if fresh && let Some(ref existing) = reusable_msg {
            if let Ok(latest) = ch_id
                .messages(&self.deps.http, serenity::builder::GetMessages::new().limit(1))
                .await
                && let Some(first) = latest.first()
                && first.id != existing.message_id
            {
                let _ = ch_id
                    .delete_message(&self.deps.http, existing.message_id)
                    .await;
                reusable_msg = None;
                self.state.lock().await.current_message = None;
            }
        }

        if let Some(existing) = reusable_msg {
            if let Ok(edited) = existing
                .channel_id
                .edit_message(
                    &self.deps.http,
                    existing.message_id,
                    EditMessage::new()
                        .embed(embed.clone())
                        .components(components.clone()),
                )
                .await
            {
                let mut s = self.state.lock().await;
                s.current_message = Some(MessageRef {
                    channel_id: edited.channel_id,
                    message_id: edited.id,
                });
                if has_metric && let Some(ref mut m) = s.current_metrics {
                    m.metric_published = true;
                }
                return;
            }
            self.state.lock().await.current_message = None;
        }

        if let Ok(sent) = ch_id
            .send_message(
                &self.deps.http,
                CreateMessage::new().embed(embed).components(components),
            )
            .await
        {
            let mut s = self.state.lock().await;
            s.current_message = Some(MessageRef {
                channel_id: sent.channel_id,
                message_id: sent.id,
            });
            if has_metric && let Some(ref mut m) = s.current_metrics {
                m.metric_published = true;
            }
        }
    }

    pub async fn publish_idle_message(&self) {
        let _guard = self.now_playing_mutex.lock().await;
        let (ch_id, cur_msg) = {
            let s = self.state.lock().await;
            let Some(ch) = s.last_text_channel_id else {
                return;
            };
            (ch, s.current_message.clone())
        };

        let embed = CreateEmbed::new()
            .colour(Colour::new(0xf1c40f))
            .author(CreateEmbedAuthor::new("Player Idle"))
            .title("Tidak ada lagu yang sedang diputar")
            .description(format!(
                "Queue habis dan tidak ada lagu berikutnya yang bisa diputar.\n\nBot akan disconnect otomatis dalam <t:{}:R> jika belum ada lagu lagi.",
                now_unix_plus(self.deps.config.default_idle_timeout_ms)
            ))
            .footer(CreateEmbedFooter::new("Powered by Kubiku Technology"));
        let components = Self::build_disabled_control_rows();

        if let Some(existing) = cur_msg {
            if let Ok(edited) = existing
                .channel_id
                .edit_message(
                    &self.deps.http,
                    existing.message_id,
                    EditMessage::new()
                        .embed(embed.clone())
                        .components(components.clone()),
                )
                .await
            {
                self.state.lock().await.current_message = Some(MessageRef {
                    channel_id: edited.channel_id,
                    message_id: edited.id,
                });
                return;
            }
            self.state.lock().await.current_message = None;
        }

        if let Ok(sent) = ch_id
            .send_message(
                &self.deps.http,
                CreateMessage::new().embed(embed).components(components),
            )
            .await
        {
            self.state.lock().await.current_message = Some(MessageRef {
                channel_id: sent.channel_id,
                message_id: sent.id,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Title {id}"),
            url: None,
            webpage_url: None,
            stream_url: None,
            local_path: None,
            duration: 120,
            uploader: "Artist".into(),
            thumbnail: None,
            source: "youtube".into(),
            search_query: None,
            prepared_at: None,
            seek_seconds: 10,
            http_headers: None,
            metadata_pending: false,
            canonical_key: None,
            requester: None,
            added_at: 0,
            original_query: None,
            request_started_at: 0,
            offline_mode_track: false,
            failover_from_youtube: false,
            cache_status: None,
            cache_error: None,
        }
    }

    #[test]
    fn loop_mode_completion_behavior() {
        let mut s = PlayerState::new(false);
        s.loop_mode = LoopMode::Track;
        let mut t1 = test_track("a");
        GuildPlayer::handle_track_completion_locked(&mut s, &mut t1);
        assert_eq!(s.queue.len(), 1);
        assert_eq!(s.queue[0].id, "a");
        assert_eq!(s.queue[0].seek_seconds, 0);
        assert_eq!(s.history.len(), 1);

        s.queue.clear();
        s.queue.push(test_track("b"));
        s.loop_mode = LoopMode::Queue;
        let mut t2 = test_track("c");
        GuildPlayer::handle_track_completion_locked(&mut s, &mut t2);
        assert_eq!(s.queue.len(), 2);
        assert_eq!(s.queue[1].id, "c");
    }

    #[test]
    fn insert_user_tracks_removes_autoplay() {
        let mut s = PlayerState::new(false);
        let mut auto = test_track("auto");
        auto.requester = Some(Requester {
            id: "autoplay".into(),
            name: "Autoplay".into(),
        });
        s.queue.push(auto);
        s.queue.push(test_track("u1"));

        GuildPlayer::insert_user_tracks_locked(&mut s, vec![test_track("u2")]);
        assert_eq!(s.queue.len(), 2);
        assert_eq!(s.queue[0].id, "u1");
        assert_eq!(s.queue[1].id, "u2");
    }

    #[test]
    fn now_playing_footer_includes_latency_ms_when_present() {
        assert_eq!(
            format_now_playing_footer("Alice", None),
            "Powered by Kubiku Technology • Requested by Alice"
        );
        assert_eq!(
            format_now_playing_footer("Alice", Some(428)),
            "Powered by Kubiku Technology • Requested by Alice • 428ms"
        );
    }

    #[test]
    fn pop_cached_autoplay_skips_history_and_seed() {
        let mut s = PlayerState::new(false);
        s.history.push(test_track("h1"));
        s.current = Some(test_track("cur"));
        s.autoplay_candidates = vec![
            test_track("seed"),
            test_track("h1"),
            test_track("cur"),
            test_track("fresh1"),
            test_track("fresh2"),
        ];

        let picked = GuildPlayer::pop_cached_autoplay_candidate_locked(&mut s, "seed");
        assert_eq!(picked.map(|t| t.id), Some("fresh1".into()));
        assert_eq!(s.autoplay_candidates.len(), 1);
        assert_eq!(s.autoplay_candidates[0].id, "fresh2");
    }

    #[test]
    fn insert_user_tracks_clears_stop_requested() {
        let mut s = PlayerState::new(false);
        s.stop_requested = true;
        GuildPlayer::insert_user_tracks_locked(&mut s, vec![test_track("u1")]);
        assert!(!s.stop_requested);
        assert_eq!(s.queue.len(), 1);
    }

    #[test]
    fn resume_only_reasons_block_double_skip() {
        assert!(is_resume_only_reason("autoplay-ready"));
        assert!(is_resume_only_reason("autoplay-cache-ready"));
        assert!(is_resume_only_reason("autoplay-failover-ready"));
        assert!(is_resume_only_reason("enqueue"));
        assert!(!is_resume_only_reason("skip"));
        assert!(!is_resume_only_reason("idle"));
        assert!(!is_resume_only_reason("seek"));
    }

    #[test]
    fn classify_voice_members_excludes_self_and_other_bots() {
        let bot = UserId::new(100);
        let other_bot = UserId::new(200);
        let human = UserId::new(300);
        let uncached = UserId::new(400);

        // Only bot itself with missing member metadata must NOT count as human
        let (has_human, unknown) = classify_voice_channel_members(bot, [(bot, None)]);
        assert!(!has_human);
        assert!(unknown.is_empty());

        // Self + another known bot => no human, no unknown
        let (has_human, unknown) =
            classify_voice_channel_members(bot, [(bot, None), (other_bot, Some(true))]);
        assert!(!has_human);
        assert!(unknown.is_empty());

        // Self + uncached non-self user => needs resolution
        let (has_human, unknown) =
            classify_voice_channel_members(bot, [(bot, None), (uncached, None)]);
        assert!(!has_human);
        assert_eq!(unknown, vec![uncached]);

        // Self + human + uncached => immediately confirms human without needing HTTP
        let (has_human, unknown) = classify_voice_channel_members(
            bot,
            [(bot, None), (uncached, None), (human, Some(false))],
        );
        assert!(has_human);
        assert!(unknown.is_empty());
    }

    #[test]
    fn timeout_duration_label_formats_seconds_and_minutes() {
        assert_eq!(format_timeout_duration_id(30_000), "30 detik");
        assert_eq!(format_timeout_duration_id(180_000), "3 menit");
    }

    #[tokio::test]
    async fn abort_timer_does_not_self_abort_running_task() {
        let slot: Arc<Mutex<Option<JoinHandle<()>>>> = Arc::new(Mutex::new(None));
        let finished = Arc::new(AtomicBool::new(false));
        let slot_bg = Arc::clone(&slot);
        let finished_bg = Arc::clone(&finished);

        let handle = tokio::spawn(async move {
            // Wait until handle is stored in slot
            tokio::task::yield_now().await;
            {
                let mut guard = slot_bg.lock().await;
                abort_timer(&mut guard);
            }
            // Yield across an await point: if self-aborted, this would cancel the task!
            tokio::time::sleep(Duration::from_millis(10)).await;
            finished_bg.store(true, Ordering::SeqCst);
        });
        {
            let mut guard = slot.lock().await;
            *guard = Some(handle);
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(finished.load(Ordering::SeqCst));
    }
}

fn is_resume_only_reason(reason: &str) -> bool {
    matches!(
        reason,
        "autoplay-ready"
            | "autoplay-cache-ready"
            | "autoplay-failover-ready"
            | "enqueue"
            | "enqueue-playlist"
            | "enqueue-history"
            | "enqueue-failover"
            | "network-recovery"
    )
}

fn format_now_playing_footer(requester: &str, request_to_audio_ms: Option<u64>) -> String {
    match request_to_audio_ms {
        Some(ms) => format!("Powered by Kubiku Technology • Requested by {requester} • {ms}ms"),
        None => format!("Powered by Kubiku Technology • Requested by {requester}"),
    }
}
