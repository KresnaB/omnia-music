use crate::config::Config;
use crate::player::guild_player::GuildPlayer;
use crate::services::audio_cache::AudioCacheService;
use crate::services::lyrics::LyricsService;
use crate::services::playlist_service::PlaylistService;
use crate::services::ytdlp::YTDlpService;
use serenity::cache::Cache;
use serenity::http::Http;
use serenity::model::id::GuildId;
use songbird::Songbird;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub struct PlayerDeps {
    pub config: Config,
    pub http: Arc<Http>,
    pub cache: Arc<Cache>,
    pub songbird: Arc<Songbird>,
    pub ytdlp: Arc<YTDlpService>,
    pub lyrics: Arc<LyricsService>,
    pub audio_cache: Arc<AudioCacheService>,
    pub playlists: Arc<PlaylistService>,
}

pub struct PlayerManager {
    deps: Arc<PlayerDeps>,
    players: Mutex<HashMap<GuildId, Arc<GuildPlayer>>>,
}

impl PlayerManager {
    pub fn new(deps: PlayerDeps) -> Self {
        Self {
            deps: Arc::new(deps),
            players: Mutex::new(HashMap::new()),
        }
    }

    pub fn has(&self, guild_id: GuildId) -> bool {
        self.players
            .lock()
            .map(|g| g.contains_key(&guild_id))
            .unwrap_or(false)
    }

    pub fn get(&self, guild_id: GuildId) -> Arc<GuildPlayer> {
        let mut guard = self.players.lock().expect("players mutex poisoned");
        guard
            .entry(guild_id)
            .or_insert_with(|| GuildPlayer::new(guild_id, Arc::clone(&self.deps)))
            .clone()
    }

    pub fn get_if_exists(&self, guild_id: GuildId) -> Option<Arc<GuildPlayer>> {
        self.players
            .lock()
            .ok()
            .and_then(|g| g.get(&guild_id).cloned())
    }

    pub fn all_players(&self) -> Vec<Arc<GuildPlayer>> {
        self.players
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default()
    }
}
