use regex::Regex;
use reqwest::Client;
use serde::Deserialize;
use std::sync::LazyLock;
use std::time::Duration;
use url::Url;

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

        let base = Url::parse(&self.base_url).map_err(|e| format!("Invalid LRCLIB URL: {e}"))?;
        let mut endpoint = base
            .join("/api/search")
            .map_err(|e| format!("Invalid LRCLIB path: {e}"))?;
        {
            let mut pairs = endpoint.query_pairs_mut();
            pairs.append_pair("track_name", &clean_track);
            if !clean_artist.is_empty() && clean_artist != "unknown" {
                pairs.append_pair("artist_name", &clean_artist);
            }
        }

        let res = self
            .client
            .get(endpoint)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| format!("LRCLIB request failed: {e}"))?;
        if !res.status().is_success() {
            return Err(format!("LRCLIB returned HTTP {}", res.status().as_u16()));
        }

        let payload: Vec<LyricResult> = res
            .json()
            .await
            .map_err(|e| format!("LRCLIB invalid JSON: {e}"))?;
        Ok(payload.into_iter().next())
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
}
