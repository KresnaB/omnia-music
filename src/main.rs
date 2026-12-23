use omnia_music::config::Config;
use omnia_music::discord::commands::build_commands;
use omnia_music::player::guild_player::{GuildPlayer, LoopMode, YoutubeHealth};
use omnia_music::player::manager::{PlayerDeps, PlayerManager};
use omnia_music::services::audio_cache::AudioCacheService;
use omnia_music::services::lyrics::LyricsService;
use omnia_music::services::playlist_service::{
    NewPlaylistTrack, PlaylistDetail, PlaylistService, PlaylistSummary,
};
use omnia_music::services::ytdlp::{Requester, ResolveKind, YTDlpService};
use omnia_music::utils::format::{
    display_title, format_bytes, format_duration, now_unix_ms, truncate,
};
use reqwest::Client as HttpClient;
use serenity::async_trait;
use serenity::builder::{
    CreateActionRow, CreateAutocompleteResponse, CreateButton, CreateEmbed, CreateEmbedFooter,
    CreateInputText, CreateInteractionResponse, CreateInteractionResponseFollowup,
    CreateInteractionResponseMessage, CreateModal, CreateSelectMenu, CreateSelectMenuKind,
    CreateSelectMenuOption, EditInteractionResponse,
};
use serenity::client::{Client, Context, EventHandler};
use serenity::gateway::ShardManager;
use serenity::gateway::ShardStageUpdateEvent;
use serenity::http::Http;
use serenity::model::application::{
    Command, CommandInteraction, ComponentInteraction, ComponentInteractionDataKind, Interaction,
    ModalInteraction, ResolvedOption, ResolvedValue,
};
use serenity::model::colour::Colour;
use serenity::model::event::ResumedEvent;
use serenity::model::gateway::{GatewayIntents, Ready};
use serenity::model::guild::{Guild, Member};
use serenity::model::id::{ChannelId, GuildId, RoleId, UserId};
use serenity::model::permissions::Permissions;
use serenity::model::prelude::{ActionRowComponent, ButtonStyle, InputTextStyle};
use serenity::model::voice::VoiceState;
use songbird::{Config as SongbirdConfig, SerenityInit, Songbird};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use uuid::Uuid;

const AUTO_DELETE_MS: u64 = 5_000;
const CACHE_LIST_PAGE_SIZE: usize = 10;
const CACHE_LIST_SESSION_TTL_MS: u64 = 15 * 60 * 1000;
const LOGIN_RETRY_BASE_DELAY_MS: u64 = 5_000;
const LOGIN_RETRY_MAX_DELAY_MS: u64 = 60_000;
const HEALTH_FILE_PATH: &str = "/tmp/omnia-health";

#[derive(Clone)]
struct CacheListSession {
    user_id: u64,
    query: String,
    page: usize,
    updated_at: u64,
}

struct BotState {
    config: Config,
    ytdlp: Arc<YTDlpService>,
    audio_cache: Arc<AudioCacheService>,
    playlists: Arc<PlaylistService>,
    players: OnceLock<Arc<PlayerManager>>,
    cache_list_sessions: Mutex<HashMap<String, CacheListSession>>,
    ready_logged: AtomicBool,
    network_outage_detected: AtomicBool,
}

impl BotState {
    fn players(&self) -> &Arc<PlayerManager> {
        self.players.get().expect("players initialized before start")
    }
}

struct BotHandler {
    state: Arc<BotState>,
}

fn is_voice_control_command(name: &str) -> bool {
    matches!(
        name,
        "skip"
            | "previous"
            | "pause"
            | "resume"
            | "stop"
            | "replay"
            | "seek"
            | "skipto"
            | "clear"
            | "remove"
            | "loop"
            | "shuffle"
            | "autoplay"
            | "move"
            | "sleep"
            | "normalmode"
            | "247"
    )
}

fn is_dj_restricted_command(name: &str) -> bool {
    matches!(
        name,
        "stop" | "clear" | "remove" | "move" | "skipto" | "loop" | "shuffle" | "autoplay" | "247"
    )
}

fn is_voice_control_button(id: &str) -> bool {
    matches!(
        id,
        "player:toggle"
            | "player:skip"
            | "player:stop"
            | "player:shuffle"
            | "player:autoplay"
            | "player:loop"
    )
}

fn is_dj_restricted_button(id: &str) -> bool {
    matches!(
        id,
        "player:stop" | "player:shuffle" | "player:loop" | "player:autoplay"
    )
}

fn format_discord_ts(ts_ms: Option<u64>, style: &str) -> String {
    match ts_ms.filter(|&v| v > 0) {
        Some(ms) => format!("<t:{}:{style}>", ms / 1000),
        None => "Belum pernah".to_string(),
    }
}

fn help_embed(config: &Config) -> CreateEmbed {
    CreateEmbed::new()
        .colour(Colour::new(0x5865f2))
        .title("🎵 Omnia Music — Daftar Perintah")
        .description("Kontrol cepat tersedia lewat tombol di panel **Now Playing**.")
        .field(
            "▶️ Pemutaran",
            [
                "`/play <judul/URL>` putar lagu atau playlist",
                "`/pause` `/resume` jeda / lanjutkan",
                "`/skip` `/previous` lagu berikutnya / sebelumnya",
                "`/replay` ulang dari awal • `/seek <detik>` lompat posisi",
                "`/stop` hentikan & keluar voice",
                "`/nowplaying` info lagu + progres • `/lyrics` lirik",
            ]
            .join("\n"),
            false,
        )
        .field(
            "📋 Antrean",
            [
                "`/queue` lihat antrean • `/history` riwayat",
                "`/skipto <no>` `/remove <no>` `/move <dari> <ke>`",
                "`/shuffle` acak • `/clear` kosongkan",
                "`/loop <off|track|queue>` • `/autoplay` lagu otomatis",
            ]
            .join("\n"),
            false,
        )
        .field(
            "📁 Playlist Pribadi",
            format!(
                "`/playlist create|add|add-current|import|play|view|remove|delete|list`\nMaks {} playlist, {} lagu per playlist.",
                config.max_user_playlists, config.max_user_playlist_tracks
            ),
            false,
        )
        .field(
            "💾 Cache & Lainnya",
            [
                "`/offlinemode <query>` putar dari cache saja • `/normalmode` kembali normal",
                "`/cache-stats` `/cache-list` `/cache-delete`",
                "`/sleep <menit>` timer berhenti • `/reconnect` sambung ulang voice • `/status`",
            ]
            .join("\n"),
            false,
        )
        .footer(CreateEmbedFooter::new("Powered by Kubiku Technology"))
}

async fn queue_embed(player: &GuildPlayer) -> CreateEmbed {
    let (lines, total_count, total_secs, loop_mode) = player.queue_lines(10).await;
    CreateEmbed::new()
        .colour(Colour::new(0x00c2ff))
        .title("📋 Antrean")
        .description(lines.join("\n"))
        .footer(CreateEmbedFooter::new(format!(
            "{total_count} lagu • total {} • Loop {}",
            format_duration(total_secs),
            loop_mode.as_str()
        )))
}

async fn status_embed(state: &BotState, player: &GuildPlayer) -> CreateEmbed {
    let status = player.status().await;
    let yt_label = player.get_youtube_status_label().await;
    let cache_stats = state.audio_cache.get_stats().await;
    let infra = state.ytdlp.get_health_report().await;
    let guild_settings = state
        .playlists
        .get_guild_settings(&player.guild_id.to_string())
        .ok();

    let kind_label = match status.youtube_last_failure_kind {
        Some(k) => k.label(),
        None => "Tidak ada",
    };

    let mut lines = vec![
        format!("Connected: `{}`", status.connected),
        format!("Paused: `{}`", status.paused),
        format!("Loop: `{}`", status.loop_mode.as_str()),
        format!("Autoplay: `{}`", status.autoplay),
        format!("Queue size: `{}`", status.queue_size),
        format!(
            "Playback mode: `{}`",
            if status.offline_mode {
                "offline-cache-only"
            } else {
                "normal"
            }
        ),
        format!(
            "Mode 24/7: `{}`",
            if status.mode_247 { "aktif" } else { "nonaktif" }
        ),
        format!("YouTube: `{yt_label}`"),
        format!("Kategori error terakhir: `{kind_label}`"),
        format!(
            "Probe terakhir: {}",
            format_discord_ts(Some(status.youtube_last_checked_at), "R")
        ),
    ];

    if let Some(fail_at) = status.youtube_last_failure_at {
        lines.push(format!(
            "Error terakhir: {}",
            format_discord_ts(Some(fail_at), "R")
        ));
    }
    if status.offline_mode {
        lines.push(format!(
            "Filter offline: `{}`",
            truncate(status.offline_mode_query.as_deref().unwrap_or(""), 80)
        ));
        lines.push(format!(
            "Sesi offline dimulai: {}",
            format_discord_ts(status.offline_mode_started_at, "R")
        ));
    }
    if status.youtube_status == YoutubeHealth::Down {
        lines.push(format!(
            "Probe pemulihan berikutnya: {}",
            format_discord_ts(status.youtube_next_probe_at, "R")
        ));
    }
    if let Some(reason) = &status.youtube_last_failure_reason {
        lines.push(format!(
            "Alasan error terakhir: {}",
            truncate(reason, 120)
        ));
    }

    lines.push(format!(
        "Cache: `{}/{} lagu` | `{}/{}`",
        cache_stats.total_tracks,
        cache_stats.max_tracks,
        format_bytes(cache_stats.total_bytes),
        format_bytes(cache_stats.max_bytes)
    ));

    let cookies_label = if !infra.cookies.configured {
        "`nonaktif`".to_string()
    } else if infra.cookies.ok {
        format!(
            "`ok` (diperbarui {})",
            format_discord_ts(infra.cookies.updated_at, "R")
        )
    } else {
        format!("`{}`", infra.cookies.reason)
    };
    let pot_label = if !infra.pot.configured {
        "`nonaktif`".to_string()
    } else if infra.pot.ok {
        format!("`up` ({})", infra.pot.reason)
    } else {
        format!("`down` ({})", infra.pot.reason)
    };
    let ytdlp_label = match &infra.last_status {
        None => "`belum ada aktivitas`".to_string(),
        Some(ls) if ls.ok => format!(
            "`ok` via `{}` ({})",
            ls.client,
            format_discord_ts(Some(ls.at), "R")
        ),
        Some(ls) => format!(
            "`error` via `{}` ({})",
            ls.client,
            format_discord_ts(Some(ls.at), "R")
        ),
    };
    lines.push(format!("Cookies: {cookies_label}"));
    lines.push(format!("POT Provider: {pot_label}"));
    lines.push(format!("yt-dlp terakhir: {ytdlp_label}"));

    let dj_label = guild_settings
        .and_then(|g| g.dj_role_id)
        .map(|id| format!("<@&{id}>"))
        .unwrap_or_else(|| "`nonaktif`".to_string());
    lines.push(format!("DJ Role: {dj_label}"));

    if let Some(cur) = &status.current {
        lines.push(format!("Current: **{}**", cur.title));
    }
    if let Some(until) = status.sleep_until {
        lines.push(format!("Sleep until: <t:{}:R>", until / 1000));
    }

    let color = match status.youtube_status {
        YoutubeHealth::Down => 0xe67e22,
        YoutubeHealth::Up => 0x2ecc71,
        YoutubeHealth::Unknown => 0x95a5a6,
    };

    CreateEmbed::new()
        .colour(Colour::new(color))
        .title("Player Status")
        .description(lines.join("\n"))
}

fn schedule_command_delete(http: Arc<Http>, cmd: CommandInteraction) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(AUTO_DELETE_MS)).await;
        let _ = cmd.delete_response(&http).await;
    });
}

fn schedule_component_delete(http: Arc<Http>, comp: ComponentInteraction) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(AUTO_DELETE_MS)).await;
        let _ = comp.delete_response(&http).await;
    });
}

async fn resolve_member(
    ctx: &Context,
    guild_id: GuildId,
    user_id: u64,
    cached_member: Option<&Member>,
) -> Result<Member, String> {
    if let Some(m) = cached_member {
        return Ok(m.clone());
    }
    guild_id
        .member(&ctx.http, user_id)
        .await
        .map_err(|e| format!("Gagal mengambil data member: {e}"))
}

fn member_voice_channel(ctx: &Context, guild_id: GuildId, user_id: u64) -> Option<ChannelId> {
    let guild = ctx.cache.guild(guild_id)?;
    guild
        .voice_states
        .get(&user_id.into())
        .and_then(|vs| vs.channel_id)
}

async fn member_permissions(
    ctx: &Context,
    guild_id: GuildId,
    member: &Member,
) -> Permissions {
    if let Some(guild) = ctx.cache.guild(guild_id) {
        #[allow(deprecated)]
        return guild.member_permissions(member);
    }
    member.permissions.unwrap_or(Permissions::empty())
}

async fn is_dj_or_admin(
    ctx: &Context,
    guild_id: GuildId,
    member: &Member,
    dj_role_id: Option<&str>,
) -> bool {
    let Some(role_str) = dj_role_id else {
        return true;
    };
    let perms = member_permissions(ctx, guild_id, member).await;
    if perms.contains(Permissions::MANAGE_GUILD) || perms.contains(Permissions::ADMINISTRATOR) {
        return true;
    }
    if let Ok(role_u64) = role_str.parse::<u64>() {
        return member.roles.contains(&RoleId::new(role_u64));
    }
    false
}

async fn assert_dj_or_admin(
    ctx: &Context,
    guild_id: GuildId,
    member: &Member,
    dj_role_id: Option<&str>,
) -> Result<(), String> {
    if !is_dj_or_admin(ctx, guild_id, member, dj_role_id).await {
        let role = dj_role_id.unwrap_or_default();
        return Err(format!(
            "Perintah ini memerlukan role DJ (<@&{role}>) atau izin Manage Server."
        ));
    }
    Ok(())
}

async fn assert_same_voice_channel(
    ctx: &Context,
    guild_id: GuildId,
    user_id: u64,
    member_perms: Option<Permissions>,
    player: &GuildPlayer,
) -> Result<(), String> {
    let status = player.status().await;
    let Some(bot_vc) = player.current_voice_channel_id().await else {
        return Ok(());
    };
    if !status.connected {
        return Ok(());
    }
    if member_perms.is_some_and(|p| p.contains(Permissions::MOVE_MEMBERS)) {
        return Ok(());
    }
    let user_vc = member_voice_channel(ctx, guild_id, user_id);
    if user_vc != Some(bot_vc) {
        return Err(format!(
            "Kamu harus berada di <#{bot_vc}> untuk mengontrol musik."
        ));
    }
    Ok(())
}

fn human_voice_listeners(ctx: &Context, guild_id: GuildId, vc_id: ChannelId) -> usize {
    let Some(guild) = ctx.cache.guild(guild_id) else {
        return 1;
    };
    let bot_id = ctx.cache.current_user().id;
    let count = guild
        .voice_states
        .values()
        .filter(|vs| {
            vs.channel_id == Some(vc_id)
                && vs.user_id != bot_id
                && vs
                    .member
                    .as_ref()
                    .map(|m| !m.user.bot)
                    .or_else(|| guild.members.get(&vs.user_id).map(|m| !m.user.bot))
                    .or_else(|| ctx.cache.user(vs.user_id).map(|u| !u.bot))
                    .unwrap_or(true)
        })
        .count();
    count.max(1)
}

enum SkipAccess {
    Allowed { voted: bool, votes: usize, required: usize },
    NeedMoreVotes { votes: usize, required: usize },
}

async fn evaluate_skip_access(
    ctx: &Context,
    state: &BotState,
    guild_id: GuildId,
    user_id: u64,
    member: &Member,
    player: &GuildPlayer,
) -> SkipAccess {
    let dj_role = state
        .playlists
        .get_guild_settings(&guild_id.to_string())
        .ok()
        .and_then(|s| s.dj_role_id);
    let vc_id = player.current_voice_channel_id().await;
    let human_count = vc_id
        .map(|id| human_voice_listeners(ctx, guild_id, id))
        .unwrap_or(1);

    let is_requester = {
        let s = player.state.lock().await;
        s.current
            .as_ref()
            .and_then(|c| c.requester.as_ref())
            .is_some_and(|r| r.id == user_id.to_string())
    };
    let is_priv = dj_role.is_some() && is_dj_or_admin(ctx, guild_id, member, dj_role.as_deref()).await;

    if human_count <= 2 || is_requester || is_priv {
        return SkipAccess::Allowed {
            voted: false,
            votes: 0,
            required: 0,
        };
    }

    let mut s = player.state.lock().await;
    s.skip_votes.insert(user_id);
    let votes = s.skip_votes.len();
    let required = human_count.div_ceil(2);
    if votes >= required {
        SkipAccess::Allowed {
            voted: true,
            votes,
            required,
        }
    } else {
        SkipAccess::NeedMoreVotes { votes, required }
    }
}

fn find_option<'a>(options: &'a [ResolvedOption<'a>], name: &str) -> Option<&'a ResolvedValue<'a>> {
    options.iter().find(|o| o.name == name).map(|o| &o.value)
}

fn opt_str<'a>(options: &'a [ResolvedOption<'a>], name: &str) -> Option<&'a str> {
    match find_option(options, name) {
        Some(ResolvedValue::String(s)) => Some(*s),
        _ => None,
    }
}

fn opt_int(options: &[ResolvedOption<'_>], name: &str) -> Option<i64> {
    match find_option(options, name) {
        Some(ResolvedValue::Integer(i)) => Some(*i),
        _ => None,
    }
}

fn opt_role(options: &[ResolvedOption<'_>], name: &str) -> Option<RoleId> {
    match find_option(options, name) {
        Some(ResolvedValue::Role(r)) => Some(r.id),
        _ => None,
    }
}

fn build_playlist_select_row(
    playlists: &[PlaylistSummary],
    custom_id: &str,
    placeholder: &str,
    max_tracks: usize,
) -> CreateActionRow {
    let options: Vec<CreateSelectMenuOption> = playlists
        .iter()
        .take(25)
        .map(|pl| {
            CreateSelectMenuOption::new(truncate(&pl.name, 50), pl.name.clone()).description(
                format!(
                    "{}/{} lagu ({})",
                    pl.track_count,
                    max_tracks,
                    format_duration(pl.total_duration)
                ),
            )
        })
        .collect();
    let menu = CreateSelectMenu::new(custom_id, CreateSelectMenuKind::String { options })
        .placeholder(placeholder);
    CreateActionRow::SelectMenu(menu)
}

fn render_playlist_view_embed(data: &PlaylistDetail, max_tracks: usize) -> CreateEmbed {
    let lines: Vec<String> = data
        .tracks
        .iter()
        .map(|t| {
            format!(
                "{}. [{}]({}) - `{}`",
                t.position,
                truncate(&t.title, 55),
                t.url,
                format_duration(t.duration)
            )
        })
        .collect();
    CreateEmbed::new()
        .colour(Colour::new(0x3498db))
        .title(format!("Playlist: {}", data.name))
        .description(lines.join("\n"))
        .footer(CreateEmbedFooter::new(format!(
            "Halaman {}/{} • Total: {}/{} lagu ({})",
            data.current_page,
            data.total_pages,
            data.total_tracks,
            max_tracks,
            format_duration(data.total_duration)
        )))
}

async fn cleanup_cache_sessions(state: &BotState) {
    let now = now_unix_ms();
    let mut guard = state.cache_list_sessions.lock().await;
    guard.retain(|_, s| now.saturating_sub(s.updated_at) <= CACHE_LIST_SESSION_TTL_MS);
}

async fn create_cache_list_session(state: &BotState, user_id: u64, query: String) -> String {
    cleanup_cache_sessions(state).await;
    let id = Uuid::new_v4().to_string();
    state.cache_list_sessions.lock().await.insert(
        id.clone(),
        CacheListSession {
            user_id,
            query,
            page: 0,
            updated_at: now_unix_ms(),
        },
    );
    id
}

async fn build_cache_list_view(
    state: &BotState,
    query: &str,
    page: usize,
) -> (CreateEmbed, usize, usize) {
    let offset = page * CACHE_LIST_PAGE_SIZE;
    let first = state
        .audio_cache
        .list_entries(query, CACHE_LIST_PAGE_SIZE, offset)
        .await;
    let total_pages = first.total.div_ceil(CACHE_LIST_PAGE_SIZE).max(1);
    let current_page = page.min(total_pages - 1);
    let current_offset = current_page * CACHE_LIST_PAGE_SIZE;
    let result = if current_page == page {
        first
    } else {
        state
            .audio_cache
            .list_entries(query, CACHE_LIST_PAGE_SIZE, current_offset)
            .await
    };

    let start = current_offset + 1;
    let lines: Vec<String> = result
        .entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            format!(
                "{}. {} | {} | {}",
                start + i,
                truncate(
                    e.track
                        .title
                        .as_deref()
                        .unwrap_or(&e.canonical_key),
                    80
                ),
                format_duration(e.track.duration.unwrap_or(0)),
                format_bytes(e.size_bytes)
            )
        })
        .collect();

    let title = if query.is_empty() {
        "Cache List".to_string()
    } else {
        format!("Cache List: {}", truncate(query, 80))
    };
    let desc = if lines.is_empty() {
        "Cache kosong atau tidak ada hasil untuk filter tersebut.".to_string()
    } else {
        format!(
            "{}\n\nMenampilkan {} lagu. Total hasil: {}.",
            lines.join("\n"),
            result.entries.len(),
            result.total
        )
    };
    let embed = CreateEmbed::new()
        .colour(Colour::new(0x1abc9c))
        .title(title)
        .description(desc)
        .footer(CreateEmbedFooter::new(format!(
            "Halaman {}/{} • Query: {}",
            current_page + 1,
            total_pages,
            if query.is_empty() { "semua lagu" } else { query }
        )));

    (embed, current_page, total_pages)
}

fn build_cache_list_components(
    session_id: &str,
    page: usize,
    total_pages: usize,
) -> Vec<CreateActionRow> {
    vec![CreateActionRow::Buttons(vec![
        CreateButton::new(format!("cache:list:{session_id}:prev"))
            .label("Prev")
            .style(ButtonStyle::Secondary)
            .disabled(page == 0),
        CreateButton::new(format!("cache:list:{session_id}:next"))
            .label("Next")
            .style(ButtonStyle::Secondary)
            .disabled(page + 1 >= total_pages),
        CreateButton::new(format!("cache:list:{session_id}:search"))
            .label("Search")
            .style(ButtonStyle::Primary),
    ])]
}

fn strip_lrc_timestamps(raw: &str) -> String {
    raw.lines()
        .map(|line| {
            if line.starts_with('[')
                && let Some(idx) = line.find(']')
                && line[1..idx].contains(':')
            {
                return line[idx + 1..].trim_start();
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn reply_lyrics_command(ctx: &Context, cmd: &CommandInteraction, player: &GuildPlayer) {
    let _ = cmd
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new()),
        )
        .await;
    match player.lyrics_for_current().await {
        Ok(Some(lyric)) => {
            let raw = lyric
                .synced_lyrics
                .or(lyric.plain_lyrics)
                .unwrap_or_else(|| "Lyrics kosong.".into());
            let clean = strip_lrc_timestamps(&raw);
            let title = truncate(
                &format!(
                    "🎤 {} - {}",
                    lyric.artist_name.unwrap_or_else(|| "Unknown".into()),
                    lyric.track_name.unwrap_or_else(|| "Unknown".into())
                ),
                256,
            );
            let embed = CreateEmbed::new()
                .colour(Colour::new(0xf1c40f))
                .title(title)
                .description(truncate(&clean, 3800));
            if let Ok(msg) = cmd
                .edit_response(&ctx.http, EditInteractionResponse::new().embed(embed))
                .await
            {
                player.add_lyric_message(msg.channel_id, msg.id).await;
            }
        }
        _ => {
            let _ = cmd
                .edit_response(
                    &ctx.http,
                    EditInteractionResponse::new()
                        .content("❌ Lirik tidak ditemukan untuk lagu ini."),
                )
                .await;
        }
    }
}

async fn reply_lyrics_button(ctx: &Context, comp: &ComponentInteraction, player: &GuildPlayer) {
    let _ = comp
        .create_response(
            &ctx.http,
            CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new()),
        )
        .await;
    match player.lyrics_for_current().await {
        Ok(Some(lyric)) => {
            let raw = lyric
                .synced_lyrics
                .or(lyric.plain_lyrics)
                .unwrap_or_else(|| "Lyrics kosong.".into());
            let clean = strip_lrc_timestamps(&raw);
            let title = truncate(
                &format!(
                    "🎤 {} - {}",
                    lyric.artist_name.unwrap_or_else(|| "Unknown".into()),
                    lyric.track_name.unwrap_or_else(|| "Unknown".into())
                ),
                256,
            );
            let embed = CreateEmbed::new()
                .colour(Colour::new(0xf1c40f))
                .title(title)
                .description(truncate(&clean, 3800));
            if let Ok(msg) = comp
                .edit_response(&ctx.http, EditInteractionResponse::new().embed(embed))
                .await
            {
                player.add_lyric_message(msg.channel_id, msg.id).await;
            }
        }
        _ => {
            let _ = comp
                .edit_response(
                    &ctx.http,
                    EditInteractionResponse::new()
                        .content("❌ Lirik tidak ditemukan untuk lagu ini."),
                )
                .await;
        }
    }
}

async fn handle_autocomplete(ctx: &Context, state: &BotState, cmd: &CommandInteraction) {
    let Some(guild_id) = cmd.guild_id else { return };
    let Some(focused) = cmd.data.autocomplete() else { return };

    let mut resp = CreateAutocompleteResponse::new();
    if cmd.data.name == "playlist" && focused.name == "name" {
        if let Ok(list) = state
            .playlists
            .get_playlists(&guild_id.to_string(), &cmd.user.id.to_string())
        {
            let filter = focused.value.to_lowercase();
            for pl in list
                .into_iter()
                .filter(|p| p.name.to_lowercase().contains(&filter))
                .take(25)
            {
                let label = format!(
                    "{} ({}/{} lagu)",
                    truncate(&pl.name, 50),
                    pl.track_count,
                    state.config.max_user_playlist_tracks
                );
                resp = resp.add_string_choice(label, pl.name);
            }
        }
    } else if (cmd.data.name == "play" || cmd.data.name == "playlist") && focused.name == "query" {
        if let Ok(items) = state
            .playlists
            .search_history(&guild_id.to_string(), focused.value, 25)
        {
            for item in items {
                let label = if item.uploader.is_empty() {
                    truncate(&item.title, 100)
                } else {
                    truncate(&format!("{} — {}", item.title, item.uploader), 100)
                };
                let val = if item.url.is_empty() {
                    truncate(&item.title, 100)
                } else {
                    truncate(&item.url, 100)
                };
                resp = resp.add_string_choice(label, val);
            }
        }
    }

    let _ = cmd
        .create_response(&ctx.http, CreateInteractionResponse::Autocomplete(resp))
        .await;
}

async fn send_cmd_reply(
    ctx: &Context,
    cmd: &CommandInteraction,
    content: impl Into<String>,
    ephemeral: bool,
) {
    let mut msg = CreateInteractionResponseMessage::new().content(content);
    if ephemeral {
        msg = msg.ephemeral(true);
    }
    let _ = cmd
        .create_response(&ctx.http, CreateInteractionResponse::Message(msg))
        .await;
}

async fn send_cmd_error(
    ctx: &Context,
    cmd: &CommandInteraction,
    err: &str,
    deferred: bool,
) {
    let content = format!("❌ {}", truncate(err, 1800));
    if deferred {
        let _ = cmd
            .edit_response(
                &ctx.http,
                EditInteractionResponse::new()
                    .content(content)
                    .embeds(vec![])
                    .components(vec![]),
            )
            .await;
    } else {
        send_cmd_reply(ctx, cmd, content, true).await;
    }
}

async fn handle_slash_command(ctx: &Context, state: &Arc<BotState>, cmd: &CommandInteraction) {
    let Some(guild_id) = cmd.guild_id else {
        send_cmd_reply(ctx, cmd, "❌ Perintah hanya dapat digunakan di server.", true).await;
        return;
    };
    let player = state.players().get(guild_id);
    let options = cmd.data.options();
    let name = cmd.data.name.as_str();

    if is_voice_control_command(name) {
        let perms = cmd.member.as_ref().and_then(|m| m.permissions);
        if let Err(err) =
            assert_same_voice_channel(ctx, guild_id, cmd.user.id.get(), perms, &player).await
        {
            send_cmd_error(ctx, cmd, &err, false).await;
            return;
        }
    }

    if is_dj_restricted_command(name) {
        match resolve_member(ctx, guild_id, cmd.user.id.get(), cmd.member.as_deref()).await {
            Ok(member) => {
                let dj_role = state
                    .playlists
                    .get_guild_settings(&guild_id.to_string())
                    .ok()
                    .and_then(|s| s.dj_role_id);
                if let Err(err) =
                    assert_dj_or_admin(ctx, guild_id, &member, dj_role.as_deref()).await
                {
                    send_cmd_error(ctx, cmd, &err, false).await;
                    return;
                }
            }
            Err(err) => {
                send_cmd_error(ctx, cmd, &err, false).await;
                return;
            }
        }
    }

    match name {
        "play" => {
            let Some(query) = opt_str(&options, "query") else {
                send_cmd_error(ctx, cmd, "Query tidak valid.", false).await;
                return;
            };
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new()),
                )
                .await;

            let Some(vc_id) = member_voice_channel(ctx, guild_id, cmd.user.id.get()) else {
                send_cmd_error(
                    ctx,
                    cmd,
                    "Kamu harus berada di voice channel terlebih dahulu",
                    true,
                )
                .await;
                return;
            };
            let req_name = cmd
                .member
                .as_deref()
                .map(|m| m.display_name().to_string())
                .unwrap_or_else(|| cmd.user.name.clone());
            let requester = Requester {
                id: cmd.user.id.to_string(),
                name: req_name,
            };

            match player
                .enqueue(vc_id, cmd.channel_id, requester, query)
                .await
            {
                Ok(res) => {
                    let msg = if res.failover {
                        format!(
                            "YouTube sedang error. Memutar lagu dari cache lokal: **{}**.",
                            truncate(&res.tracks[0].title, 120)
                        )
                    } else if res.from_cache {
                        format!(
                            "Memutar dari cache lokal: **{}**.",
                            truncate(&res.tracks[0].title, 120)
                        )
                    } else if res.kind == ResolveKind::Playlist {
                        format!(
                            "📃 Playlist **{}** ditambahkan: {} lagu.",
                            truncate(res.playlist_title.as_deref().unwrap_or("Playlist"), 120),
                            res.tracks.len()
                        )
                    } else if res.is_first_play {
                        format!(
                            "▶️ Memutar **{}**.",
                            truncate(&display_title(&res.tracks[0].title), 120)
                        )
                    } else {
                        format!(
                            "➕ **{}** masuk antrean (#{}).",
                            truncate(&display_title(&res.tracks[0].title), 120),
                            res.queue_len
                        )
                    };
                    let _ = cmd
                        .edit_response(&ctx.http, EditInteractionResponse::new().content(msg))
                        .await;
                    schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
                }
                Err(err) => send_cmd_error(ctx, cmd, &err, true).await,
            }
        }
        "offlinemode" => {
            let Some(query) = opt_str(&options, "query") else { return };
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new()),
                )
                .await;
            let Some(vc_id) = member_voice_channel(ctx, guild_id, cmd.user.id.get()) else {
                send_cmd_error(
                    ctx,
                    cmd,
                    "Kamu harus berada di voice channel terlebih dahulu",
                    true,
                )
                .await;
                return;
            };
            let req_name = cmd
                .member
                .as_deref()
                .map(|m| m.display_name().to_string())
                .unwrap_or_else(|| cmd.user.name.clone());
            match player
                .enable_offline_mode(
                    vc_id,
                    cmd.channel_id,
                    Requester {
                        id: cmd.user.id.to_string(),
                        name: req_name,
                    },
                    query,
                )
                .await
            {
                Ok(tracks) => {
                    let _ = cmd
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new().content(format!(
                                "Mode offline aktif. Memuat {} lagu cache untuk **{}**.",
                                tracks.len(),
                                truncate(query, 100)
                            )),
                        )
                        .await;
                    schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
                }
                Err(err) => send_cmd_error(ctx, cmd, &err, true).await,
            }
        }
        "normalmode" => {
            let changed = player.set_normal_mode("force-normal-command").await;
            send_cmd_reply(
                ctx,
                cmd,
                if changed {
                    "Mode normal aktif kembali. Lagu lokal yang sedang berjalan tetap dilanjutkan."
                } else {
                    "Player sudah berada di mode normal."
                },
                true,
            )
            .await;
            schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
        }
        "skip" => {
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Defer(
                        CreateInteractionResponseMessage::new().ephemeral(true),
                    ),
                )
                .await;
            let member = match resolve_member(ctx, guild_id, cmd.user.id.get(), cmd.member.as_deref()).await {
                Ok(m) => m,
                Err(e) => {
                    send_cmd_error(ctx, cmd, &e, true).await;
                    return;
                }
            };
            match evaluate_skip_access(ctx, state, guild_id, cmd.user.id.get(), &member, &player).await
            {
                SkipAccess::NeedMoreVotes { votes, required } => {
                    let _ = cmd
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new().content(format!(
                                "🗳️ Vote skip: **{votes}/{required}** suara dibutuhkan untuk melewati lagu."
                            )),
                        )
                        .await;
                }
                SkipAccess::Allowed {
                    voted,
                    votes,
                    required,
                } => match player.skip().await {
                    Ok(false) => {
                        let _ = cmd
                            .edit_response(
                                &ctx.http,
                                EditInteractionResponse::new()
                                    .content("Skip sebelumnya masih diproses."),
                            )
                            .await;
                    }
                    Ok(true) => {
                        let msg = if voted {
                            format!("⏭️ Vote skip tercapai ({votes}/{required}). Lagu dilewati.")
                        } else {
                            "Lagu dilewati.".to_string()
                        };
                        let _ = cmd
                            .edit_response(&ctx.http, EditInteractionResponse::new().content(msg))
                            .await;
                        schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
                    }
                    Err(e) => send_cmd_error(ctx, cmd, &e, true).await,
                },
            }
        }
        "previous" => {
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Defer(
                        CreateInteractionResponseMessage::new().ephemeral(true),
                    ),
                )
                .await;
            match player.previous().await {
                Ok(prev) => {
                    let _ = cmd
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new().content(format!(
                                "Memutar kembali lagu sebelumnya: **{}**.",
                                truncate(&prev.title, 120)
                            )),
                        )
                        .await;
                    schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, true).await,
            }
        }
        "pause" => match player.pause().await {
            Ok(paused) => {
                send_cmd_reply(
                    ctx,
                    cmd,
                    if paused {
                        "Playback dijeda."
                    } else {
                        "Playback sudah dalam kondisi jeda."
                    },
                    true,
                )
                .await;
                schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
            }
            Err(e) => send_cmd_error(ctx, cmd, &e, false).await,
        },
        "resume" => match player.resume().await {
            Ok(resumed) => {
                send_cmd_reply(
                    ctx,
                    cmd,
                    if resumed {
                        "Playback dilanjutkan."
                    } else {
                        "Playback sedang berputar."
                    },
                    true,
                )
                .await;
                schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
            }
            Err(e) => send_cmd_error(ctx, cmd, &e, false).await,
        },
        "stop" => {
            let mode247 = player.status().await.mode_247;
            player.stop(!mode247, true).await;
            send_cmd_reply(
                ctx,
                cmd,
                if mode247 {
                    "Playback dihentikan (Mode 24/7 aktif, bot tetap di voice)."
                } else {
                    "Playback dihentikan."
                },
                true,
            )
            .await;
            schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
        }
        "replay" => {
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Defer(
                        CreateInteractionResponseMessage::new().ephemeral(true),
                    ),
                )
                .await;
            match player.replay().await {
                Ok(t) => {
                    let _ = cmd
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new().content(format!(
                                "Memutar ulang: **{}** dari awal.",
                                truncate(&t.title, 100)
                            )),
                        )
                        .await;
                    schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, true).await,
            }
        }
        "seek" => {
            let secs = opt_int(&options, "seconds").unwrap_or(0);
            match player.seek(secs).await {
                Ok(()) => {
                    send_cmd_reply(ctx, cmd, "Playback dipindahkan.", true).await;
                    schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, false).await,
            }
        }
        "skipto" => {
            let pos = opt_int(&options, "position").unwrap_or(1).max(1) as usize;
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Defer(
                        CreateInteractionResponseMessage::new().ephemeral(true),
                    ),
                )
                .await;
            match player.skipto(pos).await {
                Ok(target) => {
                    let _ = cmd
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new().content(format!(
                                "Melompat ke lagu nomor {pos}: **{}**.",
                                truncate(&target.title, 100)
                            )),
                        )
                        .await;
                    schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, true).await,
            }
        }
        "nowplaying" => {
            if let Some(embed) = player.build_now_playing_embed(true).await {
                let _ = cmd
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .embed(embed)
                                .ephemeral(true),
                        ),
                    )
                    .await;
            } else {
                send_cmd_reply(ctx, cmd, "Tidak ada lagu yang sedang diputar.", true).await;
            }
        }
        "queue" => {
            let embed = queue_embed(&player).await;
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .embed(embed)
                            .ephemeral(true),
                    ),
                )
                .await;
        }
        "clear" => {
            let cleared = player.clear_queue().await;
            send_cmd_reply(
                ctx,
                cmd,
                format!("Antrean dikosongkan. Menghapus {cleared} lagu."),
                true,
            )
            .await;
            schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
        }
        "remove" => {
            let pos = opt_int(&options, "position").unwrap_or(1).max(1) as usize;
            match player.remove(pos).await {
                Ok(removed) => {
                    send_cmd_reply(
                        ctx,
                        cmd,
                        format!(
                            "Menghapus lagu nomor {pos}: **{}** dari antrean.",
                            truncate(&removed.title, 100)
                        ),
                        true,
                    )
                    .await;
                    schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, false).await,
            }
        }
        "history" => {
            let has_session = !player.state.lock().await.history.is_empty();
            let desc = if has_session {
                player.history_lines(10).await.join("\n")
            } else {
                let items = state
                    .playlists
                    .search_history(&guild_id.to_string(), "", 10)
                    .unwrap_or_default();
                if items.is_empty() {
                    "Belum ada riwayat lagu.".to_string()
                } else {
                    items
                        .into_iter()
                        .enumerate()
                        .map(|(i, t)| {
                            format!(
                                "`{}.` **{}** ({})",
                                i + 1,
                                truncate(&t.title, 70),
                                if t.uploader.is_empty() {
                                    "Unknown"
                                } else {
                                    &t.uploader
                                }
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            };
            let embed = CreateEmbed::new()
                .colour(Colour::new(0x00c2ff))
                .title("Riwayat Lagu")
                .description(desc);
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .embed(embed)
                            .ephemeral(true),
                    ),
                )
                .await;
        }
        "loop" => {
            let mode = match opt_str(&options, "mode") {
                Some("track") => LoopMode::Track,
                Some("queue") => LoopMode::Queue,
                _ => LoopMode::Off,
            };
            player.set_loop_mode(mode).await;
            send_cmd_reply(
                ctx,
                cmd,
                format!("Loop mode diubah ke `{}`.", mode.as_str()),
                true,
            )
            .await;
            schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
        }
        "shuffle" => {
            let total = player.shuffle().await;
            send_cmd_reply(ctx, cmd, format!("Queue diacak. Total: {total}."), true).await;
            schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
        }
        "autoplay" => {
            let enabled = player.toggle_autoplay().await;
            send_cmd_reply(ctx, cmd, format!("Autoplay `{enabled}`."), true).await;
            schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
        }
        "help" => {
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .embed(help_embed(&state.config))
                            .ephemeral(true),
                    ),
                )
                .await;
        }
        "move" => {
            let from = opt_int(&options, "from").unwrap_or(0).max(0) as usize;
            let to = opt_int(&options, "to").unwrap_or(0).max(0) as usize;
            match player.move_track(from, to).await {
                Ok(()) => {
                    send_cmd_reply(ctx, cmd, "Queue diperbarui.", true).await;
                    schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, false).await,
            }
        }
        "status" => {
            let embed = status_embed(state, &player).await;
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .embed(embed)
                            .ephemeral(true),
                    ),
                )
                .await;
        }
        "lyrics" => reply_lyrics_command(ctx, cmd, &player).await,
        "cache-stats" => {
            let stats = state.audio_cache.get_stats().await;
            let embed = CreateEmbed::new()
                .colour(Colour::new(0x3498db))
                .title("Cache Stats")
                .description(format!(
                    "Jumlah lagu: `{}` / `{}`\nTotal size: `{}` / `{}`",
                    stats.total_tracks,
                    stats.max_tracks,
                    format_bytes(stats.total_bytes),
                    format_bytes(stats.max_bytes)
                ));
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .embed(embed)
                            .ephemeral(true),
                    ),
                )
                .await;
        }
        "cache-list" => {
            let query = opt_str(&options, "query").unwrap_or("").to_string();
            let session_id = create_cache_list_session(state, cmd.user.id.get(), query.clone()).await;
            let (embed, page, total_pages) = build_cache_list_view(state, &query, 0).await;
            let components = build_cache_list_components(&session_id, page, total_pages);
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .embed(embed)
                            .components(components)
                            .ephemeral(true),
                    ),
                )
                .await;
        }
        "cache-delete" => {
            let query = opt_str(&options, "query").unwrap_or("");
            match state.audio_cache.delete_by_query(query).await {
                None => {
                    send_cmd_reply(
                        ctx,
                        cmd,
                        format!("Cache tidak menemukan lagu untuk \"{}\".", truncate(query, 80)),
                        true,
                    )
                    .await;
                }
                Some(removed) => {
                    send_cmd_reply(
                        ctx,
                        cmd,
                        format!(
                            "Cache menghapus **{}** ({}).",
                            truncate(
                                removed
                                    .track
                                    .title
                                    .as_deref()
                                    .unwrap_or(&removed.canonical_key),
                                120
                            ),
                            format_bytes(removed.size_bytes)
                        ),
                        true,
                    )
                    .await;
                }
            }
        }
        "sleep" => {
            let mins = opt_int(&options, "minutes").unwrap_or(0);
            match player.set_sleep(mins).await {
                Ok(until) => {
                    send_cmd_reply(
                        ctx,
                        cmd,
                        format!("Sleep timer aktif sampai <t:{}:R>.", until / 1000),
                        true,
                    )
                    .await;
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, false).await,
            }
        }
        "247" => {
            let next = !player.status().await.mode_247;
            if let Err(e) = state.playlists.set_mode_247(&guild_id.to_string(), next) {
                send_cmd_error(ctx, cmd, &e, false).await;
                return;
            }
            player.set_mode_247(next).await;
            send_cmd_reply(
                ctx,
                cmd,
                if next {
                    "🌙 Mode **24/7 aktif**: bot tidak akan disconnect otomatis saat idle atau voice kosong."
                } else {
                    "☀️ Mode **24/7 nonaktif**: timer idle/voice kosong kembali normal."
                },
                true,
            )
            .await;
        }
        "djrole" => {
            let member = match resolve_member(ctx, guild_id, cmd.user.id.get(), cmd.member.as_deref()).await {
                Ok(m) => m,
                Err(e) => {
                    send_cmd_error(ctx, cmd, &e, false).await;
                    return;
                }
            };
            let perms = member_permissions(ctx, guild_id, &member).await;
            if !perms.contains(Permissions::MANAGE_GUILD) && !perms.contains(Permissions::ADMINISTRATOR)
            {
                send_cmd_error(
                    ctx,
                    cmd,
                    "Perintah `/djrole` memerlukan izin **Manage Server**.",
                    false,
                )
                .await;
                return;
            }
            if let Some(ResolvedOption {
                name: sub_name,
                value: ResolvedValue::SubCommand(sub_opts),
                ..
            }) = options.first()
            {
                if *sub_name == "set" {
                    if let Some(role_id) = opt_role(sub_opts, "role") {
                        let _ = state
                            .playlists
                            .set_dj_role(&guild_id.to_string(), Some(&role_id.to_string()));
                        send_cmd_reply(
                            ctx,
                            cmd,
                            format!("🎧 Role DJ ditetapkan ke <@&{role_id}>."),
                            true,
                        )
                        .await;
                    }
                } else {
                    let _ = state.playlists.set_dj_role(&guild_id.to_string(), None);
                    send_cmd_reply(
                        ctx,
                        cmd,
                        "🎧 Pembatasan role DJ dihapus. Semua listener di voice dapat mengontrol player.",
                        true,
                    )
                    .await;
                }
            }
        }
        "reconnect" => {
            let Some(vc_id) = member_voice_channel(ctx, guild_id, cmd.user.id.get()) else {
                send_cmd_error(
                    ctx,
                    cmd,
                    "Kamu harus berada di voice channel terlebih dahulu",
                    false,
                )
                .await;
                return;
            };
            match player.reconnect(vc_id).await {
                Ok(()) => {
                    send_cmd_reply(ctx, cmd, "Voice connection disambungkan ulang.", true).await;
                    schedule_command_delete(Arc::clone(&ctx.http), cmd.clone());
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, false).await,
            }
        }
        "playlist" => handle_playlist_subcommand(ctx, state, cmd, guild_id, &player, &options).await,
        _ => {}
    }
}

async fn handle_playlist_subcommand(
    ctx: &Context,
    state: &BotState,
    cmd: &CommandInteraction,
    guild_id: GuildId,
    player: &Arc<GuildPlayer>,
    options: &[ResolvedOption<'_>],
) {
    let Some(ResolvedOption {
        name: sub_name,
        value: ResolvedValue::SubCommand(sub_opts),
        ..
    }) = options.first()
    else {
        return;
    };
    let g_str = guild_id.to_string();
    let u_str = cmd.user.id.to_string();

    match *sub_name {
        "create" => {
            let name = opt_str(sub_opts, "name").unwrap_or("");
            match state.playlists.create_playlist(&g_str, &u_str, name) {
                Ok(pl) => {
                    send_cmd_reply(
                        ctx,
                        cmd,
                        format!(
                            "✅ Playlist **{}** berhasil dibuat. Gunakan `/playlist add` untuk menambah lagu.",
                            pl.name
                        ),
                        true,
                    )
                    .await;
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, false).await,
            }
        }
        "import" => {
            let name = opt_str(sub_opts, "name").unwrap_or("");
            let url = opt_str(sub_opts, "url").unwrap_or("");
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Defer(
                        CreateInteractionResponseMessage::new().ephemeral(true),
                    ),
                )
                .await;
            match state.ytdlp.resolve(url, false).await {
                Ok(res) if !res.tracks.is_empty() => {
                    let tracks: Vec<NewPlaylistTrack> = res
                        .tracks
                        .into_iter()
                        .map(|t| NewPlaylistTrack {
                            title: t.title,
                            url: t.webpage_url.or(t.url).unwrap_or_default(),
                            uploader: t.uploader,
                            duration: t.duration,
                            thumbnail: t.thumbnail,
                        })
                        .collect();
                    match state.playlists.import_playlist(&g_str, &u_str, name, &tracks) {
                        Ok(r) => {
                            let mut msg = format!(
                                "✅ Berhasil mengimpor **{} lagu** ke playlist **{}**.",
                                r.imported_count, r.name
                            );
                            if r.total_provided > r.imported_count {
                                msg.push_str(&format!(
                                    " *(Dibatasi hingga {} lagu pertama dari {} lagu)*",
                                    state.config.max_user_playlist_tracks, r.total_provided
                                ));
                            }
                            let _ = cmd
                                .edit_response(&ctx.http, EditInteractionResponse::new().content(msg))
                                .await;
                        }
                        Err(e) => send_cmd_error(ctx, cmd, &e, true).await,
                    }
                }
                Ok(_) => {
                    send_cmd_error(
                        ctx,
                        cmd,
                        "URL YouTube tidak valid atau playlist tidak memiliki lagu.",
                        true,
                    )
                    .await;
                }
                Err(e) => send_cmd_error(ctx, cmd, &e.message, true).await,
            }
        }
        "add" => {
            let name = opt_str(sub_opts, "name").unwrap_or("");
            let query = opt_str(sub_opts, "query").unwrap_or("");
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Defer(
                        CreateInteractionResponseMessage::new().ephemeral(true),
                    ),
                )
                .await;
            match state.ytdlp.resolve(query, false).await {
                Ok(res) if !res.tracks.is_empty() => {
                    let t = &res.tracks[0];
                    let item = NewPlaylistTrack {
                        title: t.title.clone(),
                        url: t
                            .webpage_url
                            .clone()
                            .or_else(|| t.url.clone())
                            .unwrap_or_default(),
                        uploader: t.uploader.clone(),
                        duration: t.duration,
                        thumbnail: t.thumbnail.clone(),
                    };
                    match state.playlists.add_track(&g_str, &u_str, name, &item) {
                        Ok(r) => {
                            let _ = cmd
                                .edit_response(
                                    &ctx.http,
                                    EditInteractionResponse::new().content(format!(
                                        "✅ Menambahkan **{}** ke playlist **{name}** (posisi #{}, total {}/{}).",
                                        truncate(&t.title, 80),
                                        r.position,
                                        r.track_count,
                                        state.config.max_user_playlist_tracks
                                    )),
                                )
                                .await;
                        }
                        Err(e) => send_cmd_error(ctx, cmd, &e, true).await,
                    }
                }
                Ok(_) => send_cmd_error(ctx, cmd, "Lagu tidak ditemukan.", true).await,
                Err(e) => send_cmd_error(ctx, cmd, &e.message, true).await,
            }
        }
        "add-current" => {
            let cur = player.state.lock().await.current.clone();
            let Some(track) = cur else {
                send_cmd_reply(
                    ctx,
                    cmd,
                    "❌ Tidak ada lagu yang sedang diputar saat ini.",
                    true,
                )
                .await;
                return;
            };
            let Some(name) = opt_str(sub_opts, "name") else {
                let user_pls = state.playlists.get_playlists(&g_str, &u_str).unwrap_or_default();
                if user_pls.is_empty() {
                    send_cmd_reply(
                        ctx,
                        cmd,
                        "Anda belum memiliki playlist di server ini. Buat dengan `/playlist create <nama>`.",
                        true,
                    )
                    .await;
                    return;
                }
                let row = build_playlist_select_row(
                    &user_pls,
                    "playlist:select_save_current",
                    "Pilih playlist tujuan...",
                    state.config.max_user_playlist_tracks,
                );
                let _ = cmd
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(format!(
                                    "Pilih playlist tujuan untuk **{}**:",
                                    truncate(&track.title, 80)
                                ))
                                .components(vec![row])
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            let item = NewPlaylistTrack {
                title: track.title.clone(),
                url: track.url.or(track.webpage_url).unwrap_or_default(),
                uploader: track.uploader,
                duration: track.duration,
                thumbnail: track.thumbnail,
            };
            match state.playlists.add_track(&g_str, &u_str, name, &item) {
                Ok(r) => {
                    send_cmd_reply(
                        ctx,
                        cmd,
                        format!(
                            "✅ Menambahkan lagu yang sedang diputar **{}** ke playlist **{name}** (posisi #{}, total {}/{}).",
                            truncate(&track.title, 80),
                            r.position,
                            r.track_count,
                            state.config.max_user_playlist_tracks
                        ),
                        true,
                    )
                    .await;
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, false).await,
            }
        }
        "play" => {
            let Some(name) = opt_str(sub_opts, "name") else {
                let user_pls = state.playlists.get_playlists(&g_str, &u_str).unwrap_or_default();
                if user_pls.is_empty() {
                    send_cmd_reply(
                        ctx,
                        cmd,
                        "Anda belum memiliki playlist di server ini. Buat dengan `/playlist create <nama>` atau `/playlist import <nama> <url>`.",
                        true,
                    )
                    .await;
                    return;
                }
                let row = build_playlist_select_row(
                    &user_pls,
                    "playlist:select_play",
                    "Pilih playlist untuk diputar...",
                    state.config.max_user_playlist_tracks,
                );
                let _ = cmd
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("Pilih playlist yang ingin Anda putar:")
                                .components(vec![row])
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };

            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new()),
                )
                .await;
            let tracks_res = state.playlists.get_all_tracks(&g_str, &u_str, name);
            let tracks_items = match tracks_res {
                Ok(Some(v)) if !v.is_empty() => v,
                Ok(Some(_)) => {
                    send_cmd_error(
                        ctx,
                        cmd,
                        &format!(
                            "Playlist **{name}** masih kosong. Tambah lagu dulu dengan `/playlist add`."
                        ),
                        true,
                    )
                    .await;
                    return;
                }
                Ok(None) => {
                    send_cmd_error(
                        ctx,
                        cmd,
                        &format!("Playlist **{name}** tidak ditemukan."),
                        true,
                    )
                    .await;
                    return;
                }
                Err(e) => {
                    send_cmd_error(ctx, cmd, &e, true).await;
                    return;
                }
            };

            let Some(vc_id) = member_voice_channel(ctx, guild_id, cmd.user.id.get()) else {
                send_cmd_error(
                    ctx,
                    cmd,
                    "Kamu harus berada di voice channel terlebih dahulu",
                    true,
                )
                .await;
                return;
            };
            let req_name = cmd
                .member
                .as_deref()
                .map(|m| m.display_name().to_string())
                .unwrap_or_else(|| cmd.user.name.clone());
            let now = now_unix_ms();
            let converted: Vec<omnia_music::services::ytdlp::Track> = tracks_items
                .into_iter()
                .map(|t| omnia_music::services::ytdlp::Track {
                    id: t.id.to_string(),
                    title: t.title,
                    url: Some(t.url.clone()),
                    webpage_url: Some(t.url),
                    stream_url: None,
                    local_path: None,
                    duration: t.duration,
                    uploader: if t.uploader.is_empty() {
                        "Unknown".into()
                    } else {
                        t.uploader
                    },
                    thumbnail: t.thumbnail,
                    source: "youtube".into(),
                    search_query: None,
                    prepared_at: None,
                    seek_seconds: 0,
                    http_headers: None,
                    metadata_pending: false,
                    canonical_key: None,
                    requester: None,
                    added_at: now,
                    original_query: None,
                    request_started_at: now,
                    offline_mode_track: false,
                    failover_from_youtube: false,
                    cache_status: None,
                    cache_error: None,
                })
                .collect();
            let count = converted.len();
            match player
                .play_playlist(
                    vc_id,
                    cmd.channel_id,
                    Requester {
                        id: u_str,
                        name: req_name,
                    },
                    name,
                    converted,
                )
                .await
            {
                Ok(_) => {
                    let _ = cmd
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new().content(format!(
                                "▶️ Memutar playlist **{name}** ({count} lagu) ke antrean."
                            )),
                        )
                        .await;
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, true).await,
            }
        }
        "list" => {
            let list = state.playlists.get_playlists(&g_str, &u_str).unwrap_or_default();
            if list.is_empty() {
                send_cmd_reply(
                    ctx,
                    cmd,
                    "Anda belum memiliki playlist di server ini. Buat dengan `/playlist create <nama>` atau `/playlist import <nama> <url>`.",
                    true,
                )
                .await;
                return;
            }
            let desc = list
                .iter()
                .enumerate()
                .map(|(i, pl)| {
                    format!(
                        "{}. **{}** — {}/{} lagu ({})",
                        i + 1,
                        pl.name,
                        pl.track_count,
                        state.config.max_user_playlist_tracks,
                        format_duration(pl.total_duration)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let embed = CreateEmbed::new()
                .colour(Colour::new(0x3498db))
                .title(format!(
                    "Playlist Anda di Server Ini ({}/{})",
                    list.len(),
                    state.config.max_user_playlists
                ))
                .description(desc)
                .footer(CreateEmbedFooter::new(
                    "Putar dengan /playlist play | Detail dengan /playlist view",
                ));
            let _ = cmd
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .embed(embed)
                            .ephemeral(true),
                    ),
                )
                .await;
        }
        "view" => {
            let page = opt_int(sub_opts, "page").unwrap_or(1).max(1) as usize;
            let Some(name) = opt_str(sub_opts, "name") else {
                let user_pls = state.playlists.get_playlists(&g_str, &u_str).unwrap_or_default();
                if user_pls.is_empty() {
                    send_cmd_reply(
                        ctx,
                        cmd,
                        "Anda belum memiliki playlist di server ini. Buat dengan `/playlist create <nama>` atau `/playlist import <nama> <url>`.",
                        true,
                    )
                    .await;
                    return;
                }
                let row = build_playlist_select_row(
                    &user_pls,
                    "playlist:select_view",
                    "Pilih playlist untuk dilihat...",
                    state.config.max_user_playlist_tracks,
                );
                let _ = cmd
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("Pilih playlist yang ingin Anda lihat:")
                                .components(vec![row])
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            match state
                .playlists
                .get_playlist_with_tracks(&g_str, &u_str, name, page, 10)
            {
                Ok(None) => {
                    send_cmd_reply(ctx, cmd, format!("❌ Playlist **{name}** tidak ditemukan."), true).await;
                }
                Ok(Some(data)) if data.total_tracks == 0 => {
                    send_cmd_reply(
                        ctx,
                        cmd,
                        format!("Playlist **{}** masih kosong.", data.name),
                        true,
                    )
                    .await;
                }
                Ok(Some(data)) => {
                    let embed =
                        render_playlist_view_embed(&data, state.config.max_user_playlist_tracks);
                    let _ = cmd
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .embed(embed)
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, false).await,
            }
        }
        "remove" => {
            let Some(name) = opt_str(sub_opts, "name") else {
                let user_pls = state.playlists.get_playlists(&g_str, &u_str).unwrap_or_default();
                if user_pls.is_empty() {
                    send_cmd_reply(ctx, cmd, "Anda belum memiliki playlist di server ini.", true)
                        .await;
                    return;
                }
                let row = build_playlist_select_row(
                    &user_pls,
                    "playlist:select_remove_pick_playlist",
                    "Pilih playlist...",
                    state.config.max_user_playlist_tracks,
                );
                let _ = cmd
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("Pilih playlist yang lagunya ingin dihapus:")
                                .components(vec![row])
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            let Some(position) = opt_int(sub_opts, "position") else {
                match state.playlists.get_all_tracks(&g_str, &u_str, name) {
                    Ok(None) => {
                        send_cmd_reply(
                            ctx,
                            cmd,
                            format!("❌ Playlist **{name}** tidak ditemukan."),
                            true,
                        )
                        .await;
                    }
                    Ok(Some(tracks)) if tracks.is_empty() => {
                        send_cmd_reply(ctx, cmd, format!("Playlist **{name}** masih kosong."), true)
                            .await;
                    }
                    Ok(Some(tracks)) => {
                        let opts: Vec<CreateSelectMenuOption> = tracks
                            .iter()
                            .take(25)
                            .map(|t| {
                                CreateSelectMenuOption::new(
                                    format!("{}. {}", t.position, truncate(&t.title, 45)),
                                    t.position.to_string(),
                                )
                                .description(format!(
                                    "{} ({})",
                                    truncate(
                                        if t.uploader.is_empty() {
                                            "Unknown"
                                        } else {
                                            &t.uploader
                                        },
                                        30
                                    ),
                                    format_duration(t.duration)
                                ))
                            })
                            .collect();
                        let encoded_name = url::form_urlencoded::byte_serialize(name.as_bytes())
                            .collect::<String>();
                        let menu = CreateSelectMenu::new(
                            format!("playlist:select_remove_track:{encoded_name}"),
                            CreateSelectMenuKind::String { options: opts },
                        )
                        .placeholder("Pilih lagu yang ingin dihapus...");
                        let _ = cmd
                            .create_response(
                                &ctx.http,
                                CreateInteractionResponse::Message(
                                    CreateInteractionResponseMessage::new()
                                        .content(format!(
                                            "Pilih lagu dari **{name}** yang ingin dihapus:"
                                        ))
                                        .components(vec![CreateActionRow::SelectMenu(menu)])
                                        .ephemeral(true),
                                ),
                            )
                            .await;
                    }
                    Err(e) => send_cmd_error(ctx, cmd, &e, false).await,
                }
                return;
            };
            match state.playlists.remove_track(&g_str, &u_str, name, position) {
                Ok(res) => {
                    send_cmd_reply(
                        ctx,
                        cmd,
                        format!(
                            "✅ Lagu **{}** dihapus dari playlist **{name}**. Sisa: {} lagu.",
                            truncate(&res.removed_title, 80),
                            res.remaining_count
                        ),
                        true,
                    )
                    .await;
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, false).await,
            }
        }
        "delete" => {
            let Some(name) = opt_str(sub_opts, "name") else {
                let user_pls = state.playlists.get_playlists(&g_str, &u_str).unwrap_or_default();
                if user_pls.is_empty() {
                    send_cmd_reply(ctx, cmd, "Anda belum memiliki playlist di server ini.", true)
                        .await;
                    return;
                }
                let row = build_playlist_select_row(
                    &user_pls,
                    "playlist:select_delete",
                    "Pilih playlist yang akan dihapus...",
                    state.config.max_user_playlist_tracks,
                );
                let _ = cmd
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("Pilih playlist yang ingin Anda hapus:")
                                .components(vec![row])
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            match state.playlists.delete_playlist(&g_str, &u_str, name) {
                Ok(()) => {
                    send_cmd_reply(ctx, cmd, format!("🗑️ Playlist **{name}** berhasil dihapus."), true)
                        .await;
                }
                Err(e) => send_cmd_error(ctx, cmd, &e, false).await,
            }
        }
        _ => {}
    }
}

async fn handle_button(ctx: &Context, state: &Arc<BotState>, comp: &ComponentInteraction) {
    let Some(guild_id) = comp.guild_id else { return };
    let player = state.players().get(guild_id);
    let custom_id = comp.data.custom_id.as_str();

    if let Some(rest) = custom_id.strip_prefix("cache:list:") {
        let mut parts = rest.splitn(2, ':');
        let session_id = parts.next().unwrap_or("");
        let action = parts.next().unwrap_or("");
        cleanup_cache_sessions(state).await;

        let (owner_id, cur_query, mut page) = {
            let mut guard = state.cache_list_sessions.lock().await;
            let Some(session) = guard.get_mut(session_id) else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("Sesi cache list sudah kedaluwarsa. Jalankan `/cache-list` lagi.")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            session.updated_at = now_unix_ms();
            (session.user_id, session.query.clone(), session.page)
        };

        if owner_id != comp.user.id.get() {
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("Tombol ini hanya bisa dipakai oleh pembuat sesi cache list.")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }

        if action == "search" {
            let input = CreateInputText::new(InputTextStyle::Short, "Judul / keyword", "query")
                .required(false)
                .max_length(100)
                .value(cur_query)
                .placeholder("Kosongkan untuk tampilkan semua lagu");
            let modal = CreateModal::new(format!("cache:list:search:{session_id}"), "Search Cache")
                .components(vec![CreateActionRow::InputText(input)]);
            let _ = comp
                .create_response(&ctx.http, CreateInteractionResponse::Modal(modal))
                .await;
            return;
        }

        if action == "prev" {
            page = page.saturating_sub(1);
        } else if action == "next" {
            page += 1;
        }

        let (embed, actual_page, total_pages) =
            build_cache_list_view(state, &cur_query, page).await;
        if let Some(s) = state.cache_list_sessions.lock().await.get_mut(session_id) {
            s.page = actual_page;
        }
        let components = build_cache_list_components(session_id, actual_page, total_pages);
        let _ = comp
            .create_response(
                &ctx.http,
                CreateInteractionResponse::UpdateMessage(
                    CreateInteractionResponseMessage::new()
                        .embed(embed)
                        .components(components),
                ),
            )
            .await;
        return;
    }

    if is_voice_control_button(custom_id) {
        let perms = comp.member.as_ref().and_then(|m| m.permissions);
        if let Err(err) =
            assert_same_voice_channel(ctx, guild_id, comp.user.id.get(), perms, &player).await
        {
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(format!("❌ {err}"))
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        }
    }

    if is_dj_restricted_button(custom_id) {
        if let Ok(member) = resolve_member(ctx, guild_id, comp.user.id.get(), comp.member.as_ref()).await {
            let dj_role = state
                .playlists
                .get_guild_settings(&guild_id.to_string())
                .ok()
                .and_then(|s| s.dj_role_id);
            if let Err(err) =
                assert_dj_or_admin(ctx, guild_id, &member, dj_role.as_deref()).await
            {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(format!("❌ {err}"))
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
        }
    }

    match custom_id {
        "player:toggle" => match player.toggle_pause().await {
            Ok(_) => {
                let _ = comp
                    .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                    .await;
            }
            Err(e) => {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content(format!("❌ {e}"))
                                .ephemeral(true),
                        ),
                    )
                    .await;
            }
        },
        "player:skip" => {
            let member = match resolve_member(ctx, guild_id, comp.user.id.get(), comp.member.as_ref()).await {
                Ok(m) => m,
                Err(e) => {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content(format!("❌ {e}"))
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                    return;
                }
            };
            match evaluate_skip_access(ctx, state, guild_id, comp.user.id.get(), &member, &player)
                .await
            {
                SkipAccess::NeedMoreVotes { votes, required } => {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::Message(
                                CreateInteractionResponseMessage::new()
                                    .content(format!(
                                        "🗳️ Vote skip: **{votes}/{required}** suara dibutuhkan untuk melewati lagu."
                                    ))
                                    .ephemeral(true),
                            ),
                        )
                        .await;
                }
                SkipAccess::Allowed {
                    voted,
                    votes,
                    required,
                } => {
                    let _ = comp
                        .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                        .await;
                    match player.skip().await {
                        Ok(false) => {
                            let _ = comp
                                .create_followup(
                                    &ctx.http,
                                    CreateInteractionResponseFollowup::new()
                                        .content("⏳ Skip sebelumnya masih diproses.")
                                        .ephemeral(true),
                                )
                                .await;
                        }
                        Ok(true) if voted => {
                            let _ = comp
                                .create_followup(
                                    &ctx.http,
                                    CreateInteractionResponseFollowup::new().content(format!(
                                        "⏭️ Vote skip tercapai ({votes}/{required})."
                                    )),
                                )
                                .await;
                        }
                        Ok(true) => {}
                        Err(e) => {
                            let _ = comp
                                .create_followup(
                                    &ctx.http,
                                    CreateInteractionResponseFollowup::new()
                                        .content(format!("❌ {e}"))
                                        .ephemeral(true),
                                )
                                .await;
                        }
                    }
                }
            }
        }
        "player:stop" => {
            let _ = comp
                .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                .await;
            let mode247 = player.status().await.mode_247;
            player.stop(!mode247, true).await;
        }
        "player:shuffle" => {
            let q_len = player.state.lock().await.queue.len();
            if q_len < 2 {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("Antrean terlalu pendek untuk diacak.")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                schedule_component_delete(Arc::clone(&ctx.http), comp.clone());
                return;
            }
            player.shuffle().await;
            let _ = comp
                .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                .await;
        }
        "player:autoplay" => {
            player.toggle_autoplay().await;
            let _ = comp
                .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                .await;
        }
        "player:loop" => {
            player.next_loop_mode().await;
            let _ = comp
                .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
                .await;
        }
        "player:queue" => {
            let embed = queue_embed(&player).await;
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .embed(embed)
                            .ephemeral(true),
                    ),
                )
                .await;
        }
        "player:lyrics" => reply_lyrics_button(ctx, comp, &player).await,
        "player:playlist" => {
            let cur = player.state.lock().await.current.clone();
            let Some(track) = cur else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("Tidak ada lagu yang sedang diputar.")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            };
            let user_pls = state
                .playlists
                .get_playlists(&guild_id.to_string(), &comp.user.id.to_string())
                .unwrap_or_default();
            if user_pls.is_empty() {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::Message(
                            CreateInteractionResponseMessage::new()
                                .content("Anda belum memiliki playlist di server ini. Buat playlist baru terlebih dahulu dengan `/playlist create <nama>`.")
                                .ephemeral(true),
                        ),
                    )
                    .await;
                return;
            }
            let row = build_playlist_select_row(
                &user_pls,
                "playlist:select_save_current",
                "Pilih playlist tujuan...",
                state.config.max_user_playlist_tracks,
            );
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content(format!(
                                "Simpan lagu yang sedang diputar **{}** ke:",
                                truncate(&track.title, 80)
                            ))
                            .components(vec![row])
                            .ephemeral(true),
                    ),
                )
                .await;
        }
        _ => {}
    }
}

async fn handle_modal(ctx: &Context, state: &Arc<BotState>, modal: &ModalInteraction) {
    let Some(session_id) = modal.data.custom_id.strip_prefix("cache:list:search:") else {
        return;
    };
    cleanup_cache_sessions(state).await;

    let mut query_val = String::new();
    for row in &modal.data.components {
        for comp in &row.components {
            if let ActionRowComponent::InputText(input) = comp
                && input.custom_id == "query"
            {
                query_val = input.value.as_deref().unwrap_or("").trim().to_string();
            }
        }
    }

    let owner_ok = {
        let mut guard = state.cache_list_sessions.lock().await;
        let Some(session) = guard.get_mut(session_id) else {
            let _ = modal
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::Message(
                        CreateInteractionResponseMessage::new()
                            .content("Sesi cache list sudah kedaluwarsa. Jalankan `/cache-list` lagi.")
                            .ephemeral(true),
                    ),
                )
                .await;
            return;
        };
        if session.user_id != modal.user.id.get() {
            false
        } else {
            session.query = query_val.clone();
            session.page = 0;
            session.updated_at = now_unix_ms();
            true
        }
    };

    if !owner_ok {
        let _ = modal
            .create_response(
                &ctx.http,
                CreateInteractionResponse::Message(
                    CreateInteractionResponseMessage::new()
                        .content("Form ini hanya bisa dipakai oleh pembuat sesi cache list.")
                        .ephemeral(true),
                ),
            )
            .await;
        return;
    }

    let (embed, page, total_pages) = build_cache_list_view(state, &query_val, 0).await;
    let components = build_cache_list_components(session_id, page, total_pages);
    let _ = modal
        .create_response(
            &ctx.http,
            CreateInteractionResponse::UpdateMessage(
                CreateInteractionResponseMessage::new()
                    .embed(embed)
                    .components(components),
            ),
        )
        .await;
}

async fn handle_select_menu(ctx: &Context, state: &Arc<BotState>, comp: &ComponentInteraction) {
    let Some(guild_id) = comp.guild_id else { return };
    let ComponentInteractionDataKind::StringSelect { values } = &comp.data.kind else {
        return;
    };
    let Some(selected) = values.first() else { return };

    let g_str = guild_id.to_string();
    let u_str = comp.user.id.to_string();
    let custom_id = comp.data.custom_id.as_str();

    match custom_id {
        "playlist:select_save_current" => {
            let player = state.players().get(guild_id);
            let cur = player.state.lock().await.current.clone();
            let Some(track) = cur else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new()
                                .content("❌ Tidak ada lagu yang sedang diputar saat ini.")
                                .components(vec![]),
                        ),
                    )
                    .await;
                return;
            };
            let item = NewPlaylistTrack {
                title: track.title.clone(),
                url: track.url.or(track.webpage_url).unwrap_or_default(),
                uploader: track.uploader,
                duration: track.duration,
                thumbnail: track.thumbnail,
            };
            match state.playlists.add_track(&g_str, &u_str, selected, &item) {
                Ok(res) => {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::UpdateMessage(
                                CreateInteractionResponseMessage::new()
                                    .content(format!(
                                        "✅ Menambahkan **{}** ke playlist **{selected}** (posisi #{}, total {}/{}).",
                                        truncate(&track.title, 80),
                                        res.position,
                                        res.track_count,
                                        state.config.max_user_playlist_tracks
                                    ))
                                    .components(vec![]),
                            ),
                        )
                        .await;
                }
                Err(e) => {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::UpdateMessage(
                                CreateInteractionResponseMessage::new()
                                    .content(format!("❌ {e}"))
                                    .components(vec![]),
                            ),
                        )
                        .await;
                }
            }
        }
        "playlist:select_play" => {
            let tracks = match state.playlists.get_all_tracks(&g_str, &u_str, selected) {
                Ok(Some(v)) if !v.is_empty() => v,
                _ => {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::UpdateMessage(
                                CreateInteractionResponseMessage::new()
                                    .content(format!(
                                        "❌ Playlist **{selected}** masih kosong atau tidak ditemukan."
                                    ))
                                    .components(vec![]),
                            ),
                        )
                        .await;
                    return;
                }
            };
            let Some(vc_id) = member_voice_channel(ctx, guild_id, comp.user.id.get()) else {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new()
                                .content("❌ Kamu harus berada di voice channel terlebih dahulu")
                                .components(vec![]),
                        ),
                    )
                    .await;
                return;
            };
            let count = tracks.len();
            let _ = comp
                .create_response(
                    &ctx.http,
                    CreateInteractionResponse::UpdateMessage(
                        CreateInteractionResponseMessage::new()
                            .content(format!("⏳ Memuat playlist **{selected}** ({count} lagu)..."))
                            .components(vec![]),
                    ),
                )
                .await;

            let req_name = resolve_member(ctx, guild_id, comp.user.id.get(), comp.member.as_ref())
                .await
                .map(|m| m.display_name().to_string())
                .unwrap_or_else(|_| comp.user.name.clone());
            let now = now_unix_ms();
            let converted: Vec<omnia_music::services::ytdlp::Track> = tracks
                .into_iter()
                .map(|t| omnia_music::services::ytdlp::Track {
                    id: t.id.to_string(),
                    title: t.title,
                    url: Some(t.url.clone()),
                    webpage_url: Some(t.url),
                    stream_url: None,
                    local_path: None,
                    duration: t.duration,
                    uploader: if t.uploader.is_empty() {
                        "Unknown".into()
                    } else {
                        t.uploader
                    },
                    thumbnail: t.thumbnail,
                    source: "youtube".into(),
                    search_query: None,
                    prepared_at: None,
                    seek_seconds: 0,
                    http_headers: None,
                    metadata_pending: false,
                    canonical_key: None,
                    requester: None,
                    added_at: now,
                    original_query: None,
                    request_started_at: now,
                    offline_mode_track: false,
                    failover_from_youtube: false,
                    cache_status: None,
                    cache_error: None,
                })
                .collect();
            let player = state.players().get(guild_id);
            match player
                .play_playlist(
                    vc_id,
                    comp.channel_id,
                    Requester {
                        id: u_str,
                        name: req_name,
                    },
                    selected,
                    converted,
                )
                .await
            {
                Ok(_) => {
                    let _ = comp
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new().content(format!(
                                "▶️ Memutar playlist **{selected}** ({count} lagu) ke antrean."
                            )),
                        )
                        .await;
                }
                Err(e) => {
                    let _ = comp
                        .edit_response(
                            &ctx.http,
                            EditInteractionResponse::new().content(format!("❌ {e}")),
                        )
                        .await;
                }
            }
        }
        "playlist:select_view" => {
            match state
                .playlists
                .get_playlist_with_tracks(&g_str, &u_str, selected, 1, 10)
            {
                Ok(Some(data)) if data.total_tracks > 0 => {
                    let embed =
                        render_playlist_view_embed(&data, state.config.max_user_playlist_tracks);
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::UpdateMessage(
                                CreateInteractionResponseMessage::new()
                                    .content("")
                                    .embed(embed)
                                    .components(vec![]),
                            ),
                        )
                        .await;
                }
                _ => {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::UpdateMessage(
                                CreateInteractionResponseMessage::new()
                                    .content(format!(
                                        "Playlist **{selected}** masih kosong atau tidak ditemukan."
                                    ))
                                    .components(vec![]),
                            ),
                        )
                        .await;
                }
            }
        }
        "playlist:select_delete" => match state.playlists.delete_playlist(&g_str, &u_str, selected) {
            Ok(()) => {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new()
                                .content(format!("🗑️ Playlist **{selected}** berhasil dihapus."))
                                .components(vec![]),
                        ),
                    )
                    .await;
            }
            Err(e) => {
                let _ = comp
                    .create_response(
                        &ctx.http,
                        CreateInteractionResponse::UpdateMessage(
                            CreateInteractionResponseMessage::new()
                                .content(format!("❌ {e}"))
                                .components(vec![]),
                        ),
                    )
                    .await;
            }
        },
        "playlist:select_remove_pick_playlist" => {
            match state.playlists.get_all_tracks(&g_str, &u_str, selected) {
                Ok(Some(tracks)) if !tracks.is_empty() => {
                    let opts: Vec<CreateSelectMenuOption> = tracks
                        .iter()
                        .take(25)
                        .map(|t| {
                            CreateSelectMenuOption::new(
                                format!("{}. {}", t.position, truncate(&t.title, 45)),
                                t.position.to_string(),
                            )
                            .description(format!(
                                "{} ({})",
                                truncate(
                                    if t.uploader.is_empty() {
                                        "Unknown"
                                    } else {
                                        &t.uploader
                                    },
                                    30
                                ),
                                format_duration(t.duration)
                            ))
                        })
                        .collect();
                    let encoded = url::form_urlencoded::byte_serialize(selected.as_bytes())
                        .collect::<String>();
                    let menu = CreateSelectMenu::new(
                        format!("playlist:select_remove_track:{encoded}"),
                        CreateSelectMenuKind::String { options: opts },
                    )
                    .placeholder("Pilih lagu yang ingin dihapus...");
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::UpdateMessage(
                                CreateInteractionResponseMessage::new()
                                    .content(format!(
                                        "Pilih lagu dari **{selected}** yang ingin dihapus:"
                                    ))
                                    .components(vec![CreateActionRow::SelectMenu(menu)]),
                            ),
                        )
                        .await;
                }
                _ => {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::UpdateMessage(
                                CreateInteractionResponseMessage::new()
                                    .content(format!("Playlist **{selected}** masih kosong."))
                                    .components(vec![]),
                            ),
                        )
                        .await;
                }
            }
        }
        other if other.starts_with("playlist:select_remove_track:") => {
            let encoded = other.trim_start_matches("playlist:select_remove_track:");
            let playlist_name: String = url::form_urlencoded::parse(encoded.as_bytes())
                .map(|(k, _)| k.into_owned())
                .next()
                .unwrap_or_else(|| encoded.to_string());
            let position: i64 = selected.parse().unwrap_or(0);
            match state
                .playlists
                .remove_track(&g_str, &u_str, &playlist_name, position)
            {
                Ok(res) => {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::UpdateMessage(
                                CreateInteractionResponseMessage::new()
                                    .content(format!(
                                        "✅ Lagu **{}** dihapus dari playlist **{playlist_name}**. Sisa: {} lagu.",
                                        truncate(&res.removed_title, 80),
                                        res.remaining_count
                                    ))
                                    .components(vec![]),
                            ),
                        )
                        .await;
                }
                Err(e) => {
                    let _ = comp
                        .create_response(
                            &ctx.http,
                            CreateInteractionResponse::UpdateMessage(
                                CreateInteractionResponseMessage::new()
                                    .content(format!("❌ {e}"))
                                    .components(vec![]),
                            ),
                        )
                        .await;
                }
            }
        }
        _ => {}
    }
}

#[async_trait]
impl EventHandler for BotHandler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        self.state.ready_logged.store(true, Ordering::SeqCst);
        let _ = tokio::fs::write(HEALTH_FILE_PATH, now_unix_ms().to_string()).await;

        let cmds = build_commands();
        let reg_res = match self.state.config.dev_guild_id {
            Some(gid) => GuildId::new(gid).set_commands(&ctx.http, cmds).await,
            None => Command::set_global_commands(&ctx.http, cmds).await,
        };
        if let Err(err) = reg_res {
            tracing::error!("[discord] command registration failed: {err}");
        }

        tracing::info!("Omnia Music is online as {}", ready.user.name);
        let ytdlp_warmup = Arc::clone(&self.state.ytdlp);
        tokio::spawn(async move {
            ytdlp_warmup.warm_up_client().await;
        });
        if self
            .state
            .network_outage_detected
            .swap(false, Ordering::SeqCst)
        {
            for p in self.state.players().all_players() {
                tokio::spawn(async move {
                    p.notify_network_restored().await;
                });
            }
        }
        for p in self.state.players().all_players() {
            tokio::spawn(async move {
                p.refresh_empty_channel_timeout().await;
            });
        }
    }

    async fn resume(&self, _ctx: Context, _event: ResumedEvent) {
        for p in self.state.players().all_players() {
            tokio::spawn(async move {
                p.refresh_empty_channel_timeout().await;
            });
        }
    }

    async fn guild_create(&self, _ctx: Context, guild: Guild, _is_new: Option<bool>) {
        if let Some(player) = self.state.players().get_if_exists(guild.id) {
            tokio::spawn(async move {
                player.refresh_empty_channel_timeout().await;
            });
        }
    }

    async fn shard_stage_update(&self, _ctx: Context, event: ShardStageUpdateEvent) {
        let new_stage = format!("{:?}", event.new);
        if new_stage.contains("Disconnected") || new_stage.contains("Connecting") {
            self.state
                .network_outage_detected
                .store(true, Ordering::SeqCst);
        } else if new_stage.contains("Connected")
            && self
                .state
                .network_outage_detected
                .swap(false, Ordering::SeqCst)
        {
            for p in self.state.players().all_players() {
                tokio::spawn(async move {
                    p.notify_network_restored().await;
                });
            }
        }
    }

    async fn voice_state_update(
        &self,
        ctx: Context,
        old: Option<VoiceState>,
        new: VoiceState,
    ) {
        let Some(guild_id) = new.guild_id.or_else(|| old.as_ref().and_then(|o| o.guild_id))
        else {
            return;
        };
        let Some(player) = self.state.players().get_if_exists(guild_id) else {
            return;
        };
        let bot_id = {
            let cached = ctx.cache.current_user().id;
            if cached.get() != 0 {
                cached
            } else {
                UserId::new(self.state.config.client_id)
            }
        };
        if new.user_id == bot_id {
            player.on_bot_voice_state_update(new.channel_id).await;
            return;
        }
        player.refresh_empty_channel_timeout().await;
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        match interaction {
            Interaction::Autocomplete(cmd) => handle_autocomplete(&ctx, &self.state, &cmd).await,
            Interaction::Command(cmd) => handle_slash_command(&ctx, &self.state, &cmd).await,
            Interaction::Component(comp) => match comp.data.kind {
                ComponentInteractionDataKind::Button => {
                    handle_button(&ctx, &self.state, &comp).await
                }
                ComponentInteractionDataKind::StringSelect { .. } => {
                    handle_select_menu(&ctx, &self.state, &comp).await
                }
                _ => {}
            },
            Interaction::Modal(modal) => handle_modal(&ctx, &self.state, &modal).await,
            _ => {}
        }
    }
}

async fn start_with_retry(mut client: Client, shard_manager: Arc<ShardManager>) {
    let mut attempt: u32 = 0;
    loop {
        match client.start().await {
            Ok(()) => break,
            Err(err) => {
                attempt += 1;
                let shift = attempt.saturating_sub(1).min(5);
                let delay_ms =
                    (LOGIN_RETRY_BASE_DELAY_MS * (1u64 << shift)).min(LOGIN_RETRY_MAX_DELAY_MS);
                tracing::error!("[discord] login/gateway failed (attempt {attempt}): {err}");
                shard_manager.shutdown_all().await;
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
        }
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = Config::from_env();
    if let Err(err) = config.validate() {
        eprintln!("{err}");
        std::process::exit(1);
    }

    let http_client = HttpClient::new();
    let ytdlp = Arc::new(YTDlpService::new(config.clone(), http_client.clone()));
    let audio_cache = Arc::new(AudioCacheService::new(
        config.audio_cache_dir.clone(),
        config.audio_cache_index_file.clone(),
        config.audio_cache_max_tracks,
        config.audio_cache_max_size_bytes,
    ));
    let playlists = Arc::new(
        PlaylistService::new(
            &config.playlist_db_path,
            config.max_user_playlists,
            config.max_user_playlist_tracks,
        )
        .expect("Failed to initialize SQLite PlaylistService"),
    );
    let lyrics = Arc::new(LyricsService::new(http_client, config.lrclib_base_url.clone()));

    let sb_cfg = SongbirdConfig::default()
        .driver_timeout(Some(Duration::from_secs(25).into()))
        .gateway_timeout(Some(Duration::from_secs(25).into()));
    let songbird = Songbird::serenity_from_config(sb_cfg);

    let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_VOICE_STATES;
    let bot_state = Arc::new(BotState {
        config: config.clone(),
        ytdlp: Arc::clone(&ytdlp),
        audio_cache: Arc::clone(&audio_cache),
        playlists: Arc::clone(&playlists),
        players: OnceLock::new(),
        cache_list_sessions: Mutex::new(HashMap::new()),
        ready_logged: AtomicBool::new(false),
        network_outage_detected: AtomicBool::new(false),
    });

    let client = Client::builder(&config.discord_token, intents)
        .event_handler(BotHandler {
            state: Arc::clone(&bot_state),
        })
        .register_songbird_with(Arc::clone(&songbird))
        .await
        .expect("Failed to create Discord client");

    let players = Arc::new(PlayerManager::new(PlayerDeps {
        config: config.clone(),
        http: Arc::clone(&client.http),
        cache: Arc::clone(&client.cache),
        songbird,
        ytdlp,
        lyrics,
        audio_cache: Arc::clone(&audio_cache),
        playlists,
    }));
    let _ = bot_state.players.set(players);

    // Health heartbeat every 30s matching Dockerfile HEALTHCHECK
    let hb_state = Arc::clone(&bot_state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        loop {
            interval.tick().await;
            if hb_state.ready_logged.load(Ordering::SeqCst) {
                let _ = tokio::fs::write(HEALTH_FILE_PATH, now_unix_ms().to_string()).await;
            }
        }
    });

    let shard_manager = Arc::clone(&client.shard_manager);
    let shutdown_cache = Arc::clone(&audio_cache);
    let shutdown_shards = Arc::clone(&shard_manager);
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("SIGTERM handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;

        tracing::info!("Shutdown signal received, flushing cache index...");
        shutdown_cache.flush_pending_persist().await;
        shutdown_shards.shutdown_all().await;
        std::process::exit(0);
    });

    start_with_retry(client, shard_manager).await;
}
