use crate::utils::format::now_unix_ms;
use rusqlite::{Connection, OptionalExtension, params};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct PlaylistSummary {
    pub id: i64,
    pub name: String,
    pub created_at: i64,
    pub track_count: usize,
    pub total_duration: u64,
}

#[derive(Debug, Clone)]
pub struct PlaylistTrackItem {
    pub id: i64,
    pub title: String,
    pub url: String,
    pub uploader: String,
    pub duration: u64,
    pub thumbnail: Option<String>,
    pub position: i64,
    pub added_at: i64,
}

#[derive(Debug, Clone)]
pub struct PlaylistDetail {
    pub id: i64,
    pub name: String,
    pub created_at: i64,
    pub total_tracks: usize,
    pub total_duration: u64,
    pub total_pages: usize,
    pub current_page: usize,
    pub tracks: Vec<PlaylistTrackItem>,
}

#[derive(Debug, Clone)]
pub struct HistoryItem {
    pub track_id: String,
    pub title: String,
    pub url: String,
    pub uploader: String,
    pub duration: u64,
    pub thumbnail: Option<String>,
    pub source: String,
    pub play_count: i64,
    pub last_played_at: i64,
}

#[derive(Debug, Clone)]
pub struct GuildSettings {
    pub guild_id: String,
    pub mode_247: bool,
    pub dj_role_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewPlaylistTrack {
    pub title: String,
    pub url: String,
    pub uploader: String,
    pub duration: u64,
    pub thumbnail: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ImportResult {
    pub id: i64,
    pub name: String,
    pub imported_count: usize,
    pub total_provided: usize,
}

#[derive(Debug, Clone)]
pub struct AddTrackResult {
    pub playlist_id: i64,
    pub position: i64,
    pub track_count: usize,
}

#[derive(Debug, Clone)]
pub struct RemoveTrackResult {
    pub removed_title: String,
    pub remaining_count: usize,
}

pub struct PlaylistService {
    db: Mutex<Connection>,
    max_user_playlists: usize,
    max_user_playlist_tracks: usize,
}

impl PlaylistService {
    pub fn new(
        db_path: &Path,
        max_user_playlists: usize,
        max_user_playlist_tracks: usize,
    ) -> Result<Self, String> {
        let resolved: PathBuf = db_path.to_path_buf();
        if let Some(parent) = resolved.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            fs::create_dir_all(parent).map_err(|e| format!("Failed to create DB dir: {e}"))?;
        }

        let conn = Connection::open(&resolved)
            .map_err(|e| format!("Failed to open SQLite DB {}: {e}", resolved.display()))?;
        let service = Self {
            db: Mutex::new(conn),
            max_user_playlists,
            max_user_playlist_tracks,
        };
        service.init()?;
        Ok(service)
    }

    fn init(&self) -> Result<(), String> {
        let conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;
        conn.execute_batch(
            "
            PRAGMA foreign_keys = ON;
            PRAGMA journal_mode = WAL;

            CREATE TABLE IF NOT EXISTS playlists (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                guild_id TEXT NOT NULL,
                user_id TEXT NOT NULL,
                name TEXT NOT NULL COLLATE NOCASE,
                created_at INTEGER NOT NULL,
                UNIQUE(guild_id, user_id, name)
            );

            CREATE TABLE IF NOT EXISTS playlist_tracks (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                playlist_id INTEGER NOT NULL,
                title TEXT NOT NULL,
                url TEXT NOT NULL,
                uploader TEXT DEFAULT '',
                duration INTEGER DEFAULT 0,
                thumbnail TEXT,
                position INTEGER NOT NULL,
                added_at INTEGER NOT NULL,
                FOREIGN KEY (playlist_id) REFERENCES playlists(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_playlists_user ON playlists(guild_id, user_id);
            CREATE INDEX IF NOT EXISTS idx_playlist_tracks_pos ON playlist_tracks(playlist_id, position);

            CREATE TABLE IF NOT EXISTS play_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                guild_id TEXT NOT NULL,
                track_id TEXT NOT NULL,
                title TEXT NOT NULL,
                url TEXT NOT NULL,
                uploader TEXT DEFAULT '',
                duration INTEGER DEFAULT 0,
                thumbnail TEXT,
                source TEXT DEFAULT 'youtube',
                play_count INTEGER NOT NULL DEFAULT 1,
                last_played_at INTEGER NOT NULL,
                UNIQUE(guild_id, url)
            );

            CREATE INDEX IF NOT EXISTS idx_play_history_guild_recent ON play_history(guild_id, last_played_at DESC);

            CREATE TABLE IF NOT EXISTS guild_settings (
                guild_id TEXT PRIMARY KEY,
                mode_247 INTEGER NOT NULL DEFAULT 0,
                dj_role_id TEXT DEFAULT NULL
            );
            ",
        )
        .map_err(|e| format!("DB init failed: {e}"))
    }

    pub fn create_playlist(
        &self,
        guild_id: &str,
        user_id: &str,
        name: &str,
    ) -> Result<PlaylistSummary, String> {
        let clean_name = name.trim();
        if clean_name.is_empty() || clean_name.chars().count() > 50 {
            return Err("Nama playlist harus antara 1 sampai 50 karakter.".into());
        }

        let conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;
        let count: usize = conn
            .query_row(
                "SELECT COUNT(*) FROM playlists WHERE guild_id = ?1 AND user_id = ?2",
                params![guild_id, user_id],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if count >= self.max_user_playlists {
            return Err(format!(
                "Batas maksimal {} playlist per user tercapai.",
                self.max_user_playlists
            ));
        }

        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM playlists WHERE guild_id = ?1 AND user_id = ?2 AND name = ?3",
                params![guild_id, user_id, clean_name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if existing.is_some() {
            return Err(format!("Playlist \"{clean_name}\" sudah ada."));
        }

        let now = now_unix_ms() as i64;
        conn.execute(
            "INSERT INTO playlists (guild_id, user_id, name, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![guild_id, user_id, clean_name, now],
        )
        .map_err(|e| e.to_string())?;
        let id = conn.last_insert_rowid();

        Ok(PlaylistSummary {
            id,
            name: clean_name.to_string(),
            created_at: now,
            track_count: 0,
            total_duration: 0,
        })
    }

    pub fn import_playlist(
        &self,
        guild_id: &str,
        user_id: &str,
        name: &str,
        tracks: &[NewPlaylistTrack],
    ) -> Result<ImportResult, String> {
        let clean_name = name.trim();
        if clean_name.is_empty() || clean_name.chars().count() > 50 {
            return Err("Nama playlist harus antara 1 sampai 50 karakter.".into());
        }
        if tracks.is_empty() {
            return Err("Tidak ada lagu yang ditemukan untuk diimpor.".into());
        }

        let mut conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;
        let count: usize = conn
            .query_row(
                "SELECT COUNT(*) FROM playlists WHERE guild_id = ?1 AND user_id = ?2",
                params![guild_id, user_id],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if count >= self.max_user_playlists {
            return Err(format!(
                "Batas maksimal {} playlist per user tercapai.",
                self.max_user_playlists
            ));
        }

        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM playlists WHERE guild_id = ?1 AND user_id = ?2 AND name = ?3",
                params![guild_id, user_id, clean_name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if existing.is_some() {
            return Err(format!("Playlist \"{clean_name}\" sudah ada."));
        }

        let to_insert = &tracks[..tracks.len().min(self.max_user_playlist_tracks)];
        let now = now_unix_ms() as i64;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO playlists (guild_id, user_id, name, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![guild_id, user_id, clean_name, now],
        )
        .map_err(|e| e.to_string())?;
        let playlist_id = tx.last_insert_rowid();

        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO playlist_tracks (playlist_id, title, url, uploader, duration, thumbnail, position, added_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .map_err(|e| e.to_string())?;
            for (idx, t) in to_insert.iter().enumerate() {
                let title = if t.title.trim().is_empty() {
                    "Unknown title"
                } else {
                    t.title.trim()
                };
                stmt.execute(params![
                    playlist_id,
                    title,
                    t.url.trim(),
                    t.uploader.trim(),
                    t.duration as i64,
                    t.thumbnail.as_deref(),
                    (idx + 1) as i64,
                    now
                ])
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())?;

        Ok(ImportResult {
            id: playlist_id,
            name: clean_name.to_string(),
            imported_count: to_insert.len(),
            total_provided: tracks.len(),
        })
    }

    pub fn add_track(
        &self,
        guild_id: &str,
        user_id: &str,
        name: &str,
        track: &NewPlaylistTrack,
    ) -> Result<AddTrackResult, String> {
        let clean_name = name.trim();
        let conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;
        let playlist_id: i64 = conn
            .query_row(
                "SELECT id FROM playlists WHERE guild_id = ?1 AND user_id = ?2 AND name = ?3",
                params![guild_id, user_id, clean_name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Playlist \"{clean_name}\" tidak ditemukan."))?;

        let count: usize = conn
            .query_row(
                "SELECT COUNT(*) FROM playlist_tracks WHERE playlist_id = ?1",
                params![playlist_id],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        if count >= self.max_user_playlist_tracks {
            return Err(format!(
                "Playlist \"{clean_name}\" sudah penuh (maksimal {} lagu).",
                self.max_user_playlist_tracks
            ));
        }

        let max_pos: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(position), 0) FROM playlist_tracks WHERE playlist_id = ?1",
                params![playlist_id],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;
        let next_pos = max_pos + 1;
        let now = now_unix_ms() as i64;
        let title = if track.title.trim().is_empty() {
            "Unknown title"
        } else {
            track.title.trim()
        };

        conn.execute(
            "INSERT INTO playlist_tracks (playlist_id, title, url, uploader, duration, thumbnail, position, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                playlist_id,
                title,
                track.url.trim(),
                track.uploader.trim(),
                track.duration as i64,
                track.thumbnail.as_deref(),
                next_pos,
                now
            ],
        )
        .map_err(|e| e.to_string())?;

        Ok(AddTrackResult {
            playlist_id,
            position: next_pos,
            track_count: count + 1,
        })
    }

    pub fn get_playlists(&self, guild_id: &str, user_id: &str) -> Result<Vec<PlaylistSummary>, String> {
        let conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT p.id, p.name, p.created_at,
                        COUNT(t.id) as track_count,
                        COALESCE(SUM(t.duration), 0) as total_duration
                 FROM playlists p
                 LEFT JOIN playlist_tracks t ON p.id = t.playlist_id
                 WHERE p.guild_id = ?1 AND p.user_id = ?2
                 GROUP BY p.id
                 ORDER BY p.name ASC",
            )
            .map_err(|e| e.to_string())?;

        let rows = stmt
            .query_map(params![guild_id, user_id], |row| {
                Ok(PlaylistSummary {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    created_at: row.get(2)?,
                    track_count: row.get::<_, i64>(3)?.max(0) as usize,
                    total_duration: row.get::<_, i64>(4)?.max(0) as u64,
                })
            })
            .map_err(|e| e.to_string())?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    pub fn get_playlist_with_tracks(
        &self,
        guild_id: &str,
        user_id: &str,
        name: &str,
        page: usize,
        page_size: usize,
    ) -> Result<Option<PlaylistDetail>, String> {
        let clean_name = name.trim();
        let conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;
        let pl: Option<(i64, String, i64)> = conn
            .query_row(
                "SELECT id, name, created_at FROM playlists WHERE guild_id = ?1 AND user_id = ?2 AND name = ?3",
                params![guild_id, user_id, clean_name],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some((pl_id, pl_name, created_at)) = pl else {
            return Ok(None);
        };

        let (total_tracks, total_duration): (usize, u64) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(duration), 0) FROM playlist_tracks WHERE playlist_id = ?1",
                params![pl_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?.max(0) as usize,
                        row.get::<_, i64>(1)?.max(0) as u64,
                    ))
                },
            )
            .map_err(|e| e.to_string())?;

        let safe_size = page_size.max(1);
        let total_pages = total_tracks.div_ceil(safe_size).max(1);
        let current_page = page.max(1).min(total_pages);
        let offset = (current_page - 1) * safe_size;

        let mut stmt = conn
            .prepare(
                "SELECT id, title, url, uploader, duration, thumbnail, position, added_at
                 FROM playlist_tracks
                 WHERE playlist_id = ?1
                 ORDER BY position ASC
                 LIMIT ?2 OFFSET ?3",
            )
            .map_err(|e| e.to_string())?;

        let rows = stmt
            .query_map(params![pl_id, safe_size as i64, offset as i64], |row| {
                Ok(PlaylistTrackItem {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    url: row.get(2)?,
                    uploader: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    duration: row.get::<_, i64>(4)?.max(0) as u64,
                    thumbnail: row.get(5)?,
                    position: row.get(6)?,
                    added_at: row.get(7)?,
                })
            })
            .map_err(|e| e.to_string())?;

        let mut tracks = Vec::new();
        for row in rows {
            tracks.push(row.map_err(|e| e.to_string())?);
        }

        Ok(Some(PlaylistDetail {
            id: pl_id,
            name: pl_name,
            created_at,
            total_tracks,
            total_duration,
            total_pages,
            current_page,
            tracks,
        }))
    }

    pub fn get_all_tracks(
        &self,
        guild_id: &str,
        user_id: &str,
        name: &str,
    ) -> Result<Option<Vec<PlaylistTrackItem>>, String> {
        let clean_name = name.trim();
        let conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;
        let pl_id: Option<i64> = conn
            .query_row(
                "SELECT id FROM playlists WHERE guild_id = ?1 AND user_id = ?2 AND name = ?3",
                params![guild_id, user_id, clean_name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        let Some(pl_id) = pl_id else {
            return Ok(None);
        };

        let mut stmt = conn
            .prepare(
                "SELECT id, title, url, uploader, duration, thumbnail, position, added_at
                 FROM playlist_tracks
                 WHERE playlist_id = ?1
                 ORDER BY position ASC",
            )
            .map_err(|e| e.to_string())?;

        let rows = stmt
            .query_map(params![pl_id], |row| {
                Ok(PlaylistTrackItem {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    url: row.get(2)?,
                    uploader: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    duration: row.get::<_, i64>(4)?.max(0) as u64,
                    thumbnail: row.get(5)?,
                    position: row.get(6)?,
                    added_at: row.get(7)?,
                })
            })
            .map_err(|e| e.to_string())?;

        let mut tracks = Vec::new();
        for row in rows {
            tracks.push(row.map_err(|e| e.to_string())?);
        }
        Ok(Some(tracks))
    }

    pub fn remove_track(
        &self,
        guild_id: &str,
        user_id: &str,
        name: &str,
        position: i64,
    ) -> Result<RemoveTrackResult, String> {
        if position <= 0 {
            return Err("Nomor urut lagu harus bilangan bulat positif.".into());
        }
        let clean_name = name.trim();
        let mut conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;
        let pl_id: i64 = conn
            .query_row(
                "SELECT id FROM playlists WHERE guild_id = ?1 AND user_id = ?2 AND name = ?3",
                params![guild_id, user_id, clean_name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Playlist \"{clean_name}\" tidak ditemukan."))?;

        let track: (i64, String) = conn
            .query_row(
                "SELECT id, title FROM playlist_tracks WHERE playlist_id = ?1 AND position = ?2",
                params![pl_id, position],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!("Lagu nomor {position} tidak ditemukan di playlist \"{clean_name}\".")
            })?;

        let tx = conn.transaction().map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM playlist_tracks WHERE id = ?1", params![track.0])
            .map_err(|e| e.to_string())?;
        tx.execute(
            "UPDATE playlist_tracks SET position = position - 1 WHERE playlist_id = ?1 AND position > ?2",
            params![pl_id, position],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;

        let remaining_count: usize = conn
            .query_row(
                "SELECT COUNT(*) FROM playlist_tracks WHERE playlist_id = ?1",
                params![pl_id],
                |row| row.get(0),
            )
            .map_err(|e| e.to_string())?;

        Ok(RemoveTrackResult {
            removed_title: track.1,
            remaining_count,
        })
    }

    pub fn delete_playlist(&self, guild_id: &str, user_id: &str, name: &str) -> Result<(), String> {
        let clean_name = name.trim();
        let conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;
        let pl_id: i64 = conn
            .query_row(
                "SELECT id FROM playlists WHERE guild_id = ?1 AND user_id = ?2 AND name = ?3",
                params![guild_id, user_id, clean_name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Playlist \"{clean_name}\" tidak ditemukan."))?;

        conn.execute("DELETE FROM playlists WHERE id = ?1", params![pl_id])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_history(
        &self,
        guild_id: &str,
        track_id: &str,
        title: &str,
        url: &str,
        uploader: &str,
        duration: u64,
        thumbnail: Option<&str>,
        source: &str,
    ) -> Result<bool, String> {
        let clean_title = title.trim();
        let lower_url = url.to_ascii_lowercase();
        if guild_id.is_empty()
            || (!lower_url.starts_with("http://") && !lower_url.starts_with("https://"))
            || clean_title.is_empty()
        {
            return Ok(false);
        }

        let now = now_unix_ms() as i64;
        let conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;
        conn.execute(
            "INSERT INTO play_history (guild_id, track_id, title, url, uploader, duration, thumbnail, source, play_count, last_played_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9)
             ON CONFLICT(guild_id, url) DO UPDATE SET
               track_id = excluded.track_id,
               title = excluded.title,
               uploader = excluded.uploader,
               duration = excluded.duration,
               thumbnail = excluded.thumbnail,
               source = excluded.source,
               play_count = play_history.play_count + 1,
               last_played_at = excluded.last_played_at",
            params![
                guild_id,
                if track_id.is_empty() { url } else { track_id },
                clean_title,
                url,
                uploader,
                duration as i64,
                thumbnail,
                if source.is_empty() { "youtube" } else { source },
                now
            ],
        )
        .map_err(|e| e.to_string())?;

        conn.execute(
            "DELETE FROM play_history
             WHERE guild_id = ?1 AND id NOT IN (
               SELECT id FROM play_history WHERE guild_id = ?1 ORDER BY last_played_at DESC LIMIT 5000
             )",
            params![guild_id],
        )
        .map_err(|e| e.to_string())?;

        Ok(true)
    }

    pub fn search_history(
        &self,
        guild_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<HistoryItem>, String> {
        let needle = query.trim().to_lowercase();
        let safe_limit = limit.clamp(1, 25) as i64;
        let conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;

        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<HistoryItem> {
            Ok(HistoryItem {
                track_id: row.get(0)?,
                title: row.get(1)?,
                url: row.get(2)?,
                uploader: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                duration: row.get::<_, i64>(4)?.max(0) as u64,
                thumbnail: row.get(5)?,
                source: row
                    .get::<_, Option<String>>(6)?
                    .unwrap_or_else(|| "youtube".to_string()),
                play_count: row.get(7)?,
                last_played_at: row.get(8)?,
            })
        };

        let mut out = Vec::new();
        if needle.is_empty() {
            let mut stmt = conn
                .prepare(
                    "SELECT track_id, title, url, uploader, duration, thumbnail, source, play_count, last_played_at
                     FROM play_history
                     WHERE guild_id = ?1
                     ORDER BY last_played_at DESC
                     LIMIT ?2",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![guild_id, safe_limit], map_row)
                .map_err(|e| e.to_string())?;
            for r in rows {
                out.push(r.map_err(|e| e.to_string())?);
            }
        } else {
            let like = format!("%{needle}%");
            let mut stmt = conn
                .prepare(
                    "SELECT track_id, title, url, uploader, duration, thumbnail, source, play_count, last_played_at
                     FROM play_history
                     WHERE guild_id = ?1 AND (LOWER(title) LIKE ?2 OR LOWER(uploader) LIKE ?2)
                     ORDER BY last_played_at DESC
                     LIMIT ?3",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params![guild_id, like, safe_limit], map_row)
                .map_err(|e| e.to_string())?;
            for r in rows {
                out.push(r.map_err(|e| e.to_string())?);
            }
        }
        Ok(out)
    }

    pub fn find_history_match(
        &self,
        guild_id: &str,
        query: &str,
    ) -> Result<Option<HistoryItem>, String> {
        let trimmed = query.trim();
        if guild_id.is_empty() || trimmed.is_empty() {
            return Ok(None);
        }
        let lower = trimmed.to_ascii_lowercase();
        let is_url = lower.starts_with("http://") || lower.starts_with("https://");
        let conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;

        let sql = if is_url {
            "SELECT track_id, title, url, uploader, duration, thumbnail, source, play_count, last_played_at
             FROM play_history
             WHERE guild_id = ?1 AND url = ?2
             LIMIT 1"
        } else {
            "SELECT track_id, title, url, uploader, duration, thumbnail, source, play_count, last_played_at
             FROM play_history
             WHERE guild_id = ?1 AND LOWER(title) = LOWER(?2)
             ORDER BY last_played_at DESC
             LIMIT 1"
        };

        conn.query_row(sql, params![guild_id, trimmed], |row| {
            Ok(HistoryItem {
                track_id: row.get(0)?,
                title: row.get(1)?,
                url: row.get(2)?,
                uploader: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                duration: row.get::<_, i64>(4)?.max(0) as u64,
                thumbnail: row.get(5)?,
                source: row
                    .get::<_, Option<String>>(6)?
                    .unwrap_or_else(|| "youtube".to_string()),
                play_count: row.get(7)?,
                last_played_at: row.get(8)?,
            })
        })
        .optional()
        .map_err(|e| e.to_string())
    }

    pub fn get_guild_settings(&self, guild_id: &str) -> Result<GuildSettings, String> {
        let conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;
        let row: Option<(i64, Option<String>)> = conn
            .query_row(
                "SELECT mode_247, dj_role_id FROM guild_settings WHERE guild_id = ?1",
                params![guild_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;

        Ok(match row {
            Some((mode_247, dj_role_id)) => GuildSettings {
                guild_id: guild_id.to_string(),
                mode_247: mode_247 != 0,
                dj_role_id,
            },
            None => GuildSettings {
                guild_id: guild_id.to_string(),
                mode_247: false,
                dj_role_id: None,
            },
        })
    }

    pub fn set_mode_247(&self, guild_id: &str, enabled: bool) -> Result<GuildSettings, String> {
        {
            let conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;
            conn.execute(
                "INSERT INTO guild_settings (guild_id, mode_247, dj_role_id)
                 VALUES (?1, ?2, NULL)
                 ON CONFLICT(guild_id) DO UPDATE SET mode_247 = excluded.mode_247",
                params![guild_id, if enabled { 1 } else { 0 }],
            )
            .map_err(|e| e.to_string())?;
        }
        self.get_guild_settings(guild_id)
    }

    pub fn set_dj_role(
        &self,
        guild_id: &str,
        role_id: Option<&str>,
    ) -> Result<GuildSettings, String> {
        {
            let conn = self.db.lock().map_err(|_| "DB lock poisoned".to_string())?;
            conn.execute(
                "INSERT INTO guild_settings (guild_id, mode_247, dj_role_id)
                 VALUES (?1, 0, ?2)
                 ON CONFLICT(guild_id) DO UPDATE SET dj_role_id = excluded.dj_role_id",
                params![guild_id, role_id],
            )
            .map_err(|e| e.to_string())?;
        }
        self.get_guild_settings(guild_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (PlaylistService, PathBuf) {
        let dir = std::env::temp_dir().join(format!("omnia-pl-test-{}", uuid::Uuid::new_v4()));
        let db_path = dir.join("playlists.db");
        let svc = PlaylistService::new(&db_path, 10, 50).unwrap();
        (svc, dir)
    }

    #[test]
    fn crud_playlists_and_tracks() {
        let (svc, dir) = temp_db();
        let pl = svc.create_playlist("g1", "u1", "My Hits").unwrap();
        assert_eq!(pl.name, "My Hits");
        assert!(svc.create_playlist("g1", "u1", "my hits").is_err());

        svc.add_track(
            "g1",
            "u1",
            "My Hits",
            &NewPlaylistTrack {
                title: "Song A".into(),
                url: "https://youtube.com/watch?v=11111111111".into(),
                uploader: "Artist".into(),
                duration: 180,
                thumbnail: None,
            },
        )
        .unwrap();
        svc.add_track(
            "g1",
            "u1",
            "My Hits",
            &NewPlaylistTrack {
                title: "Song B".into(),
                url: "https://youtube.com/watch?v=22222222222".into(),
                uploader: "Artist".into(),
                duration: 200,
                thumbnail: None,
            },
        )
        .unwrap();

        let rem = svc.remove_track("g1", "u1", "My Hits", 1).unwrap();
        assert_eq!(rem.removed_title, "Song A");
        assert_eq!(rem.remaining_count, 1);

        let all = svc.get_all_tracks("g1", "u1", "My Hits").unwrap().unwrap();
        assert_eq!(all[0].position, 1);
        assert_eq!(all[0].title, "Song B");

        svc.delete_playlist("g1", "u1", "My Hits").unwrap();
        assert!(svc.get_playlists("g1", "u1").unwrap().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn history_and_guild_settings() {
        let (svc, dir) = temp_db();
        svc.record_history(
            "g1",
            "abc12345678",
            "Track One",
            "https://www.youtube.com/watch?v=abc12345678",
            "Uploader",
            120,
            None,
            "youtube",
        )
        .unwrap();
        svc.record_history(
            "g1",
            "abc12345678",
            "Track One",
            "https://www.youtube.com/watch?v=abc12345678",
            "Uploader",
            120,
            None,
            "youtube",
        )
        .unwrap();

        let items = svc.search_history("g1", "track", 10).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].play_count, 2);

        let m = svc.find_history_match("g1", "track one").unwrap().unwrap();
        assert_eq!(m.track_id, "abc12345678");

        let s1 = svc.set_mode_247("g1", true).unwrap();
        assert!(s1.mode_247);
        let s2 = svc.set_dj_role("g1", Some("role99")).unwrap();
        assert!(s2.mode_247);
        assert_eq!(s2.dj_role_id.as_deref(), Some("role99"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn import_pagination_and_limits() {
        let dir = std::env::temp_dir().join(format!("omnia-pl-limits-{}", uuid::Uuid::new_v4()));
        let svc = PlaylistService::new(&dir.join("playlists.db"), 2, 3).unwrap();

        let tracks: Vec<NewPlaylistTrack> = (1..=5)
            .map(|i| NewPlaylistTrack {
                title: format!("Track {i}"),
                url: format!("https://youtube.com/watch?v=id{i}"),
                uploader: "Artist".into(),
                duration: 100,
                thumbnail: None,
            })
            .collect();

        let res = svc.import_playlist("g1", "u1", "Imported", &tracks).unwrap();
        assert_eq!(res.imported_count, 3);
        assert_eq!(res.total_provided, 5);

        let page2 = svc
            .get_playlist_with_tracks("g1", "u1", "Imported", 2, 2)
            .unwrap()
            .unwrap();
        assert_eq!(page2.total_pages, 2);
        assert_eq!(page2.current_page, 2);
        assert_eq!(page2.tracks.len(), 1);
        assert_eq!(page2.tracks[0].position, 3);

        svc.create_playlist("g1", "u1", "Second").unwrap();
        assert!(svc.create_playlist("g1", "u1", "Third").is_err());

        let _ = fs::remove_dir_all(dir);
    }
}
