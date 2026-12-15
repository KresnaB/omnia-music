use std::env;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Config {
    pub playlist_db_path: PathBuf,
    pub max_user_playlists: usize,
    pub max_user_playlist_tracks: usize,
    pub discord_token: String,
    pub client_id: u64,
    pub dev_guild_id: Option<u64>,
    pub ffmpeg_path: String,
    pub yt_dlp_path: String,
    pub yt_dlp_cookies_file: String,
    pub yt_dlp_youtube_args: String,
    pub yt_dlp_pot_provider_args: String,
    pub lrclib_base_url: String,
    pub default_volume: u32,
    pub default_idle_timeout_ms: u64,
    pub empty_channel_timeout_ms: u64,
    pub default_search_platform: String,
    pub audio_cache_dir: PathBuf,
    pub audio_cache_index_file: PathBuf,
    pub audio_cache_max_tracks: usize,
    pub audio_cache_max_size_bytes: u64,
    pub audio_cache_bitrate_kbps: u32,
    pub audio_cache_max_duration_seconds: u64,
    pub max_playlist_tracks: usize,
}

fn parse_env_u64(key: &str, fallback: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(fallback)
}

fn parse_env_usize(key: &str, fallback: usize) -> usize {
    env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(fallback)
}

fn parse_env_u32(key: &str, fallback: u32) -> u32 {
    env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(fallback)
}

fn resolve_with_config_fallback(env_key: &str, default_rel: &str) -> PathBuf {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if let Ok(custom) = env::var(env_key) {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            if trimmed.starts_with("/config") && !Path::new("/config").exists() {
                return cwd.join(default_rel);
            }
            return PathBuf::from(trimmed);
        }
    }
    cwd.join(default_rel)
}

fn non_empty_env(key: &str, fallback: &str) -> String {
    match env::var(key) {
        Ok(v) if !v.trim().is_empty() => v,
        _ => fallback.to_string(),
    }
}

impl Config {
    pub fn from_env() -> Self {
        let _ = dotenvy::dotenv();
        Self::from_current_env()
    }

    pub fn from_current_env() -> Self {
        let client_id_str = env::var("DISCORD_CLIENT_ID").unwrap_or_default();
        let client_id = client_id_str.trim().parse::<u64>().unwrap_or(0);
        let dev_guild_id = env::var("DEV_GUILD_ID")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok());

        Self {
            playlist_db_path: resolve_with_config_fallback(
                "PLAYLIST_DB_PATH",
                "storage/playlists.db",
            ),
            max_user_playlists: parse_env_usize("MAX_USER_PLAYLISTS", 10),
            max_user_playlist_tracks: parse_env_usize("MAX_USER_PLAYLIST_TRACKS", 50),
            discord_token: env::var("DISCORD_TOKEN").unwrap_or_default(),
            client_id,
            dev_guild_id,
            ffmpeg_path: non_empty_env("FFMPEG_PATH", "ffmpeg"),
            yt_dlp_path: non_empty_env("YTDLP_PATH", "yt-dlp"),
            yt_dlp_cookies_file: env::var("YTDLP_COOKIES_FILE").unwrap_or_default(),
            yt_dlp_youtube_args: non_empty_env(
                "YTDLP_YOUTUBE_EXTRACTOR_ARGS",
                "youtube:player_client=android",
            ),
            yt_dlp_pot_provider_args: non_empty_env(
                "YTDLP_POT_PROVIDER_ARGS",
                "youtubepot-bgutilhttp:base_url=http://bgutil-pot:4416;disable_innertube=1",
            ),
            lrclib_base_url: non_empty_env("LRCLIB_BASE_URL", "https://lrclib.net"),
            default_volume: parse_env_u32("DEFAULT_VOLUME", 100),
            default_idle_timeout_ms: parse_env_u64("DEFAULT_IDLE_TIMEOUT_MS", 3 * 60 * 1000),
            empty_channel_timeout_ms: parse_env_u64("EMPTY_CHANNEL_TIMEOUT_MS", 3 * 60 * 1000),
            default_search_platform: non_empty_env("DEFAULT_SEARCH_PLATFORM", "youtube"),
            audio_cache_dir: resolve_with_config_fallback(
                "LOCAL_AUDIO_CACHE_DIR",
                "storage/audio-cache",
            ),
            audio_cache_index_file: resolve_with_config_fallback(
                "LOCAL_AUDIO_CACHE_INDEX_FILE",
                "storage/audio-cache/index.json",
            ),
            audio_cache_max_tracks: parse_env_usize("LOCAL_AUDIO_CACHE_MAX_TRACKS", 9000),
            audio_cache_max_size_bytes: parse_env_u64(
                "LOCAL_AUDIO_CACHE_MAX_SIZE_BYTES",
                30 * 1024 * 1024 * 1024,
            ),
            audio_cache_bitrate_kbps: parse_env_u32("LOCAL_AUDIO_CACHE_BITRATE_KBPS", 128),
            audio_cache_max_duration_seconds: parse_env_u64(
                "LOCAL_AUDIO_CACHE_MAX_DURATION_SECONDS",
                10 * 60,
            ),
            max_playlist_tracks: 100,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let mut missing = Vec::new();
        if self.discord_token.trim().is_empty() {
            missing.push("DISCORD_TOKEN");
        }
        if self.client_id == 0 {
            missing.push("DISCORD_CLIENT_ID");
        }
        if missing.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "Missing required environment variables: {}",
                missing.join(", ")
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_validation() {
        let cfg = Config {
            playlist_db_path: PathBuf::from("storage/playlists.db"),
            max_user_playlists: 10,
            max_user_playlist_tracks: 50,
            discord_token: String::new(),
            client_id: 0,
            dev_guild_id: None,
            ffmpeg_path: "ffmpeg".into(),
            yt_dlp_path: "yt-dlp".into(),
            yt_dlp_cookies_file: String::new(),
            yt_dlp_youtube_args: "youtube:player_client=android".into(),
            yt_dlp_pot_provider_args:
                "youtubepot-bgutilhttp:base_url=http://bgutil-pot:4416;disable_innertube=1".into(),
            lrclib_base_url: "https://lrclib.net".into(),
            default_volume: 100,
            default_idle_timeout_ms: 180_000,
            empty_channel_timeout_ms: 180_000,
            default_search_platform: "youtube".into(),
            audio_cache_dir: PathBuf::from("storage/audio-cache"),
            audio_cache_index_file: PathBuf::from("storage/audio-cache/index.json"),
            audio_cache_max_tracks: 9000,
            audio_cache_max_size_bytes: 30 * 1024 * 1024 * 1024,
            audio_cache_bitrate_kbps: 128,
            audio_cache_max_duration_seconds: 600,
            max_playlist_tracks: 100,
        };
        assert!(cfg.validate().is_err());

        let mut valid = cfg.clone();
        valid.discord_token = "tok".into();
        valid.client_id = 12345;
        assert!(valid.validate().is_ok());
    }
}
