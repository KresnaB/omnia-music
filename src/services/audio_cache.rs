use crate::services::ytdlp::{Requester, Track};
use crate::utils::format::now_unix_ms;
use rand::seq::SliceRandom;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::LazyLock;
use tokio::sync::Mutex;

static NOISE_WORDS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(official|audio|video|lyrics?|lyric|visualizer|mv|hd|hq|4k|8k|remaster(?:ed)?|mono|stereo|version|edit|mix|live|concert|acoustic|karaoke|cover|performance|session|radio edit|full album|full song|original soundtrack|ost)\b")
        .unwrap()
});
static BRACKET_NOISE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[\(\[\{][^\)\]\}]*\b(official|audio|video|lyrics?|lyric|visualizer|mv|hd|hq|4k|8k|remaster(?:ed)?|live|acoustic|karaoke|cover|performance|session|radio edit)\b[^\)\]\}]*[\)\]\}]")
        .unwrap()
});
static FEAT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(feat|ft)\.?\b.*$").unwrap());
static NON_ALNUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}\s-]+").unwrap());
static YEAR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b\d{4}\b").unwrap());
static WS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

pub fn canonicalize_title(value: &str) -> String {
    let mut normalized = value
        .to_lowercase()
        .replace('&', " and ")
        .replace(['’', '\''], "")
        .replace(['.', '_'], " ");
    normalized = BRACKET_NOISE_RE.replace_all(&normalized, " ").into_owned();
    normalized = FEAT_RE.replace_all(&normalized, " ").into_owned();
    normalized = NOISE_WORDS_RE.replace_all(&normalized, " ").into_owned();
    normalized = NON_ALNUM_RE.replace_all(&normalized, " ").into_owned();
    normalized = YEAR_RE.replace_all(&normalized, " ").into_owned();
    let trimmed = WS_RE.replace_all(&normalized, " ").trim().to_string();
    if trimmed.is_empty() {
        "unknown-track".to_string()
    } else {
        trimmed
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CachedTrackMeta {
    pub id: Option<String>,
    pub title: Option<String>,
    pub url: Option<String>,
    pub webpage_url: Option<String>,
    pub duration: Option<u64>,
    pub uploader: Option<String>,
    pub thumbnail: Option<String>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheIndexEntry {
    pub canonical_key: String,
    pub file_name: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub last_accessed_at: u64,
    #[serde(default)]
    pub track: CachedTrackMeta,
}

#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub canonical_key: String,
    pub file_name: String,
    pub file_path: PathBuf,
    pub size_bytes: u64,
    pub created_at: u64,
    pub last_accessed_at: u64,
    pub track: CachedTrackMeta,
}

#[derive(Debug, Serialize, Deserialize)]
struct CacheIndexPayload {
    entries: Vec<CacheIndexEntry>,
}

#[derive(Debug, Clone)]
pub struct CacheStats {
    pub total_tracks: usize,
    pub total_bytes: u64,
    pub max_tracks: usize,
    pub max_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct CacheListResult {
    pub total: usize,
    pub entries: Vec<CacheEntry>,
}

struct CacheState {
    initialized: bool,
    dirty: bool,
    index: HashMap<String, CacheEntry>,
}

pub struct AudioCacheService {
    cache_dir: PathBuf,
    index_file: PathBuf,
    max_tracks: usize,
    max_bytes: u64,
    state: Mutex<CacheState>,
}

impl AudioCacheService {
    pub fn new(
        cache_dir: PathBuf,
        index_file: PathBuf,
        max_tracks: usize,
        max_bytes: u64,
    ) -> Self {
        Self {
            cache_dir,
            index_file,
            max_tracks,
            max_bytes,
            state: Mutex::new(CacheState {
                initialized: false,
                dirty: false,
                index: HashMap::new(),
            }),
        }
    }

    async fn ensure_init<'a>(
        &'a self,
    ) -> tokio::sync::MutexGuard<'a, CacheState> {
        let mut guard = self.state.lock().await;
        if guard.initialized {
            return guard;
        }
        guard.initialized = true;

        let _ = tokio::fs::create_dir_all(&self.cache_dir).await;
        if let Some(parent) = self.index_file.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }

        if let Ok(raw) = tokio::fs::read_to_string(&self.index_file).await
            && let Ok(payload) = serde_json::from_str::<CacheIndexPayload>(&raw)
        {
            let now = now_unix_ms();
            for entry in payload.entries {
                if entry.canonical_key.is_empty() || entry.file_name.is_empty() {
                    continue;
                }
                let file_path = self.cache_dir.join(&entry.file_name);
                if let Ok(meta) = tokio::fs::metadata(&file_path).await {
                    let created = if entry.created_at > 0 { entry.created_at } else { now };
                    let accessed = if entry.last_accessed_at > 0 {
                        entry.last_accessed_at
                    } else {
                        created
                    };
                    guard.index.insert(
                        entry.canonical_key.clone(),
                        CacheEntry {
                            canonical_key: entry.canonical_key,
                            file_name: entry.file_name,
                            file_path,
                            size_bytes: meta.len(),
                            created_at: created,
                            last_accessed_at: accessed,
                            track: entry.track,
                        },
                    );
                }
            }
        }

        Self::enforce_limits_locked(&mut guard, self.max_tracks, self.max_bytes).await;
        let _ = Self::persist_locked(&guard, &self.index_file).await;
        guard.dirty = false;
        guard
    }

    async fn enforce_limits_locked(state: &mut CacheState, max_tracks: usize, max_bytes: u64) {
        let mut entries: Vec<CacheEntry> = state.index.values().cloned().collect();
        entries.sort_by_key(|e| e.last_accessed_at);
        let mut total_tracks = entries.len();
        let mut total_bytes: u64 = entries.iter().map(|e| e.size_bytes).sum();

        for victim in entries {
            if total_tracks <= max_tracks && total_bytes <= max_bytes {
                break;
            }
            state.index.remove(&victim.canonical_key);
            total_tracks -= 1;
            total_bytes = total_bytes.saturating_sub(victim.size_bytes);
            let _ = tokio::fs::remove_file(&victim.file_path).await;
            state.dirty = true;
        }
    }

    async fn persist_locked(state: &CacheState, index_file: &PathBuf) -> Result<(), String> {
        let mut entries: Vec<CacheIndexEntry> = state
            .index
            .values()
            .map(|e| CacheIndexEntry {
                canonical_key: e.canonical_key.clone(),
                file_name: e.file_name.clone(),
                size_bytes: e.size_bytes,
                created_at: e.created_at,
                last_accessed_at: e.last_accessed_at,
                track: e.track.clone(),
            })
            .collect();
        entries.sort_by_key(|e| e.created_at);
        let json = serde_json::to_string(&CacheIndexPayload { entries })
            .map_err(|e| e.to_string())?;
        tokio::fs::write(index_file, json)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn flush_pending_persist(&self) {
        let mut guard = self.state.lock().await;
        if guard.dirty {
            let _ = Self::persist_locked(&guard, &self.index_file).await;
            guard.dirty = false;
        }
    }

    pub fn get_canonical_key(track: &Track) -> String {
        let raw = if !track.title.is_empty() {
            track.title.as_str()
        } else if let Some(q) = track.search_query.as_deref() {
            q
        } else if let Some(u) = track.webpage_url.as_deref() {
            u
        } else {
            track.id.as_str()
        };
        canonicalize_title(raw)
    }

    fn search_entries_locked(
        state: &CacheState,
        query: &str,
        exclude_keys: &HashSet<String>,
        limit: usize,
        min_fuzzy_similarity: f64,
    ) -> Vec<CacheEntry> {
        let needle = query.trim();
        if needle.is_empty() {
            return Vec::new();
        }
        let canonical_needle = canonicalize_title(needle);
        if canonical_needle == "unknown-track" {
            return Vec::new();
        }
        let needle_lower = needle.to_lowercase();

        let mut direct: Vec<(usize, u64, CacheEntry)> = Vec::new();
        for entry in state.index.values() {
            if exclude_keys.contains(&entry.canonical_key) {
                continue;
            }
            let title = entry.track.title.as_deref().unwrap_or("");
            let uploader = entry.track.uploader.as_deref().unwrap_or("");
            let can_title = canonicalize_title(title);
            let can_uploader = canonicalize_title(uploader);

            let rank = if can_title == canonical_needle || entry.canonical_key == canonical_needle {
                Some(0)
            } else if can_title.split_whitespace().any(|w| w == canonical_needle) {
                Some(1)
            } else if can_title.starts_with(&canonical_needle)
                || title.to_lowercase().starts_with(&needle_lower)
            {
                Some(2)
            } else if can_title.contains(&canonical_needle)
                || entry.canonical_key.contains(&canonical_needle)
            {
                Some(3)
            } else if can_uploader.contains(&canonical_needle) {
                Some(4)
            } else {
                None
            };

            if let Some(r) = rank {
                direct.push((r, entry.last_accessed_at, entry.clone()));
            }
        }

        if !direct.is_empty() {
            direct.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
            return direct.into_iter().take(limit).map(|x| x.2).collect();
        }

        let mut fuzzy: Vec<(f64, CacheEntry)> = state
            .index
            .values()
            .filter(|e| !exclude_keys.contains(&e.canonical_key))
            .filter_map(|e| {
                let title = e.track.title.as_deref().unwrap_or("");
                let uploader = e.track.uploader.as_deref().unwrap_or("");
                let can_title = canonicalize_title(title);
                let sim = strsim::jaro_winkler(&canonical_needle, &can_title)
                    .max(strsim::jaro_winkler(&needle_lower, &title.to_lowercase()))
                    .max(strsim::jaro_winkler(&canonical_needle, &canonicalize_title(uploader)) * 0.85);
                (sim >= min_fuzzy_similarity).then_some((sim, e.clone()))
            })
            .collect();

        fuzzy.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        fuzzy.into_iter().take(limit).map(|x| x.1).collect()
    }

    fn entry_to_track(
        entry: &CacheEntry,
        requester: Option<Requester>,
        original_query: Option<String>,
        offline_mode_track: bool,
        failover_from_youtube: bool,
    ) -> Track {
        let now = now_unix_ms();
        Track {
            id: entry
                .track
                .id
                .clone()
                .unwrap_or_else(|| entry.canonical_key.clone()),
            title: entry
                .track
                .title
                .clone()
                .unwrap_or_else(|| entry.canonical_key.clone()),
            url: entry.track.url.clone(),
            webpage_url: entry.track.webpage_url.clone(),
            stream_url: None,
            local_path: Some(entry.file_path.clone()),
            duration: entry.track.duration.unwrap_or(0),
            uploader: entry
                .track
                .uploader
                .clone()
                .unwrap_or_else(|| "Unknown".to_string()),
            thumbnail: entry.track.thumbnail.clone(),
            source: entry
                .track
                .source
                .clone()
                .unwrap_or_else(|| "cache".to_string()),
            search_query: None,
            prepared_at: Some(now),
            seek_seconds: 0,
            http_headers: None,
            metadata_pending: false,
            canonical_key: Some(entry.canonical_key.clone()),
            requester,
            added_at: now,
            original_query,
            request_started_at: now,
            offline_mode_track,
            failover_from_youtube,
            cache_status: Some("cached".to_string()),
            cache_error: None,
        }
    }

    pub async fn get_stats(&self) -> CacheStats {
        let guard = self.ensure_init().await;
        CacheStats {
            total_tracks: guard.index.len(),
            total_bytes: guard.index.values().map(|e| e.size_bytes).sum(),
            max_tracks: self.max_tracks,
            max_bytes: self.max_bytes,
        }
    }

    pub async fn list_entries(&self, query: &str, limit: usize, offset: usize) -> CacheListResult {
        let guard = self.ensure_init().await;
        let mut entries: Vec<CacheEntry> = if query.trim().is_empty() {
            let mut all: Vec<CacheEntry> = guard.index.values().cloned().collect();
            all.sort_by(|a, b| b.last_accessed_at.cmp(&a.last_accessed_at));
            all
        } else {
            let len = guard.index.len().max(limit);
            Self::search_entries_locked(&guard, query, &HashSet::new(), len, 0.6)
        };
        let total = entries.len();
        let slice = if offset >= total {
            Vec::new()
        } else {
            entries.drain(offset..(offset + limit).min(total)).collect()
        };
        CacheListResult { total, entries: slice }
    }

    pub async fn resolve_query_to_track(
        &self,
        query: &str,
        requester: Option<Requester>,
        original_query: Option<String>,
    ) -> Option<Track> {
        let mut guard = self.ensure_init().await;
        let needle = canonicalize_title(query);
        if needle == "unknown-track" {
            return None;
        }
        let now = now_unix_ms();
        if let Some(entry) = guard.index.get_mut(&needle) {
            entry.last_accessed_at = now;
            let cloned = entry.clone();
            guard.dirty = true;
            return Some(Self::entry_to_track(
                &cloned,
                requester,
                original_query,
                false,
                false,
            ));
        }

        let found = Self::search_entries_locked(&guard, query, &HashSet::new(), 1, 0.65)
            .into_iter()
            .next()?;
        if let Some(entry) = guard.index.get_mut(&found.canonical_key) {
            entry.last_accessed_at = now;
            guard.dirty = true;
        }
        Some(Self::entry_to_track(
            &found,
            requester,
            original_query,
            false,
            false,
        ))
    }

    pub async fn resolve_query_to_tracks(
        &self,
        query: &str,
        requester: Option<Requester>,
        original_query: Option<String>,
        limit: usize,
        offline_mode_track: bool,
    ) -> Vec<Track> {
        let mut guard = self.ensure_init().await;
        let matches =
            Self::search_entries_locked(&guard, query, &HashSet::new(), limit.max(1), 0.6);
        let now = now_unix_ms();
        for m in &matches {
            if let Some(e) = guard.index.get_mut(&m.canonical_key) {
                e.last_accessed_at = now;
                guard.dirty = true;
            }
        }
        matches
            .into_iter()
            .map(|e| {
                Self::entry_to_track(
                    &e,
                    requester.clone(),
                    original_query.clone(),
                    offline_mode_track,
                    false,
                )
            })
            .collect()
    }

    pub async fn get_best_match_track(
        &self,
        query: &str,
        exclude_keys: &HashSet<String>,
        requester: Option<Requester>,
        original_query: Option<String>,
    ) -> Option<Track> {
        let mut guard = self.ensure_init().await;
        let found = Self::search_entries_locked(&guard, query, exclude_keys, 1, 0.72)
            .into_iter()
            .next()?;
        let now = now_unix_ms();
        if let Some(e) = guard.index.get_mut(&found.canonical_key) {
            e.last_accessed_at = now;
            guard.dirty = true;
        }
        Some(Self::entry_to_track(
            &found,
            requester,
            original_query,
            false,
            true,
        ))
    }

    pub async fn get_autoplay_candidate(
        &self,
        exclude_keys: &HashSet<String>,
        requester: Option<Requester>,
        original_query: Option<String>,
    ) -> Option<Track> {
        let mut guard = self.ensure_init().await;
        let mut candidates: Vec<CacheEntry> = guard
            .index
            .values()
            .filter(|e| !exclude_keys.contains(&e.canonical_key))
            .cloned()
            .collect();
        if candidates.is_empty() {
            candidates = guard.index.values().cloned().collect();
        }
        if candidates.is_empty() {
            return None;
        }
        candidates.sort_by(|a, b| b.last_accessed_at.cmp(&a.last_accessed_at));
        let top = &candidates[..candidates.len().min(15)];
        let chosen = top.choose(&mut rand::thread_rng())?.clone();
        let now = now_unix_ms();
        if let Some(e) = guard.index.get_mut(&chosen.canonical_key) {
            e.last_accessed_at = now;
            guard.dirty = true;
        }
        Some(Self::entry_to_track(
            &chosen,
            requester,
            original_query,
            false,
            true,
        ))
    }

    pub async fn delete_by_query(&self, query: &str) -> Option<CacheEntry> {
        let mut guard = self.ensure_init().await;
        let needle = canonicalize_title(query);
        if needle == "unknown-track" {
            return None;
        }
        let target_key = if guard.index.contains_key(&needle) {
            needle
        } else {
            Self::search_entries_locked(&guard, query, &HashSet::new(), 1, 0.6)
                .into_iter()
                .next()?
                .canonical_key
        };
        let removed = guard.index.remove(&target_key)?;
        let _ = tokio::fs::remove_file(&removed.file_path).await;
        let _ = Self::persist_locked(&guard, &self.index_file).await;
        guard.dirty = false;
        Some(removed)
    }

    pub async fn hydrate_local_reference(&self, track: &mut Track) -> bool {
        let mut guard = self.ensure_init().await;
        let key = Self::get_canonical_key(track);
        track.canonical_key = Some(key.clone());

        let Some(entry) = guard.index.get(&key).cloned() else {
            return false;
        };
        if tokio::fs::metadata(&entry.file_path).await.is_err() {
            guard.index.remove(&key);
            let _ = Self::persist_locked(&guard, &self.index_file).await;
            guard.dirty = false;
            return false;
        }

        if let Some(id) = entry.track.id {
            track.id = id;
        }
        if let Some(title) = entry.track.title {
            track.title = title;
        }
        if let Some(url) = entry.track.url {
            track.url = Some(url);
        }
        if let Some(wp) = entry.track.webpage_url {
            track.webpage_url = Some(wp);
        }
        if let Some(dur) = entry.track.duration {
            track.duration = dur;
        }
        if let Some(up) = entry.track.uploader {
            track.uploader = up;
        }
        if entry.track.thumbnail.is_some() {
            track.thumbnail = entry.track.thumbnail;
        }
        if let Some(src) = entry.track.source {
            track.source = src;
        }
        track.local_path = Some(entry.file_path);
        track.stream_url = None;
        track.http_headers = None;
        track.prepared_at = Some(now_unix_ms());
        track.metadata_pending = false;

        if let Some(mut_e) = guard.index.get_mut(&key) {
            mut_e.last_accessed_at = now_unix_ms();
            guard.dirty = true;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn empty_cache_returns_zero_stats() {
        let dir = std::env::temp_dir().join(format!("omnia-cache-test-{}", uuid::Uuid::new_v4()));
        let svc = AudioCacheService::new(dir.clone(), dir.join("index.json"), 9000, 1024 * 1024);
        let stats = svc.get_stats().await;
        assert_eq!(stats.total_tracks, 0);
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[test]
    fn canonicalize_removes_noise() {
        assert_eq!(
            canonicalize_title("Helena (Official Music Video)"),
            "helena"
        );
    }

    #[tokio::test]
    async fn cache_index_resolve_list_hydrate_and_delete() {
        let dir = std::env::temp_dir().join(format!("omnia-cache-full-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let file_name = "helena.ogg";
        let file_path = dir.join(file_name);
        tokio::fs::write(&file_path, b"fake-ogg-bytes").await.unwrap();

        let index_json = serde_json::json!({
            "entries": [{
                "canonicalKey": "helena",
                "fileName": file_name,
                "sizeBytes": 14,
                "createdAt": 1000,
                "lastAccessedAt": 2000,
                "track": {
                    "id": "UCCyoE5G000",
                    "title": "Helena",
                    "uploader": "My Chemical Romance",
                    "duration": 204,
                    "source": "youtube"
                }
            }]
        });
        let index_path = dir.join("index.json");
        tokio::fs::write(&index_path, index_json.to_string()).await.unwrap();

        let svc = AudioCacheService::new(dir.clone(), index_path, 9000, 1024 * 1024);
        let stats = svc.get_stats().await;
        assert_eq!(stats.total_tracks, 1);
        assert_eq!(stats.total_bytes, 14);

        let found = svc
            .resolve_query_to_track("Helena", None, Some("Helena".into()))
            .await
            .unwrap();
        assert_eq!(found.local_path.as_ref(), Some(&file_path));

        let list = svc.list_entries("chemical", 10, 0).await;
        assert_eq!(list.total, 1);

        let deleted = svc.delete_by_query("helena").await.unwrap();
        assert_eq!(deleted.canonical_key, "helena");
        assert_eq!(svc.get_stats().await.total_tracks, 0);

        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}
