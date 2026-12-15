use regex::Regex;
use reqwest::Client;
use serde_json::Value;
use std::sync::LazyLock;
use std::time::Duration;
use url::Url;

static SPOTIFY_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https?://open\.spotify\.com/(?:intl-[a-z-]+/)?(track|playlist|album)/([a-zA-Z0-9]+)")
        .expect("valid spotify regex")
});

static APPLE_MUSIC_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^https?://music\.apple\.com/[a-z]{2}/(song|album|playlist)/[^?#]+")
        .expect("valid apple regex")
});

static NEXT_DATA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<script[^>]+id=["']__NEXT_DATA__["'][^>]*>([\s\S]*?)</script>"#)
        .expect("valid next data regex")
});

static TITLE_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<title[^>]*>([\s\S]*?)</title>").expect("valid title tag regex")
});

static LD_JSON_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)<script[^>]+type=["']application/ld\+json["'][^>]*>([\s\S]*?)</script>"#)
        .expect("valid ld+json regex")
});

static SONG_BY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(.+?)\s+by\s+(.+?)\s+on\s+Apple Music").expect("valid song by regex")
});

static HTML_HEX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)&#x([0-9a-f]+);").expect("valid hex entity regex"));
static HTML_DEC_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"&#(\d+);").expect("valid dec entity regex"));

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalProvider {
    Spotify,
    AppleMusic,
}

impl ExternalProvider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Spotify => "spotify",
            Self::AppleMusic => "apple_music",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedExternalUrl {
    pub provider: ExternalProvider,
    pub kind: String,
    pub id: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalTrackItem {
    pub title: String,
    pub artist: String,
    pub query: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalResolveResult {
    Single {
        provider: ExternalProvider,
        title: String,
        queries: Vec<String>,
    },
    Playlist {
        provider: ExternalProvider,
        playlist_title: String,
        tracks: Vec<ExternalTrackItem>,
    },
}

fn decode_html_entities(input: &str) -> String {
    let s = input
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">");
    let s = HTML_HEX_RE.replace_all(&s, |caps: &regex::Captures<'_>| {
        u32::from_str_radix(&caps[1], 16)
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string())
            .unwrap_or_else(|| caps[0].to_string())
    });
    HTML_DEC_RE
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            caps[1]
                .parse::<u32>()
                .ok()
                .and_then(char::from_u32)
                .map(|c| c.to_string())
                .unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned()
}

fn extract_meta(html: &str, property: &str) -> String {
    let escaped = regex::escape(property);
    let p1 = format!(
        r#"(?i)<meta[^>]+(?:property|name)=["']{escaped}["'][^>]+content=["']([^"']+)["']"#
    );
    let p2 = format!(
        r#"(?i)<meta[^>]+content=["']([^"']+)["'][^>]+(?:property|name)=["']{escaped}["']"#
    );
    for pat in [p1, p2] {
        if let Ok(re) = Regex::new(&pat)
            && let Some(caps) = re.captures(html)
        {
            return decode_html_entities(caps[1].trim());
        }
    }
    String::new()
}

pub fn parse_external_music_url(input: &str) -> Option<ParsedExternalUrl> {
    let trimmed = input.trim();
    if let Some(caps) = SPOTIFY_URL_RE.captures(trimmed) {
        return Some(ParsedExternalUrl {
            provider: ExternalProvider::Spotify,
            kind: caps[1].to_lowercase(),
            id: Some(caps[2].to_string()),
            url: trimmed.to_string(),
        });
    }

    if let Some(caps) = APPLE_MUSIC_URL_RE.captures(trimmed) {
        let mut kind = caps[1].to_lowercase();
        if kind == "album"
            && let Ok(parsed) = Url::parse(trimmed)
            && parsed.query_pairs().any(|(k, _)| k == "i")
        {
            kind = "song".to_string();
        }
        return Some(ParsedExternalUrl {
            provider: ExternalProvider::AppleMusic,
            kind,
            id: None,
            url: trimmed.to_string(),
        });
    }

    None
}

pub fn is_external_music_url(input: &str) -> bool {
    parse_external_music_url(input).is_some()
}

pub fn extract_spotify_embed_tracks(html: &str) -> (String, Vec<ExternalTrackItem>) {
    let Some(caps) = NEXT_DATA_RE.captures(html) else {
        return (String::new(), Vec::new());
    };
    let Ok(data) = serde_json::from_str::<Value>(&caps[1]) else {
        return (String::new(), Vec::new());
    };
    let entity = &data["props"]["pageProps"]["state"]["data"]["entity"];
    let title = entity["name"]
        .as_str()
        .or_else(|| entity["title"].as_str())
        .unwrap_or("")
        .to_string();
    let tracks = entity["trackList"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let track_title = item["title"].as_str()?.trim().to_string();
                    if track_title.is_empty() {
                        return None;
                    }
                    let artist = item["subtitle"].as_str().unwrap_or("").trim().to_string();
                    let query = if artist.is_empty() {
                        track_title.clone()
                    } else {
                        format!("{track_title} {artist}")
                    };
                    Some(ExternalTrackItem {
                        title: track_title,
                        artist,
                        query,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    (title, tracks)
}

pub fn extract_apple_music_metadata(
    html: &str,
    kind: &str,
    max_playlist_tracks: usize,
) -> Result<ExternalResolveResult, String> {
    let og_title = extract_meta(html, "og:title");
    let title_tag = TITLE_TAG_RE
        .captures(html)
        .map(|c| decode_html_entities(c[1].trim()))
        .unwrap_or_default();

    if kind == "song" {
        if let Some(caps) = SONG_BY_RE.captures(&title_tag) {
            let title = caps[1].trim().to_string();
            let artist = caps[2].trim().to_string();
            return Ok(ExternalResolveResult::Single {
                provider: ExternalProvider::AppleMusic,
                queries: vec![format!("{title} {artist}")],
                title,
            });
        }

        let suffix_re = Regex::new(r"(?i)\s+on\s+Apple Music$").expect("valid suffix regex");
        let clean = suffix_re.replace(&og_title, "").trim().to_string();
        let clean_title = if clean.is_empty() { title_tag } else { clean };
        if clean_title.is_empty() {
            return Err("Gagal membaca metadata lagu Apple Music.".into());
        }
        return Ok(ExternalResolveResult::Single {
            provider: ExternalProvider::AppleMusic,
            queries: vec![clean_title.clone()],
            title: clean_title,
        });
    }

    for caps in LD_JSON_RE.captures_iter(html) {
        if let Ok(parsed) = serde_json::from_str::<Value>(&caps[1]) {
            let items = parsed["track"]
                .as_array()
                .or_else(|| parsed["tracks"].as_array());
            if let Some(items) = items
                && !items.is_empty()
            {
                let default_artist = parsed["byArtist"]["name"].as_str().unwrap_or("");
                let tracks: Vec<ExternalTrackItem> = items
                    .iter()
                    .filter_map(|item| {
                        let track_title = item["name"].as_str()?.trim().to_string();
                        if track_title.is_empty() {
                            return None;
                        }
                        let artist = item["byArtist"]["name"]
                            .as_str()
                            .unwrap_or(default_artist)
                            .trim()
                            .to_string();
                        let query = if artist.is_empty() {
                            track_title.clone()
                        } else {
                            format!("{track_title} {artist}")
                        };
                        Some(ExternalTrackItem {
                            title: track_title,
                            artist,
                            query,
                        })
                    })
                    .take(max_playlist_tracks)
                    .collect();

                if !tracks.is_empty() {
                    let playlist_title = parsed["name"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| (!og_title.is_empty()).then_some(og_title.clone()))
                        .unwrap_or_else(|| "Apple Music Playlist".to_string());
                    return Ok(ExternalResolveResult::Playlist {
                        provider: ExternalProvider::AppleMusic,
                        playlist_title,
                        tracks,
                    });
                }
            }
        }
    }

    let suffix_re = Regex::new(r"(?i)\s+on\s+Apple Music$").expect("valid suffix regex");
    let fallback_title = suffix_re.replace(&og_title, "").trim().to_string();
    if !fallback_title.is_empty() {
        return Ok(ExternalResolveResult::Single {
            provider: ExternalProvider::AppleMusic,
            queries: vec![fallback_title.clone()],
            title: fallback_title,
        });
    }

    Err("Gagal membaca metadata Apple Music.".into())
}

pub async fn resolve_external_music_url(
    client: &Client,
    url: &str,
    max_playlist_tracks: usize,
) -> Result<Option<ExternalResolveResult>, String> {
    let Some(parsed) = parse_external_music_url(url) else {
        return Ok(None);
    };

    match parsed.provider {
        ExternalProvider::Spotify => {
            let id = parsed.id.as_deref().unwrap_or_default();
            if parsed.kind == "track" {
                let embed_url = format!("https://open.spotify.com/embed/track/{id}");
                if let Ok(res) = client
                    .get(&embed_url)
                    .header("User-Agent", USER_AGENT)
                    .header("Accept-Language", "en-US,en;q=0.9")
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                    && res.status().is_success()
                    && let Ok(html) = res.text().await
                {
                    let (title, tracks) = extract_spotify_embed_tracks(&html);
                    if let Some(first) = tracks.into_iter().next() {
                        return Ok(Some(ExternalResolveResult::Single {
                            provider: ExternalProvider::Spotify,
                            title: first.title,
                            queries: vec![first.query],
                        }));
                    }
                    if !title.is_empty() {
                        return Ok(Some(ExternalResolveResult::Single {
                            provider: ExternalProvider::Spotify,
                            queries: vec![title.clone()],
                            title,
                        }));
                    }
                }

                let mut oembed_url = Url::parse("https://open.spotify.com/oembed")
                    .map_err(|e| e.to_string())?;
                oembed_url.query_pairs_mut().append_pair("url", &parsed.url);
                if let Ok(res) = client
                    .get(oembed_url)
                    .header("User-Agent", USER_AGENT)
                    .header("Accept-Language", "en-US,en;q=0.9")
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                    && res.status().is_success()
                    && let Ok(json) = res.json::<Value>().await
                    && let Some(title) = json["title"].as_str()
                    && !title.is_empty()
                {
                    return Ok(Some(ExternalResolveResult::Single {
                        provider: ExternalProvider::Spotify,
                        title: title.to_string(),
                        queries: vec![title.to_string()],
                    }));
                }

                return Err("Gagal membaca metadata track Spotify.".into());
            }

            let embed_url = format!("https://open.spotify.com/embed/{}/{id}", parsed.kind);
            let res = client
                .get(&embed_url)
                .header("User-Agent", USER_AGENT)
                .header("Accept-Language", "en-US,en;q=0.9")
                .timeout(Duration::from_secs(12))
                .send()
                .await
                .map_err(|e| format!("Gagal mengakses Spotify: {e}"))?;
            if !res.status().is_success() {
                return Err(format!("Spotify mengembalikan HTTP {}.", res.status().as_u16()));
            }
            let html = res
                .text()
                .await
                .map_err(|e| format!("Gagal membaca respon Spotify: {e}"))?;
            let (title, mut tracks) = extract_spotify_embed_tracks(&html);
            if tracks.is_empty() {
                return Err("Tidak ada lagu yang ditemukan di playlist/album Spotify tersebut.".into());
            }
            tracks.truncate(max_playlist_tracks);
            Ok(Some(ExternalResolveResult::Playlist {
                provider: ExternalProvider::Spotify,
                playlist_title: if title.is_empty() {
                    "Spotify Playlist".to_string()
                } else {
                    title
                },
                tracks,
            }))
        }
        ExternalProvider::AppleMusic => {
            let res = client
                .get(&parsed.url)
                .header("User-Agent", USER_AGENT)
                .header("Accept-Language", "en-US,en;q=0.9")
                .timeout(Duration::from_secs(12))
                .send()
                .await
                .map_err(|e| format!("Gagal mengakses Apple Music: {e}"))?;
            if !res.status().is_success() {
                return Err(format!("Apple Music mengembalikan HTTP {}.", res.status().as_u16()));
            }
            let html = res
                .text()
                .await
                .map_err(|e| format!("Gagal membaca respon Apple Music: {e}"))?;
            extract_apple_music_metadata(&html, &parsed.kind, max_playlist_tracks).map(Some)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spotify_and_apple_urls() {
        let sp = parse_external_music_url("https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC").unwrap();
        assert_eq!(sp.provider, ExternalProvider::Spotify);
        assert_eq!(sp.kind, "track");
        assert_eq!(sp.id.as_deref(), Some("4uLU6hMCjMI75M1A2tKUQC"));

        let am = parse_external_music_url("https://music.apple.com/us/album/foo/123?i=456").unwrap();
        assert_eq!(am.provider, ExternalProvider::AppleMusic);
        assert_eq!(am.kind, "song");
    }

    #[test]
    fn extracts_spotify_next_data() {
        let html = r#"<html><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"state":{"data":{"entity":{"name":"My List","trackList":[{"title":"Helena","subtitle":"My Chemical Romance"}]}}}}}}</script></html>"#;
        let (title, tracks) = extract_spotify_embed_tracks(html);
        assert_eq!(title, "My List");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].query, "Helena My Chemical Romance");
    }

    #[test]
    fn extracts_apple_song_title_tag() {
        let html = r#"<html><head><title>Creep by Radiohead on Apple Music</title></head></html>"#;
        let res = extract_apple_music_metadata(html, "song", 100).unwrap();
        assert_eq!(
            res,
            ExternalResolveResult::Single {
                provider: ExternalProvider::AppleMusic,
                title: "Creep".into(),
                queries: vec!["Creep Radiohead".into()],
            }
        );
    }
}
