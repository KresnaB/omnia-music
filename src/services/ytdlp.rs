use crate::config::Config;
use crate::services::external_links::{
    ExternalResolveResult, is_external_music_url, resolve_external_music_url,
};
use crate::services::youtube_errors::{
    YoutubeError, YoutubeErrorKind, create_youtube_error,
};
use crate::services::ytdlp_worker::{WorkerRequest, YtDlpWorkerPool};
use crate::utils::format::{now_unix_ms, truncate};
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, UNIX_EPOCH};
use tokio::process::Command;
use url::Url;

const STREAM_URL_MAX_AGE_MS: u64 = 30 * 60 * 1000;
const RESOLVE_CACHE_TTL_MS: u64 = 15 * 60 * 1000;
const RESOLVE_CACHE_MAX_ITEMS: usize = 200;
const HYDRATE_CACHE_MAX_ITEMS: usize = 200;
const PREFERRED_CLIENT_TTL_MS: u64 = 2 * 60 * 60 * 1000;

static YT_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_-]{11}$").unwrap());
static POT_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)base_url=([^;\s]+)").unwrap());
static TOPIC_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\s-\stopic$").unwrap());
static VEVO_OFFICIAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)vevo$|official$").unwrap());
static OFFICIAL_AUDIO_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)official audio").unwrap());
static LYRICS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(lyrics?|lirik|lyric video)\b").unwrap());
static ALT_VER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(nightcore|slowed|reverb|karaoke|instrumental|cover|remix|8d)\b").unwrap()
});
static ALT_AUDIO_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(nightcore|slowed|reverb|karaoke|instrumental|cover|8d audio)\b").unwrap()
});
static RETRYABLE_CLIENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)requested format is not available|no video formats found|no playable track found|empty track metadata|empty payload")
        .unwrap()
});

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Requester {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub url: Option<String>,
    pub webpage_url: Option<String>,
    pub stream_url: Option<String>,
    pub local_path: Option<PathBuf>,
    pub duration: u64,
    pub uploader: String,
    pub thumbnail: Option<String>,
    pub source: String,
    pub search_query: Option<String>,
    pub prepared_at: Option<u64>,
    pub seek_seconds: u64,
    pub http_headers: Option<HashMap<String, String>>,
    pub metadata_pending: bool,
    pub canonical_key: Option<String>,
    pub requester: Option<Requester>,
    pub added_at: u64,
    pub original_query: Option<String>,
    pub request_started_at: u64,
    pub offline_mode_track: bool,
    pub failover_from_youtube: bool,
    pub cache_status: Option<String>,
    pub cache_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveKind {
    Single,
    Playlist,
}

#[derive(Debug, Clone)]
pub struct ResolveResult {
    pub kind: ResolveKind,
    pub playlist_title: Option<String>,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone)]
pub struct LastYtDlpStatus {
    pub ok: bool,
    pub at: u64,
    pub client: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CookiesHealth {
    pub configured: bool,
    pub ok: bool,
    pub updated_at: Option<u64>,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct PotHealth {
    pub configured: bool,
    pub ok: bool,
    pub url: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct HealthReport {
    pub cookies: CookiesHealth,
    pub pot: PotHealth,
    pub last_status: Option<LastYtDlpStatus>,
}

struct CachedResolve {
    data: ResolveResult,
    expires: u64,
}

struct ResolveCache {
    order: VecDeque<String>,
    map: HashMap<String, CachedResolve>,
}

impl ResolveCache {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            map: HashMap::new(),
        }
    }

    fn get(&mut self, key: &str) -> Option<ResolveResult> {
        let now = now_unix_ms();
        let entry = self.map.get(key)?;
        if now > entry.expires {
            self.map.remove(key);
            return None;
        }
        Some(entry.data.clone())
    }

    fn set(&mut self, key: String, data: ResolveResult) {
        if self.map.len() >= RESOLVE_CACHE_MAX_ITEMS
            && let Some(oldest) = self.order.pop_front()
        {
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(
            key,
            CachedResolve {
                data,
                expires: now_unix_ms() + RESOLVE_CACHE_TTL_MS,
            },
        );
    }
}

struct PreferredClient {
    args: Option<String>,
    expires_at: u64,
}

#[derive(Debug, Clone)]
struct CachedHydrate {
    id: String,
    title: String,
    url: Option<String>,
    webpage_url: Option<String>,
    stream_url: String,
    http_headers: Option<HashMap<String, String>>,
    duration: u64,
    uploader: String,
    thumbnail: Option<String>,
    source: String,
    prepared_at: u64,
    expires: u64,
}

struct HydrateCache {
    order: VecDeque<String>,
    map: HashMap<String, CachedHydrate>,
}

impl HydrateCache {
    fn new() -> Self {
        Self {
            order: VecDeque::new(),
            map: HashMap::new(),
        }
    }

    fn get(&mut self, video_id: &str) -> Option<CachedHydrate> {
        let now = now_unix_ms();
        let entry = self.map.get(video_id)?;
        if now > entry.expires {
            self.map.remove(video_id);
            return None;
        }
        Some(entry.clone())
    }

    fn set(&mut self, video_id: String, entry: CachedHydrate) {
        if !self.map.contains_key(&video_id) {
            if self.map.len() >= HYDRATE_CACHE_MAX_ITEMS
                && let Some(oldest) = self.order.pop_front()
            {
                self.map.remove(&oldest);
            }
            self.order.push_back(video_id.clone());
        }
        self.map.insert(video_id, entry);
    }

    fn remove(&mut self, video_id: &str) {
        self.map.remove(video_id);
    }
}

pub struct YTDlpService {
    config: Config,
    http: Client,
    cache: Mutex<ResolveCache>,
    hydrate_cache: Mutex<HydrateCache>,
    last_status: Mutex<Option<LastYtDlpStatus>>,
    preferred_client: Mutex<Option<PreferredClient>>,
    worker_pool: YtDlpWorkerPool,
}

pub fn is_http_url(input: &str) -> bool {
    let lower = input.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn normalize_query(input: &str) -> String {
    let value = input.trim();
    if !is_http_url(value) {
        return value.to_string();
    }
    if let Ok(mut parsed) = Url::parse(value) {
        if parsed.host_str() == Some("music.youtube.com") {
            let _ = parsed.set_host(Some("www.youtube.com"));
        }
        return parsed.to_string();
    }
    value.to_string()
}

fn is_playlist_like(query: &str, payload: &Value) -> bool {
    if payload["entries"]
        .as_array()
        .is_some_and(|arr| arr.len() > 1)
    {
        return true;
    }
    query.contains("?list=") || query.contains("&list=") || query.contains("/playlist?")
}

pub fn build_youtube_client_candidates(primary_args: &str) -> Vec<Option<String>> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    // Default client (None) uses cookies + bgutil-pot and yields direct streamable Opus (itag 251).
    let raw: [Option<&str>; 4] = [
        None,
        Some("youtube:player_client=tv"),
        (!primary_args.is_empty()).then_some(primary_args),
        Some("youtube:player_client=android"),
    ];
    for item in raw {
        let key = item.unwrap_or("__default__").to_string();
        if seen.insert(key) {
            candidates.push(item.map(str::to_string));
        }
    }
    candidates
}

pub fn parse_duration_text(text: &str) -> u64 {
    let parts: Vec<u64> = text
        .trim()
        .split(':')
        .filter_map(|p| p.trim().parse::<u64>().ok())
        .collect();
    match parts.as_slice() {
        [s] => *s,
        [m, s] => m * 60 + s,
        [h, m, s] => h * 3600 + m * 60 + s,
        _ => 0,
    }
}

pub fn parse_innertube_search_entries(body: &Value) -> Vec<Value> {
    let Some(sections) = body["contents"]["twoColumnSearchResultsRenderer"]["primaryContents"]
        ["sectionListRenderer"]["contents"]
        .as_array()
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for sec in sections {
        let Some(items) = sec["itemSectionRenderer"]["contents"].as_array() else {
            continue;
        };
        for item in items {
            let vr = &item["videoRenderer"];
            let Some(id) = vr["videoId"].as_str() else {
                continue;
            };
            let title: String = vr["title"]["runs"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x["text"].as_str())
                        .collect::<String>()
                })
                .unwrap_or_default();
            if title.is_empty() {
                continue;
            }
            let uploader: String = vr["ownerText"]["runs"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x["text"].as_str())
                        .collect::<String>()
                })
                .unwrap_or_default();
            let duration = vr["lengthText"]["simpleText"]
                .as_str()
                .map(parse_duration_text)
                .unwrap_or(0);
            let thumbnail = vr["thumbnail"]["thumbnails"]
                .as_array()
                .and_then(|arr| arr.last())
                .and_then(|t| t["url"].as_str());

            out.push(serde_json::json!({
                "id": id,
                "title": title,
                "uploader": uploader,
                "channel": uploader,
                "duration": duration,
                "thumbnail": thumbnail,
                "extractor_key": "Youtube",
                "webpage_url": format!("https://www.youtube.com/watch?v={id}")
            }));
            if out.len() >= 5 {
                return out;
            }
        }
    }
    out
}

async fn innertube_search(http: &Client, query: &str) -> Result<Vec<Value>, String> {
    let payload = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20250101.00.00"
            }
        },
        "query": query
    });
    let res = http
        .post("https://www.youtube.com/youtubei/v1/search")
        .header("Content-Type", "application/json")
        .json(&payload)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| format!("InnerTube search request failed: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("InnerTube returned HTTP {}", res.status().as_u16()));
    }
    let body: Value = res
        .json()
        .await
        .map_err(|e| format!("InnerTube invalid JSON: {e}"))?;
    Ok(parse_innertube_search_entries(&body))
}

fn runs_text(val: &Value) -> String {
    if let Some(s) = val["simpleText"].as_str() {
        return s.to_string();
    }
    val["runs"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x["text"].as_str())
                .collect::<String>()
        })
        .unwrap_or_default()
}

pub fn parse_innertube_next_entries(body: &Value) -> Vec<Value> {
    let Some(items) = body["contents"]["twoColumnWatchNextResults"]["playlist"]["playlist"]
        ["contents"]
        .as_array()
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let vr = &item["playlistPanelVideoRenderer"];
        let Some(id) = vr["videoId"].as_str() else {
            continue;
        };
        let title = runs_text(&vr["title"]);
        if title.is_empty() {
            continue;
        }
        let uploader = {
            let lb = runs_text(&vr["longBylineText"]);
            if lb.is_empty() {
                runs_text(&vr["shortBylineText"])
            } else {
                lb
            }
        };
        let duration = vr["lengthText"]["simpleText"]
            .as_str()
            .map(parse_duration_text)
            .unwrap_or(0);
        let thumbnail = vr["thumbnail"]["thumbnails"]
            .as_array()
            .and_then(|arr| arr.last())
            .and_then(|t| t["url"].as_str());

        out.push(serde_json::json!({
            "id": id,
            "title": title,
            "uploader": uploader,
            "channel": uploader,
            "duration": duration,
            "thumbnail": thumbnail,
            "extractor_key": "Youtube",
            "webpage_url": format!("https://www.youtube.com/watch?v={id}")
        }));
        if out.len() >= 15 {
            return out;
        }
    }
    out
}

async fn innertube_next(
    http: &Client,
    video_id: &str,
    playlist_id: &str,
) -> Result<Vec<Value>, String> {
    let payload = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20250101.00.00"
            }
        },
        "videoId": video_id,
        "playlistId": playlist_id
    });
    let res = http
        .post("https://www.youtube.com/youtubei/v1/next")
        .header("Content-Type", "application/json")
        .json(&payload)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| format!("InnerTube next request failed: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("InnerTube next returned HTTP {}", res.status().as_u16()));
    }
    let body: Value = res
        .json()
        .await
        .map_err(|e| format!("InnerTube next invalid JSON: {e}"))?;
    Ok(parse_innertube_next_entries(&body))
}

fn extract_youtube_mix_params(url_str: &str) -> Option<(String, String)> {
    let parsed = Url::parse(url_str).ok()?;
    let mut vid = None;
    let mut list = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "v" if !v.is_empty() => vid = Some(v.into_owned()),
            "list" if !v.is_empty() => list = Some(v.into_owned()),
            _ => {}
        }
    }
    Some((vid?, list?))
}

pub fn extract_youtube_video_id(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if YT_ID_RE.is_match(trimmed) {
        return Some(trimmed.to_string());
    }
    let parsed = Url::parse(trimmed).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "youtu.be" || host.ends_with(".youtu.be") {
        let seg = parsed.path_segments()?.next()?;
        if YT_ID_RE.is_match(seg) {
            return Some(seg.to_string());
        }
        return None;
    }
    if host.contains("youtube.com") || host.contains("youtube-nocookie.com") {
        for (k, v) in parsed.query_pairs() {
            if k == "v" && YT_ID_RE.is_match(&v) {
                return Some(v.into_owned());
            }
        }
        let segs: Vec<&str> = parsed.path_segments()?.collect();
        if segs.len() >= 2
            && matches!(segs[0], "shorts" | "embed" | "live" | "v")
            && YT_ID_RE.is_match(segs[1])
        {
            return Some(segs[1].to_string());
        }
    }
    None
}

pub fn is_retryable_youtube_client_error(err: &YoutubeError) -> bool {
    if err.kind == YoutubeErrorKind::ServiceUnavailable {
        return true;
    }
    let combined = format!("{} {} {}", err.message, err.stdout, err.stderr);
    RETRYABLE_CLIENT_RE.is_match(&combined)
}

pub fn select_best_search_entry<'a>(entries: &[&'a Value], query: &str) -> Option<&'a Value> {
    if entries.is_empty() {
        return None;
    }
    if entries.len() == 1 {
        return Some(entries[0]);
    }

    let q_lower = query.to_lowercase();
    let query_tokens: Vec<String> = q_lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= 3)
        .map(str::to_string)
        .collect();
    let wants_lyrics = LYRICS_RE.is_match(&q_lower);
    let wants_alt = ALT_VER_RE.is_match(&q_lower);

    let mut best_entry = entries[0];
    let mut best_score = i64::MIN;

    for (i, entry) in entries.iter().enumerate() {
        let title = entry["title"].as_str().unwrap_or("").to_lowercase();
        let channel = entry["channel"]
            .as_str()
            .or_else(|| entry["uploader"].as_str())
            .unwrap_or("")
            .to_lowercase();

        let mut score: i64 = -(i as i64) * 2;
        if TOPIC_RE.is_match(&channel) {
            score += 40;
        }
        if !channel.is_empty() && query_tokens.iter().any(|tok| channel.contains(tok.as_str())) {
            score += 35;
        }
        if VEVO_OFFICIAL_RE.is_match(&channel) {
            score += 10;
        }
        if OFFICIAL_AUDIO_RE.is_match(&title) {
            score += 15;
        }
        if LYRICS_RE.is_match(&title) {
            score += if wants_lyrics { 40 } else { -30 };
        }
        if !wants_alt && ALT_AUDIO_RE.is_match(&title) {
            score -= 20;
        }

        if score > best_score {
            best_score = score;
            best_entry = entry;
        }
    }

    Some(best_entry)
}

fn unwrap_single_entry(entry: &Value) -> &Value {
    if entry["_type"].as_str() == Some("playlist")
        && let Some(arr) = entry["entries"].as_array()
        && arr.len() == 1
    {
        return &arr[0];
    }
    entry
}

fn select_best_audio_source(entry: &Value) -> Option<String> {
    let source = unwrap_single_entry(entry);
    if !source.is_object() {
        return None;
    }
    let kind = source["_type"].as_str().unwrap_or("");
    if kind == "url" || kind == "url_transparent" {
        return None;
    }

    if let Some(reqs) = source["requested_downloads"].as_array() {
        for f in reqs {
            if let Some(u) = f["url"].as_str()
                && is_http_url(u)
            {
                return Some(u.to_string());
            }
        }
    }

    if let Some(formats) = source["formats"].as_array()
        && !formats.is_empty()
    {
        let mut audio_only: Vec<(&str, bool, f64)> = formats
            .iter()
            .filter_map(|f| {
                if f["vcodec"].as_str() != Some("none") {
                    return None;
                }
                let acodec = f["acodec"].as_str()?;
                if acodec.is_empty() || acodec == "none" {
                    return None;
                }
                let u = f["url"].as_str()?;
                if !is_http_url(u) {
                    return None;
                }
                let br = f["abr"]
                    .as_f64()
                    .or_else(|| f["tbr"].as_f64())
                    .unwrap_or(0.0);
                let is_opus = acodec.to_ascii_lowercase().contains("opus");
                Some((u, is_opus, br))
            })
            .collect();
        if !audio_only.is_empty() {
            audio_only.sort_by(|a, b| {
                let a_opus_hi = a.1 && a.2 >= 96.0;
                let b_opus_hi = b.1 && b.2 >= 96.0;
                b_opus_hi
                    .cmp(&a_opus_hi)
                    .then_with(|| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
            });
            return Some(audio_only[0].0.to_string());
        }

        if let Some(last_http) = formats
            .iter()
            .filter(|f| {
                f["acodec"]
                    .as_str()
                    .is_some_and(|c| !c.is_empty() && c != "none")
            })
            .filter_map(|f| f["url"].as_str().filter(|u| is_http_url(u)))
            .last()
        {
            return Some(last_http.to_string());
        }
    }

    if let Some(u) = source["url"].as_str()
        && is_http_url(u)
    {
        if u.contains("googlevideo.com") {
            return Some(u.to_string());
        }
        if source["webpage_url"].as_str() != Some(u) && !u.contains("youtube.com/watch") {
            return Some(u.to_string());
        }
    }

    None
}

fn extract_http_headers(entry: &Value) -> Option<HashMap<String, String>> {
    let source = unwrap_single_entry(entry);
    let mut candidates: Vec<&Value> = Vec::new();
    if let Some(reqs) = source["requested_downloads"].as_array() {
        candidates.extend(reqs.iter());
    }
    if let Some(formats) = source["formats"].as_array() {
        let mut audio: Vec<(&Value, bool, f64)> = formats
            .iter()
            .filter_map(|f| {
                if f["vcodec"].as_str() != Some("none") {
                    return None;
                }
                let acodec = f["acodec"].as_str()?;
                if acodec.is_empty() || acodec == "none" {
                    return None;
                }
                let u = f["url"].as_str()?;
                if !is_http_url(u) {
                    return None;
                }
                let br = f["abr"]
                    .as_f64()
                    .or_else(|| f["tbr"].as_f64())
                    .unwrap_or(0.0);
                let is_opus = acodec.to_ascii_lowercase().contains("opus");
                Some((f, is_opus, br))
            })
            .collect();
        audio.sort_by(|a, b| {
            let a_opus_hi = a.1 && a.2 >= 96.0;
            let b_opus_hi = b.1 && b.2 >= 96.0;
            b_opus_hi
                .cmp(&a_opus_hi)
                .then_with(|| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
        });
        candidates.extend(audio.into_iter().map(|x| x.0));
    }
    candidates.push(source);

    for cand in candidates {
        if let Some(obj) = cand["http_headers"].as_object() {
            let mut map = HashMap::new();
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    map.insert(k.clone(), s.to_string());
                }
            }
            if !map.is_empty() {
                return Some(map);
            }
        }
    }
    None
}

fn build_canonical_webpage_url(entry: &Value, fallback_query: &str) -> String {
    let source = unwrap_single_entry(entry);
    for key in ["webpage_url", "original_url", "url"] {
        if let Some(cand) = source[key].as_str()
            && is_http_url(cand)
        {
            if let Ok(mut u) = Url::parse(cand) {
                if u.host_str() == Some("music.youtube.com") {
                    let _ = u.set_host(Some("www.youtube.com"));
                }
                return u.to_string();
            }
            return cand.to_string();
        }
    }
    if is_http_url(fallback_query) {
        return fallback_query.to_string();
    }

    let extractor = source["extractor_key"]
        .as_str()
        .or_else(|| source["ie_key"].as_str())
        .unwrap_or("")
        .to_lowercase();
    if let Some(id) = source["id"].as_str()
        && (extractor.contains("youtube") || YT_ID_RE.is_match(id))
    {
        return format!("https://www.youtube.com/watch?v={id}");
    }
    fallback_query.to_string()
}

pub fn normalize_entry(entry: &Value, fallback_query: &str) -> Result<Track, String> {
    let source = unwrap_single_entry(entry);
    if !source.is_object() {
        return Err("yt-dlp returned empty track metadata".into());
    }
    let webpage_url = build_canonical_webpage_url(source, fallback_query);
    let stream_url = select_best_audio_source(source);
    let duration = source["duration"]
        .as_f64()
        .map(|d| d.max(0.0).floor() as u64)
        .unwrap_or(0);
    let uploader = source["uploader"]
        .as_str()
        .or_else(|| source["channel"].as_str())
        .or_else(|| source["artist"].as_str())
        .unwrap_or("Unknown")
        .to_string();
    let thumbnail = source["thumbnail"].as_str().map(str::to_string);
    let id = source["id"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| webpage_url.clone());
    let title = source["title"]
        .as_str()
        .or_else(|| source["fulltitle"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if fallback_query.is_empty() {
                "Unknown title".to_string()
            } else {
                fallback_query.to_string()
            }
        });
    let src_name = source["extractor_key"]
        .as_str()
        .or_else(|| source["ie_key"].as_str())
        .unwrap_or("youtube")
        .to_lowercase();
    let metadata_pending = stream_url.is_none()
        || duration == 0
        || thumbnail.is_none()
        || uploader == "Unknown";

    Ok(Track {
        id,
        title,
        url: (!webpage_url.is_empty()).then_some(webpage_url.clone()),
        webpage_url: (!webpage_url.is_empty()).then_some(webpage_url),
        prepared_at: stream_url.as_ref().map(|_| now_unix_ms()),
        stream_url,
        local_path: None,
        duration,
        uploader,
        thumbnail,
        source: src_name,
        search_query: (!fallback_query.is_empty()).then_some(fallback_query.to_string()),
        seek_seconds: 0,
        http_headers: extract_http_headers(source),
        metadata_pending,
        canonical_key: None,
        requester: None,
        added_at: now_unix_ms(),
        original_query: None,
        request_started_at: now_unix_ms(),
        offline_mode_track: false,
        failover_from_youtube: false,
        cache_status: None,
        cache_error: None,
    })
}

fn parse_json_blob(output: &str) -> Result<Value, String> {
    for line in output.lines().rev() {
        let trimmed = line.trim();
        if (trimmed.starts_with('{') && trimmed.ends_with('}'))
            || (trimmed.starts_with('[') && trimmed.ends_with(']'))
        {
            if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                return Ok(val);
            }
        }
    }
    serde_json::from_str::<Value>(output).map_err(|e| format!("Invalid JSON from yt-dlp: {e}"))
}

impl YTDlpService {
    pub fn new(config: Config, http: Client) -> Self {
        let worker_pool = YtDlpWorkerPool::new(&config.yt_dlp_path);
        Self {
            config,
            http,
            cache: Mutex::new(ResolveCache::new()),
            hydrate_cache: Mutex::new(HydrateCache::new()),
            last_status: Mutex::new(None),
            preferred_client: Mutex::new(None),
            worker_pool,
        }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn http_client(&self) -> &Client {
        &self.http
    }

    fn cache_hydrated_track(&self, track: &Track) {
        let Some(ref stream_url) = track.stream_url else {
            return;
        };
        let Some(vid) = extract_youtube_video_id(&track.id).or_else(|| {
            track
                .webpage_url
                .as_deref()
                .or(track.url.as_deref())
                .and_then(extract_youtube_video_id)
        }) else {
            return;
        };
        let now = now_unix_ms();
        let prepared_at = track.prepared_at.unwrap_or(now);
        let entry = CachedHydrate {
            id: track.id.clone(),
            title: track.title.clone(),
            url: track.url.clone(),
            webpage_url: track.webpage_url.clone(),
            stream_url: stream_url.clone(),
            http_headers: track.http_headers.clone(),
            duration: track.duration,
            uploader: track.uploader.clone(),
            thumbnail: track.thumbnail.clone(),
            source: track.source.clone(),
            prepared_at,
            expires: prepared_at + STREAM_URL_MAX_AGE_MS,
        };
        if let Ok(mut guard) = self.hydrate_cache.lock() {
            guard.set(vid, entry);
        }
    }

    pub fn invalidate_hydrate_cache(&self, track: &Track) {
        let vid = extract_youtube_video_id(&track.id).or_else(|| {
            track
                .webpage_url
                .as_deref()
                .or(track.url.as_deref())
                .and_then(extract_youtube_video_id)
        });
        if let Some(vid) = vid
            && let Ok(mut guard) = self.hydrate_cache.lock()
        {
            guard.remove(&vid);
        }
    }

    fn apply_hydrate_cache(&self, track: &mut Track) -> bool {
        let Some(vid) = extract_youtube_video_id(&track.id).or_else(|| {
            track
                .webpage_url
                .as_deref()
                .or(track.url.as_deref())
                .and_then(extract_youtube_video_id)
        }) else {
            return false;
        };
        let cached = self.hydrate_cache.lock().ok().and_then(|mut g| g.get(&vid));
        let Some(c) = cached else {
            return false;
        };
        track.id = c.id;
        if track.title.is_empty() || track.title == "Unknown title" || track.metadata_pending {
            track.title = c.title;
        }
        track.url = c.url;
        track.webpage_url = c.webpage_url;
        track.stream_url = Some(c.stream_url);
        track.http_headers = c.http_headers;
        track.prepared_at = Some(c.prepared_at);
        if track.duration == 0 {
            track.duration = c.duration;
        }
        if track.uploader.is_empty() || track.uploader == "Unknown" {
            track.uploader = c.uploader;
        }
        if track.thumbnail.is_none() {
            track.thumbnail = c.thumbnail;
        }
        track.source = c.source;
        track.metadata_pending = false;
        true
    }

    pub fn preferred_client(&self) -> Option<Option<String>> {
        let mut guard = self.preferred_client.lock().ok()?;
        let pref = guard.as_ref()?;
        if now_unix_ms() > pref.expires_at {
            *guard = None;
            return None;
        }
        Some(pref.args.clone())
    }

    pub fn set_preferred_client(&self, args: Option<String>) {
        if let Ok(mut guard) = self.preferred_client.lock() {
            *guard = Some(PreferredClient {
                args,
                expires_at: now_unix_ms() + PREFERRED_CLIENT_TTL_MS,
            });
        }
    }

    pub async fn warm_up_client(&self) {
        self.worker_pool.warm_idle(2).await;

        if self.preferred_client().is_some() {
            return;
        }
        let candidates = build_youtube_client_candidates(&self.config.yt_dlp_youtube_args);
        for (idx, client_args) in candidates.iter().enumerate() {
            let res = self
                .extract_json(
                    "warmup",
                    "https://www.youtube.com/watch?v=jNQXAC9IVRw",
                    false,
                    0,
                    true,
                    client_args.as_deref(),
                )
                .await;
            if res.is_ok() {
                if idx > 0 || client_args.as_deref() != Some(self.config.yt_dlp_youtube_args.as_str()) {
                    self.set_preferred_client(client_args.clone());
                }
                tracing::info!(
                    "[YTDLP:warmup] Warmed up preferred client: {:?}",
                    client_args.as_deref().unwrap_or("default")
                );
                return;
            }
        }
    }

    fn build_ordered_candidates(&self) -> Vec<Option<String>> {
        let base = build_youtube_client_candidates(&self.config.yt_dlp_youtube_args);
        let Some(pref) = self.preferred_client() else {
            return base;
        };
        let mut ordered = Vec::with_capacity(base.len());
        ordered.push(pref.clone());
        for c in base {
            if c != pref {
                ordered.push(c);
            }
        }
        ordered
    }

    fn record_status(&self, ok: bool, client: Option<&str>, error: Option<&YoutubeError>) {
        if let Ok(mut guard) = self.last_status.lock() {
            *guard = Some(LastYtDlpStatus {
                ok,
                at: now_unix_ms(),
                client: client.unwrap_or("default").to_string(),
                error: error.map(|e| truncate(&e.message, 120)),
            });
        }
    }

    fn build_base_args(&self, youtube_args_override: Option<&str>) -> Vec<String> {
        let mut args = vec![
            "--default-search".into(),
            self.config.default_search_platform.clone(),
            "--no-warnings".into(),
            "--skip-download".into(),
            "--socket-timeout".into(),
            "15".into(),
        ];
        if let Some(yt) = youtube_args_override
            && !yt.is_empty()
        {
            args.push("--extractor-args".into());
            args.push(yt.to_string());
        }
        if !self.config.yt_dlp_pot_provider_args.is_empty() {
            args.push("--extractor-args".into());
            args.push(self.config.yt_dlp_pot_provider_args.clone());
        }
        if !self.config.yt_dlp_cookies_file.is_empty() {
            args.push("--cookies".into());
            args.push(self.config.yt_dlp_cookies_file.clone());
        }
        args
    }

    async fn extract_json(
        &self,
        operation: &str,
        target: &str,
        flat: bool,
        playlist_end: usize,
        no_playlist: bool,
        youtube_args: Option<&str>,
    ) -> Result<(String, String, Value), YoutubeError> {
        let req = WorkerRequest {
            target: target.to_string(),
            flat,
            playlist_end,
            no_playlist,
            youtube_args: youtube_args.map(str::to_string),
            pot_args: (!self.config.yt_dlp_pot_provider_args.is_empty())
                .then(|| self.config.yt_dlp_pot_provider_args.clone()),
            cookies: (!self.config.yt_dlp_cookies_file.is_empty())
                .then(|| self.config.yt_dlp_cookies_file.clone()),
            default_search: self.config.default_search_platform.clone(),
        };

        match self.worker_pool.extract(&req).await {
            Ok(payload) => return Ok((String::new(), String::new(), payload)),
            Err((err, stderr, infra_broken)) => {
                if !infra_broken {
                    return Err(create_youtube_error(operation, "", &stderr, &err));
                }
                tracing::debug!("[YTDLP:{operation}] Worker fallback to CLI: {err}");
            }
        }

        let mut args = self.build_base_args(youtube_args);
        args.push("--dump-single-json".into());
        if playlist_end > 0 {
            args.push("--playlist-end".into());
            args.push(playlist_end.to_string());
        }
        if no_playlist {
            args.push("--no-playlist".into());
        }
        if flat {
            args.push("--flat-playlist".into());
        } else {
            args.push("-f".into());
            args.push("bestaudio/best".into());
        }
        args.push(target.to_string());
        self.run_yt_dlp_json(&args, operation).await
    }

    async fn run_yt_dlp_json(
        &self,
        args: &[String],
        operation: &str,
    ) -> Result<(String, String, Value), YoutubeError> {
        let mut cmd = Command::new(&self.config.yt_dlp_path);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if std::env::var_os("PYTHONPATH").is_none() {
            cmd.env("PYTHONPATH", "/root/yt-dlp-plugins");
        }

        let child = cmd.spawn().map_err(|e| {
            create_youtube_error(operation, "", "", &format!("spawn failed: {e}"))
        })?;

        let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
            .await
            .map_err(|_| create_youtube_error(operation, "", "", "yt-dlp timed out after 30s"))?
            .map_err(|e| create_youtube_error(operation, "", "", &format!("wait failed: {e}")))?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        if output.status.success() {
            let payload = parse_json_blob(&stdout)
                .map_err(|e| create_youtube_error(operation, &stdout, &stderr, &e))?;
            return Ok((stdout, stderr, payload));
        }

        let combined = format!("{stdout}\n{stderr}");
        if let Ok(payload) = parse_json_blob(&combined) {
            return Ok((stdout, stderr, payload));
        }

        Err(create_youtube_error(
            operation,
            &stdout,
            &stderr,
            &format!("exit status {}", output.status),
        ))
    }

    pub async fn get_health_report(&self) -> HealthReport {
        let cookies = if self.config.yt_dlp_cookies_file.is_empty() {
            CookiesHealth {
                configured: false,
                ok: false,
                updated_at: None,
                reason: "not configured".into(),
            }
        } else {
            match tokio::fs::metadata(&self.config.yt_dlp_cookies_file).await {
                Ok(meta) => {
                    let updated_at = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64);
                    let ok = meta.len() > 0;
                    CookiesHealth {
                        configured: true,
                        ok,
                        updated_at,
                        reason: if ok { "ok".into() } else { "empty file".into() },
                    }
                }
                Err(e) => CookiesHealth {
                    configured: true,
                    ok: false,
                    updated_at: None,
                    reason: e.kind().to_string(),
                },
            }
        };

        let pot_url = POT_URL_RE
            .captures(&self.config.yt_dlp_pot_provider_args)
            .map(|c| c[1].to_string());
        let pot = match &pot_url {
            None => PotHealth {
                configured: false,
                ok: false,
                url: None,
                reason: "not configured".into(),
            },
            Some(url) => match self
                .http
                .get(url)
                .timeout(Duration::from_secs(2))
                .send()
                .await
            {
                Ok(res) => PotHealth {
                    configured: true,
                    ok: res.status().as_u16() < 500,
                    url: Some(url.clone()),
                    reason: format!("HTTP {}", res.status().as_u16()),
                },
                Err(e) => PotHealth {
                    configured: true,
                    ok: false,
                    url: Some(url.clone()),
                    reason: e.to_string(),
                },
            },
        };

        let last_status = self.last_status.lock().ok().and_then(|g| g.clone());
        HealthReport {
            cookies,
            pot,
            last_status,
        }
    }

    pub async fn resolve(
        &self,
        query: &str,
        bypass_cache: bool,
    ) -> Result<ResolveResult, YoutubeError> {
        let normalized = normalize_query(query);
        if !bypass_cache
            && let Ok(mut guard) = self.cache.lock()
            && let Some(hit) = guard.get(&normalized)
        {
            return Ok(hit);
        }

        if is_external_music_url(&normalized) {
            let external = resolve_external_music_url(
                &self.http,
                &normalized,
                self.config.max_playlist_tracks,
            )
            .await
            .map_err(|e| create_youtube_error("resolve", "", "", &e))?;

            if let Some(ext) = external {
                match ext {
                    ExternalResolveResult::Single { queries, .. } => {
                        let resolved =
                            Box::pin(self.resolve(&queries[0], bypass_cache)).await?;
                        if let Ok(mut guard) = self.cache.lock() {
                            guard.set(normalized, resolved.clone());
                        }
                        return Ok(resolved);
                    }
                    ExternalResolveResult::Playlist {
                        provider,
                        playlist_title,
                        tracks,
                    } => {
                        let now = now_unix_ms();
                        let mapped = tracks
                            .into_iter()
                            .map(|t| Track {
                                id: t.query.clone(),
                                title: t.title,
                                url: None,
                                webpage_url: None,
                                stream_url: None,
                                local_path: None,
                                duration: 0,
                                uploader: if t.artist.is_empty() {
                                    "Unknown".into()
                                } else {
                                    t.artist
                                },
                                thumbnail: None,
                                source: provider.as_str().to_string(),
                                search_query: Some(t.query),
                                prepared_at: None,
                                seek_seconds: 0,
                                http_headers: None,
                                metadata_pending: true,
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
                        let res = ResolveResult {
                            kind: ResolveKind::Playlist,
                            playlist_title: Some(playlist_title),
                            tracks: mapped,
                        };
                        if let Ok(mut guard) = self.cache.lock() {
                            guard.set(normalized, res.clone());
                        }
                        return Ok(res);
                    }
                }
            }
        }

        let query_is_url = is_http_url(&normalized);
        let is_playlist = query_is_url
            && (normalized.contains("?list=")
                || normalized.contains("&list=")
                || normalized.contains("/playlist?")
                || normalized.contains("?start_radio=")
                || normalized.contains("&start_radio="));
        let is_text_search = !query_is_url;

        if is_text_search && self.config.default_search_platform == "youtube" {
            match innertube_search(&self.http, &normalized).await {
                Ok(entries) if !entries.is_empty() => {
                    let refs: Vec<&Value> = entries.iter().collect();
                    if let Some(chosen) = select_best_search_entry(&refs, &normalized)
                        && let Ok(track) = normalize_entry(chosen, &normalized)
                    {
                        let res = ResolveResult {
                            kind: ResolveKind::Single,
                            playlist_title: None,
                            tracks: vec![track],
                        };
                        if let Ok(mut guard) = self.cache.lock() {
                            guard.set(normalized, res.clone());
                        }
                        return Ok(res);
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::debug!("[YTDLP:resolve] InnerTube search fallback to yt-dlp: {e}");
                }
            }
        }

        let is_radio_mix = query_is_url
            && (normalized.contains("list=RD") || normalized.contains("start_radio="));
        if is_radio_mix
            && let Some((vid, list_id)) = extract_youtube_mix_params(&normalized)
        {
            match innertube_next(&self.http, &vid, &list_id).await {
                Ok(entries) if !entries.is_empty() => {
                    let tracks: Vec<Track> = entries
                        .iter()
                        .filter_map(|e| {
                            let fb = e["title"].as_str().unwrap_or(&normalized);
                            normalize_entry(e, fb).ok()
                        })
                        .collect();
                    if !tracks.is_empty() {
                        let res = ResolveResult {
                            kind: ResolveKind::Playlist,
                            playlist_title: Some("YouTube Mix".into()),
                            tracks,
                        };
                        if let Ok(mut guard) = self.cache.lock() {
                            guard.set(normalized, res.clone());
                        }
                        return Ok(res);
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::debug!("[YTDLP:resolve] InnerTube next fallback to yt-dlp: {e}");
                }
            }
        }

        let target = if query_is_url {
            normalized.clone()
        } else {
            format!("ytsearch5:{normalized}")
        };

        let candidates = self.build_ordered_candidates();
        let mut last_err: Option<YoutubeError> = None;

        let playlist_limit = if is_text_search {
            5
        } else if is_radio_mix {
            15
        } else {
            self.config.max_playlist_tracks
        };

        for (idx, client_args) in candidates.iter().enumerate() {
            let attempt_res = self
                .extract_json(
                    "resolve",
                    &target,
                    is_playlist || is_text_search,
                    playlist_limit,
                    false,
                    client_args.as_deref(),
                )
                .await
                .and_then(|(stdout, stderr, payload)| {
                    if !payload.is_object() {
                        return Err(create_youtube_error(
                            "resolve",
                            &stdout,
                            &stderr,
                            "yt-dlp returned empty payload",
                        ));
                    }

                    if let Some(entries_arr) = payload["entries"].as_array() {
                        let valid: Vec<&Value> =
                            entries_arr.iter().filter(|v| !v.is_null()).collect();
                        if valid.is_empty() {
                            return Err(create_youtube_error(
                                "resolve",
                                &stdout,
                                &stderr,
                                "No playable track found in yt-dlp output",
                            ));
                        }

                        if !is_text_search && is_playlist_like(query, &payload) {
                            let tracks = valid
                                .into_iter()
                                .take(self.config.max_playlist_tracks)
                                .filter_map(|e| {
                                    let fb = e["title"].as_str().unwrap_or(&normalized);
                                    normalize_entry(e, fb).ok()
                                })
                                .collect();
                            return Ok(ResolveResult {
                                kind: ResolveKind::Playlist,
                                playlist_title: Some(
                                    payload["title"].as_str().unwrap_or("Playlist").to_string(),
                                ),
                                tracks,
                            });
                        }

                        let chosen = if is_text_search {
                            select_best_search_entry(&valid, &normalized).unwrap_or(valid[0])
                        } else {
                            valid[0]
                        };
                        let track = normalize_entry(chosen, &normalized)
                            .map_err(|e| create_youtube_error("resolve", &stdout, &stderr, &e))?;
                        return Ok(ResolveResult {
                            kind: ResolveKind::Single,
                            playlist_title: None,
                            tracks: vec![track],
                        });
                    }

                    let track = normalize_entry(&payload, &normalized)
                        .map_err(|e| create_youtube_error("resolve", &stdout, &stderr, &e))?;
                    Ok(ResolveResult {
                        kind: ResolveKind::Single,
                        playlist_title: None,
                        tracks: vec![track],
                    })
                },
            );

            match attempt_res {
                Ok(res) => {
                    if idx > 0 {
                        self.set_preferred_client(client_args.clone());
                    }
                    self.record_status(true, client_args.as_deref(), None);
                    if res.kind == ResolveKind::Single
                        && let Some(first) = res.tracks.first()
                    {
                        self.cache_hydrated_track(first);
                    }
                    if let Ok(mut guard) = self.cache.lock() {
                        guard.set(normalized, res.clone());
                    }
                    return Ok(res);
                }
                Err(err) => {
                    let can_retry =
                        idx < candidates.len() - 1 && is_retryable_youtube_client_error(&err);
                    last_err = Some(err);
                    if !can_retry {
                        break;
                    }
                }
            }
        }

        let final_err = last_err.unwrap_or_else(|| {
            create_youtube_error("resolve", "", "", "unknown yt-dlp resolve failure")
        });
        self.record_status(
            false,
            candidates.first().and_then(|c| c.as_deref()),
            Some(&final_err),
        );
        Err(final_err)
    }

    pub async fn hydrate(&self, track: &mut Track) -> Result<(), YoutubeError> {
        if track.stream_url.is_some()
            && let Some(prep) = track.prepared_at
            && now_unix_ms().saturating_sub(prep) < STREAM_URL_MAX_AGE_MS
        {
            return Ok(());
        }
        if self.apply_hydrate_cache(track) {
            return Ok(());
        }
        self.hydrate_inner(track, "hydrate", true).await
    }

    pub async fn hydrate_metadata(&self, track: &mut Track) -> Result<(), YoutubeError> {
        if self.apply_hydrate_cache(track) {
            return Ok(());
        }
        self.hydrate_inner(track, "metadata", false).await
    }

    async fn hydrate_inner(
        &self,
        track: &mut Track,
        op: &str,
        overwrite_stream: bool,
    ) -> Result<(), YoutubeError> {
        let raw_target = track
            .webpage_url
            .as_deref()
            .or(track.url.as_deref())
            .or(track.search_query.as_deref())
            .unwrap_or(track.title.as_str());

        let target = if is_http_url(raw_target) {
            raw_target.to_string()
        } else {
            format!("ytsearch1:{raw_target}")
        };

        let candidates = self.build_ordered_candidates();
        let fallback = track
            .search_query
            .clone()
            .unwrap_or_else(|| track.title.clone());
        let mut last_err: Option<YoutubeError> = None;

        for (idx, client_args) in candidates.iter().enumerate() {
            let res = self
                .extract_json(
                    op,
                    &target,
                    false,
                    0,
                    true,
                    client_args.as_deref(),
                )
                .await
                .and_then(|(stdout, stderr, payload)| {
                    normalize_entry(&payload, &fallback)
                        .map_err(|e| create_youtube_error(op, &stdout, &stderr, &e))
                });

            match res {
                Ok(next) => {
                    if idx > 0 {
                        self.set_preferred_client(client_args.clone());
                    }
                    self.record_status(true, client_args.as_deref(), None);
                    track.id = next.id;
                    track.title = next.title;
                    track.url = next.url;
                    track.webpage_url = next.webpage_url;
                    if overwrite_stream {
                        track.stream_url = next.stream_url;
                        track.http_headers = next.http_headers;
                        track.prepared_at = Some(now_unix_ms());
                    } else if track.stream_url.is_none() && next.stream_url.is_some() {
                        track.stream_url = next.stream_url;
                        track.http_headers = next.http_headers;
                        track.prepared_at = Some(now_unix_ms());
                    }
                    track.duration = next.duration;
                    track.uploader = next.uploader;
                    track.thumbnail = next.thumbnail;
                    track.source = next.source;
                    track.metadata_pending = false;
                    self.cache_hydrated_track(track);
                    return Ok(());
                }
                Err(err) => {
                    let can_retry =
                        idx < candidates.len() - 1 && is_retryable_youtube_client_error(&err);
                    last_err = Some(err);
                    if !can_retry {
                        break;
                    }
                }
            }
        }

        let final_err = last_err
            .unwrap_or_else(|| create_youtube_error(op, "", "", "unknown hydrate failure"));
        self.record_status(
            false,
            candidates.first().and_then(|c| c.as_deref()),
            Some(&final_err),
        );
        Err(final_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn client_candidates_dedup() {
        assert_eq!(
            build_youtube_client_candidates("youtube:player_client=android"),
            vec![
                None,
                Some("youtube:player_client=tv".into()),
                Some("youtube:player_client=android".into()),
            ]
        );
        assert_eq!(
            build_youtube_client_candidates("youtube:player_client=tv"),
            vec![
                None,
                Some("youtube:player_client=tv".into()),
                Some("youtube:player_client=android".into()),
            ]
        );
    }

    #[test]
    fn innertube_next_parsing() {
        let body = serde_json::json!({
            "contents": {
                "twoColumnWatchNextResults": {
                    "playlist": {
                        "playlist": {
                            "contents": [{
                                "playlistPanelVideoRenderer": {
                                    "videoId": "djV11Xbc914",
                                    "title": { "simpleText": "Take On Me" },
                                    "shortBylineText": { "runs": [{ "text": "a-ha" }] },
                                    "lengthText": { "simpleText": "4:04" },
                                    "thumbnail": { "thumbnails": [{ "url": "https://i.ytimg.com/vi/djV11Xbc914/hq.jpg" }] }
                                }
                            }]
                        }
                    }
                }
            }
        });
        let entries = parse_innertube_next_entries(&body);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["id"], "djV11Xbc914");
        assert_eq!(entries[0]["title"], "Take On Me");
        assert_eq!(entries[0]["uploader"], "a-ha");
        assert_eq!(entries[0]["duration"], 244);
    }

    #[test]
    fn innertube_search_parsing_and_duration() {
        assert_eq!(parse_duration_text("8:10"), 490);
        assert_eq!(parse_duration_text("1:02:03"), 3723);
        let body = serde_json::json!({
            "contents": {
                "twoColumnSearchResultsRenderer": {
                    "primaryContents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "itemSectionRenderer": {
                                    "contents": [{
                                        "videoRenderer": {
                                            "videoId": "63H7pcUUm6s",
                                            "title": { "runs": [{ "text": "Ada titik-titik di ujung doa" }] },
                                            "ownerText": { "runs": [{ "text": "Sal Priadi" }] },
                                            "lengthText": { "simpleText": "5:25" },
                                            "thumbnail": { "thumbnails": [{ "url": "https://i.ytimg.com/vi/63H7pcUUm6s/hqdefault.jpg" }] }
                                        }
                                    }]
                                }
                            }]
                        }
                    }
                }
            }
        });
        let parsed = parse_innertube_search_entries(&body);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0]["id"], "63H7pcUUm6s");
        assert_eq!(parsed[0]["duration"], 325);
    }

    #[test]
    fn select_best_search_prefers_topic_channel() {
        let e1 = json!({"title": "Some Song (Lyrics)", "uploader": "LyricChannel"});
        let e2 = json!({"title": "Some Song", "channel": "Artist - Topic"});
        let chosen = select_best_search_entry(&[&e1, &e2], "Some Song").unwrap();
        assert_eq!(chosen["channel"], "Artist - Topic");
    }

    #[test]
    fn normalize_entry_builds_youtube_url() {
        let entry = json!({
            "id": "RRKJiM9Njr8",
            "title": "Welcome to the Black Parade",
            "duration": 311.4,
            "uploader": "My Chemical Romance",
            "extractor_key": "Youtube"
        });
        let track = normalize_entry(&entry, "black parade").unwrap();
        assert_eq!(
            track.webpage_url.as_deref(),
            Some("https://www.youtube.com/watch?v=RRKJiM9Njr8")
        );
        assert_eq!(track.duration, 311);
    }

    #[test]
    fn preferred_client_reorders_candidates() {
        let svc = YTDlpService::new(Config::from_current_env(), Client::new());
        svc.set_preferred_client(None);
        let ordered = svc.build_ordered_candidates();
        assert_eq!(ordered[0], None);
    }

    #[test]
    fn extract_youtube_video_id_variants() {
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/watch?v=eV6vgTe4knk&list=RD1").as_deref(),
            Some("eV6vgTe4knk")
        );
        assert_eq!(
            extract_youtube_video_id("https://youtu.be/vfnAYipqj1k?t=10").as_deref(),
            Some("vfnAYipqj1k")
        );
        assert_eq!(
            extract_youtube_video_id("https://www.youtube.com/shorts/jNQXAC9IVRw").as_deref(),
            Some("jNQXAC9IVRw")
        );
        assert_eq!(extract_youtube_video_id("eV6vgTe4knk").as_deref(), Some("eV6vgTe4knk"));
        assert_eq!(extract_youtube_video_id("not a video id"), None);
    }

    #[test]
    fn select_best_audio_prefers_opus_and_skips_storyboards() {
        let entry = json!({
            "id": "eV6vgTe4knk",
            "title": "Test",
            "formats": [
                { "vcodec": "none", "acodec": "none", "abr": 999.0, "url": "https://i.ytimg.com/sb/eV6vgTe4knk/storyboard.jpg" },
                { "vcodec": "none", "acodec": "mp4a.40.2", "abr": 132.0, "url": "https://rr1.googlevideo.com/aac" },
                { "vcodec": "none", "acodec": "opus", "abr": 128.0, "url": "https://rr1.googlevideo.com/opus" }
            ]
        });
        assert_eq!(
            select_best_audio_source(&entry).as_deref(),
            Some("https://rr1.googlevideo.com/opus")
        );
    }

    #[test]
    fn hydrate_cache_hits_and_invalidates() {
        let svc = YTDlpService::new(Config::from_current_env(), Client::new());
        let cached_src = Track {
            id: "eV6vgTe4knk".into(),
            title: "Cached Song".into(),
            url: Some("https://www.youtube.com/watch?v=eV6vgTe4knk".into()),
            webpage_url: Some("https://www.youtube.com/watch?v=eV6vgTe4knk".into()),
            stream_url: Some("https://rr1.googlevideo.com/opus".into()),
            local_path: None,
            duration: 234,
            uploader: "Artist".into(),
            thumbnail: None,
            source: "youtube".into(),
            search_query: None,
            prepared_at: Some(now_unix_ms()),
            seek_seconds: 0,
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
        };
        svc.cache_hydrated_track(&cached_src);

        let mut cold = cached_src.clone();
        cold.stream_url = None;
        cold.prepared_at = None;
        assert!(svc.apply_hydrate_cache(&mut cold));
        assert_eq!(cold.stream_url.as_deref(), Some("https://rr1.googlevideo.com/opus"));

        svc.invalidate_hydrate_cache(&cold);
        let mut cold2 = cached_src.clone();
        cold2.stream_url = None;
        cold2.prepared_at = None;
        assert!(!svc.apply_hydrate_cache(&mut cold2));
    }
}
