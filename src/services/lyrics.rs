use regex::Regex;
use reqwest::Client;
use serde::Deserialize;
use std::sync::LazyLock;
use std::time::Duration;
use tracing::{debug, info};
use url::Url;

const USER_AGENT: &str = "omnia-music/2.0";
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(6);
const NETEASE_SEARCH_URL: &str = "https://music.163.com/api/search/get";
const NETEASE_LYRIC_URL: &str = "https://music.163.com/api/song/lyric";
const LYRICSPLUS_URL: &str = "https://lyricsplus.binimum.org/v2/lyrics/get";
const LYRICS_OVH_BASE: &str = "https://api.lyrics.ovh/v1";

const NOISE_KEYWORDS: [&str; 24] = [
    "official music video",
    "music video",
    "official video",
    "lyric video",
    "official audio",
    "audio video",
    "video clip",
    "official",
    "video",
    "audio",
    "lyrics",
    "lyric",
    "lirik",
    "hd",
    "4k",
    "mv",
    "hq",
    "visualizer",
    "remastered",
    "live",
    "version",
    "edit",
    "explicit",
    "clean",
];

static PAREN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\([^)]*\)").unwrap());
static BRACKET_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[[^\]]*\]").unwrap());
static AMP_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+&\s+").unwrap());
static WS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
static FEAT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(feat|ft|featuring)\b.*").unwrap());
static VER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(v?\d+(\.\d+)?)\s*$").unwrap());
static END_DASH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*[-|]\s*$").unwrap());
static START_DASH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*[-|]\s*").unwrap());

static NOISE_REGEXES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    NOISE_KEYWORDS
        .iter()
        .map(|w| Regex::new(&format!(r"\b{}\b", regex::escape(w))).unwrap())
        .collect()
});

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LyricResult {
    pub track_name: Option<String>,
    pub artist_name: Option<String>,
    pub plain_lyrics: Option<String>,
    pub synced_lyrics: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NetEaseSearchResp {
    result: Option<NetEaseSearchResult>,
}

#[derive(Debug, Deserialize)]
struct NetEaseSearchResult {
    songs: Option<Vec<NetEaseSong>>,
}

#[derive(Debug, Deserialize)]
struct NetEaseSong {
    id: u64,
    name: Option<String>,
    artists: Option<Vec<NetEaseArtist>>,
}

#[derive(Debug, Deserialize)]
struct NetEaseArtist {
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NetEaseLyricResp {
    lrc: Option<NetEaseLrc>,
}

#[derive(Debug, Deserialize)]
struct NetEaseLrc {
    lyric: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LyricsPlusResp {
    metadata: Option<LyricsPlusMeta>,
    lyrics: Option<Vec<LyricsPlusLine>>,
}

#[derive(Debug, Deserialize)]
struct LyricsPlusMeta {
    title: Option<String>,
    artist: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LyricsPlusLine {
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LyricsOvhResp {
    lyrics: Option<String>,
}

pub fn clean_title(title: &str) -> String {
    if title.is_empty() {
        return String::new();
    }
    let mut cleaned = title.to_lowercase();
    cleaned = PAREN_RE.replace_all(&cleaned, "").into_owned();
    cleaned = BRACKET_RE.replace_all(&cleaned, "").into_owned();
    if let Some((first, _)) = cleaned.trim().split_once('|') {
        cleaned = first.to_string();
    }
    cleaned = AMP_RE.replace_all(&cleaned, " and ").into_owned();
    for rx in NOISE_REGEXES.iter() {
        cleaned = rx.replace_all(&cleaned, "").into_owned();
    }
    cleaned = cleaned.replace("//", "-");
    cleaned = WS_RE.replace_all(&cleaned, " ").trim().to_string();
    cleaned = FEAT_RE.replace_all(&cleaned, "").into_owned();
    cleaned = VER_RE.replace_all(&cleaned, "").into_owned();
    cleaned = END_DASH_RE.replace_all(&cleaned, "").into_owned();
    cleaned = START_DASH_RE.replace_all(&cleaned, "").into_owned();
    cleaned = WS_RE.replace_all(&cleaned, " ").trim().to_string();
    if cleaned.is_empty() {
        title.to_string()
    } else {
        cleaned
    }
}

fn extract_artist_track(clean_track: &str, clean_artist: &str) -> (String, String) {
    let artist = clean_artist
        .strip_suffix(" - topic")
        .unwrap_or(clean_artist)
        .trim();
    let artist = if artist == "unknown" { "" } else { artist };

    if let Some((lhs, rhs)) = clean_track.split_once(" - ") {
        let lhs = lhs.trim();
        let rhs = rhs.trim();
        if !lhs.is_empty() && !rhs.is_empty() {
            return (lhs.to_string(), rhs.to_string());
        }
    }

    (artist.to_string(), clean_track.trim().to_string())
}

fn has_lyrics(r: &LyricResult) -> bool {
    r.synced_lyrics
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || r.plain_lyrics
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
}

fn build_query(artist: &str, track: &str) -> String {
    if artist.is_empty() || track.contains(artist) {
        track.to_string()
    } else {
        format!("{artist} {track}")
    }
}

fn parse_lyricsplus(
    resp: LyricsPlusResp,
    fallback_track: &str,
    fallback_artist: &str,
) -> Option<LyricResult> {
    let lines: Vec<String> = resp
        .lyrics?
        .into_iter()
        .filter_map(|l| l.text)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let meta = resp.metadata;
    let track_name = meta
        .as_ref()
        .and_then(|m| m.title.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| Some(fallback_track.to_string()));
    let artist_name = meta
        .and_then(|m| m.artist)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (!fallback_artist.is_empty()).then(|| fallback_artist.to_string()));
    Some(LyricResult {
        track_name,
        artist_name,
        plain_lyrics: Some(lines.join("\n")),
        synced_lyrics: None,
    })
}

fn is_netease_instrumental(lrc: &str) -> bool {
    let trimmed = lrc.trim();
    trimmed.is_empty() || trimmed.contains("纯音乐，请欣赏")
}

#[derive(Debug, Clone)]
pub struct LyricsService {
    client: Client,
    base_url: String,
}

impl LyricsService {
    pub fn new(client: Client, base_url: impl Into<String>) -> Self {
        Self {
            client,
            base_url: base_url.into(),
        }
    }

    pub async fn search(
        &self,
        track_title: &str,
        artist_name: &str,
    ) -> Result<Option<LyricResult>, String> {
        let clean_track = clean_title(track_title);
        let clean_artist = clean_title(artist_name);
        let (artist, track) = extract_artist_track(&clean_track, &clean_artist);
        let query = build_query(&artist, &track);

        if let Some(res) = self.search_lrclib(&track, &artist, &query).await {
            info!("[LYRICS] hit via lrclib for \"{query}\"");
            return Ok(Some(res));
        }

        if let Some(res) = self.search_netease(&query).await {
            info!("[LYRICS] hit via netease for \"{query}\"");
            return Ok(Some(res));
        }

        if let Some(res) = self.search_lyricsplus(&track, &artist).await {
            info!("[LYRICS] hit via lyricsplus for \"{query}\"");
            return Ok(Some(res));
        }

        if let Some(res) = self.search_lyrics_ovh(&track, &artist).await {
            info!("[LYRICS] hit via lyrics.ovh for \"{query}\"");
            return Ok(Some(res));
        }

        Ok(None)
    }

    async fn fetch_lrclib(&self, endpoint: Url) -> Option<LyricResult> {
        let res = self
            .client
            .get(endpoint)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .timeout(PROVIDER_TIMEOUT)
            .send()
            .await
            .map_err(|e| debug!("[LYRICS:lrclib] request failed: {e}"))
            .ok()?;
        if !res.status().is_success() {
            debug!("[LYRICS:lrclib] HTTP {}", res.status().as_u16());
            return None;
        }
        let payload: Vec<LyricResult> = res
            .json()
            .await
            .map_err(|e| debug!("[LYRICS:lrclib] invalid JSON: {e}"))
            .ok()?;
        payload.into_iter().find(has_lyrics)
    }

    async fn search_lrclib(&self, track: &str, artist: &str, query: &str) -> Option<LyricResult> {
        let base = Url::parse(&self.base_url).ok()?;

        if !artist.is_empty() {
            if let Ok(mut endpoint) = base.join("/api/search") {
                {
                    let mut pairs = endpoint.query_pairs_mut();
                    pairs.append_pair("track_name", track);
                    pairs.append_pair("artist_name", artist);
                }
                if let Some(hit) = self.fetch_lrclib(endpoint).await {
                    return Some(hit);
                }
            }
        }

        let mut endpoint = base.join("/api/search").ok()?;
        endpoint.query_pairs_mut().append_pair("q", query);
        self.fetch_lrclib(endpoint).await
    }

    async fn search_netease(&self, query: &str) -> Option<LyricResult> {
        let mut search_url = Url::parse(NETEASE_SEARCH_URL).ok()?;
        {
            let mut pairs = search_url.query_pairs_mut();
            pairs.append_pair("s", query);
            pairs.append_pair("type", "1");
            pairs.append_pair("limit", "5");
        }

        let res = self
            .client
            .get(search_url)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .timeout(PROVIDER_TIMEOUT)
            .send()
            .await
            .map_err(|e| debug!("[LYRICS:netease] search failed: {e}"))
            .ok()?;
        if !res.status().is_success() {
            debug!("[LYRICS:netease] search HTTP {}", res.status().as_u16());
            return None;
        }

        let songs = res
            .json::<NetEaseSearchResp>()
            .await
            .map_err(|e| debug!("[LYRICS:netease] invalid search JSON: {e}"))
            .ok()?
            .result?
            .songs?;

        for song in songs.into_iter().take(3) {
            let mut lyric_url = Url::parse(NETEASE_LYRIC_URL).ok()?;
            {
                let mut pairs = lyric_url.query_pairs_mut();
                pairs.append_pair("id", &song.id.to_string());
                pairs.append_pair("lv", "1");
                pairs.append_pair("tv", "-1");
            }
            let Ok(lres) = self
                .client
                .get(lyric_url)
                .header(reqwest::header::USER_AGENT, USER_AGENT)
                .timeout(PROVIDER_TIMEOUT)
                .send()
                .await
            else {
                continue;
            };
            if !lres.status().is_success() {
                continue;
            }
            let Ok(ljson) = lres.json::<NetEaseLyricResp>().await else {
                continue;
            };
            let Some(lrc) = ljson.lrc.and_then(|l| l.lyric) else {
                continue;
            };
            if is_netease_instrumental(&lrc) {
                continue;
            }
            let artist_name = song.artists.and_then(|list| {
                let names: Vec<String> = list
                    .into_iter()
                    .filter_map(|a| a.name)
                    .filter(|s| !s.trim().is_empty())
                    .collect();
                (!names.is_empty()).then(|| names.join(", "))
            });
            return Some(LyricResult {
                track_name: song.name,
                artist_name,
                plain_lyrics: None,
                synced_lyrics: Some(lrc),
            });
        }
        None
    }

    async fn search_lyricsplus(&self, track: &str, artist: &str) -> Option<LyricResult> {
        let mut endpoint = Url::parse(LYRICSPLUS_URL).ok()?;
        {
            let mut pairs = endpoint.query_pairs_mut();
            pairs.append_pair("title", track);
            if !artist.is_empty() {
                pairs.append_pair("artist", artist);
            }
        }

        let res = self
            .client
            .get(endpoint)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .timeout(PROVIDER_TIMEOUT)
            .send()
            .await
            .map_err(|e| debug!("[LYRICS:lyricsplus] request failed: {e}"))
            .ok()?;
        if !res.status().is_success() {
            debug!("[LYRICS:lyricsplus] HTTP {}", res.status().as_u16());
            return None;
        }
        let payload: LyricsPlusResp = res
            .json()
            .await
            .map_err(|e| debug!("[LYRICS:lyricsplus] invalid JSON: {e}"))
            .ok()?;
        parse_lyricsplus(payload, track, artist)
    }

    async fn search_lyrics_ovh(&self, track: &str, artist: &str) -> Option<LyricResult> {
        if artist.is_empty() || track.is_empty() {
            return None;
        }
        let mut endpoint = Url::parse(LYRICS_OVH_BASE).ok()?;
        endpoint
            .path_segments_mut()
            .ok()?
            .push(artist)
            .push(track);

        let res = self
            .client
            .get(endpoint)
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .timeout(PROVIDER_TIMEOUT)
            .send()
            .await
            .map_err(|e| debug!("[LYRICS:ovh] request failed: {e}"))
            .ok()?;
        if !res.status().is_success() {
            debug!("[LYRICS:ovh] HTTP {}", res.status().as_u16());
            return None;
        }
        let lyrics = res
            .json::<LyricsOvhResp>()
            .await
            .map_err(|e| debug!("[LYRICS:ovh] invalid JSON: {e}"))
            .ok()?
            .lyrics?
            .replace("\r\n", "\n");
        if lyrics.trim().is_empty() {
            return None;
        }
        Some(LyricResult {
            track_name: Some(track.to_string()),
            artist_name: Some(artist.to_string()),
            plain_lyrics: Some(lyrics),
            synced_lyrics: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_title_strips_noise() {
        assert_eq!(
            clean_title("Welcome to the Black Parade (Official Music Video) [HD]"),
            "welcome to the black parade"
        );
        assert_eq!(
            clean_title("Song Title feat. Someone | Channel Name"),
            "song title"
        );
    }

    #[test]
    fn extract_artist_track_handles_youtube_patterns() {
        assert_eq!(
            extract_artist_track("bernadya - satu bulan", "juni records"),
            ("bernadya".into(), "satu bulan".into())
        );
        assert_eq!(
            extract_artist_track("satu bulan", "bernadya - topic"),
            ("bernadya".into(), "satu bulan".into())
        );
        assert_eq!(
            extract_artist_track("yellow", "unknown"),
            ("".into(), "yellow".into())
        );
    }

    #[test]
    fn parse_lyricsplus_extracts_lines_and_metadata() {
        let json = r#"{
            "metadata": {"title": "Satu Bulan", "artist": "Bernadya"},
            "lyrics": [{"text": "Belum ada satu bulan"}, {"text": "  "}, {"text": "Ku yakin"}]
        }"#;
        let parsed: LyricsPlusResp = serde_json::from_str(json).unwrap();
        let res = parse_lyricsplus(parsed, "fallback", "fallback").unwrap();
        assert_eq!(res.track_name.as_deref(), Some("Satu Bulan"));
        assert_eq!(res.artist_name.as_deref(), Some("Bernadya"));
        assert_eq!(
            res.plain_lyrics.as_deref(),
            Some("Belum ada satu bulan\nKu yakin")
        );
    }

    #[test]
    fn netease_instrumental_filtered() {
        assert!(is_netease_instrumental(""));
        assert!(is_netease_instrumental("[00:00.00]纯音乐，请欣赏"));
        assert!(!is_netease_instrumental("[00:01.00]Look at the stars"));
    }
}
