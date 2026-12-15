use regex::Regex;
use std::fmt;
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YoutubeErrorKind {
    TrackUnavailable,
    ServiceUnavailable,
    Unknown,
}

impl YoutubeErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TrackUnavailable => "track_unavailable",
            Self::ServiceUnavailable => "service_unavailable",
            Self::Unknown => "unknown",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::ServiceUnavailable => "Akses layanan / cookies / PO token",
            Self::TrackUnavailable => "Pembatasan lagu",
            Self::Unknown => "Tidak diketahui",
        }
    }
}

#[derive(Debug, Clone)]
pub struct YoutubeError {
    pub message: String,
    pub kind: YoutubeErrorKind,
    pub stdout: String,
    pub stderr: String,
}

impl fmt::Display for YoutubeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for YoutubeError {}

static TRACK_UNAVAILABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)video (?:is )?unavailable|",
        r"this (?:video|content) (?:isn't|is not) available|",
        r"has been removed|",
        r"removed by (?:the )?uploader|",
        r"account associated with this video has been terminated|",
        r"private video|",
        r"not available in your (?:country|location)|",
        r"uploader has not made .* available|",
        r"geo(?:graphically)?[ -]?restricted|",
        r"copyright grounds|",
        r"blocked .* copyright|",
        r"age[ -]?restricted|",
        r"confirm your age|",
        r"members?[ -]?only|",
        r"join this channel|",
        r"requires payment|",
        r"paid content|",
        r"premium[ -]?only|",
        r"music premium|",
        r"drm[ -]?protected|",
        r"not available on this app|",
        r"unsupported url|",
        r"invalid (?:youtube )?(?:url|video id)|",
        r"incomplete youtube id|",
        r"premiere|",
        r"live event will begin|",
        r"scheduled to (?:begin|start)"
    ))
    .expect("valid track unavailable regex")
});

static SERVICE_UNAVAILABLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)po[ -]?token|",
        r"pot provider|",
        r"proof of origin|",
        r"bgutil|",
        r"cookies? (?:are |have )?(?:expired|invalid|corrupt|no longer valid)|",
        r"cookies?.*(?:rotated|need to be refreshed)|",
        r"refresh your cookies|",
        r"failed to (?:load|parse|read|copy|decrypt) cookies?|",
        r"cookie (?:file|database).*(?:missing|not found|does not exist|failed|error)|",
        r"sign in to confirm (?:that )?you're not a bot|",
        r"use --cookies(?:-from-browser)?|",
        r"unable to extract|",
        r"failed to extract|",
        r"player response|",
        r"nsig extraction|",
        r"signature extraction|",
        r"no supported javascript runtime|",
        r"javascript runtime.*(?:missing|not found)|",
        r"innertube|",
        r"extractor.*(?:broken|failed)|",
        r"only images are available|",
        r"http error 40[13]|",
        r"status code 40[13]|",
        r"server returned 40[13]|",
        r"too many requests|",
        r"http error 429|",
        r"status code 429|",
        r"server returned 429|",
        r"econnreset|etimedout|eai_again|enotfound|getaddrinfo|name resolution|network is unreachable"
    ))
    .expect("valid service unavailable regex")
});

static TRACK_FORMAT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)requested format is not available|no video formats found|http error 404|status code 404|server returned 404")
        .expect("valid track format regex")
});

pub fn classify_youtube_text(raw: &str) -> YoutubeErrorKind {
    let text = raw.replace(['\u{2018}', '\u{2019}'], "'").to_lowercase();
    if TRACK_UNAVAILABLE_RE.is_match(&text) {
        return YoutubeErrorKind::TrackUnavailable;
    }
    if SERVICE_UNAVAILABLE_RE.is_match(&text) {
        return YoutubeErrorKind::ServiceUnavailable;
    }
    if TRACK_FORMAT_RE.is_match(&text) {
        return YoutubeErrorKind::TrackUnavailable;
    }
    YoutubeErrorKind::Unknown
}

pub fn create_youtube_error(operation: &str, stdout: &str, stderr: &str, message: &str) -> YoutubeError {
    let combined = format!("{stdout}\n{stderr}").trim().to_string();
    let detail = if combined.is_empty() {
        if message.is_empty() {
            "unknown error".to_string()
        } else {
            message.to_string()
        }
    } else {
        combined
    };
    let kind = classify_youtube_text(&detail);
    let trimmed: String = detail.chars().take(1000).collect();
    YoutubeError {
        message: format!("yt-dlp {operation} failed: {trimmed}"),
        kind,
        stdout: stdout.to_string(),
        stderr: stderr.to_string(),
    }
}

pub fn create_youtube_service_error(message: impl Into<String>) -> YoutubeError {
    YoutubeError {
        message: message.into(),
        kind: YoutubeErrorKind::ServiceUnavailable,
        stdout: String::new(),
        stderr: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_track_unavailable() {
        let cases = [
            "ERROR: [youtube] abc: Video unavailable. This video has been removed by the uploader",
            "ERROR: [youtube] abc: The uploader has not made this video available in your country",
            "ERROR: [youtube] abc: This video contains content from Disney, who has blocked it in your country on copyright grounds",
            "ERROR: [youtube] abc: This video is DRM protected",
            "ERROR: [youtube] abc: Sign in to confirm your age",
            "ERROR: [youtube] abc: Requested format is not available",
            "ERROR: Unsupported URL: https://youtube.com/not-a-video",
            "ERROR: Server returned 404 Not Found",
        ];
        for c in cases {
            assert_eq!(classify_youtube_text(c), YoutubeErrorKind::TrackUnavailable, "{c}");
        }
    }

    #[test]
    fn classifies_service_unavailable() {
        let cases = [
            "ERROR: [youtube] abc: Sign in to confirm you\u{2019}re not a bot. Use --cookies-from-browser",
            "ERROR: PO Token Provider returned no token",
            "ERROR: failed to load cookies from /app/config/cookies.txt",
            "ERROR: [youtube] abc: nsig extraction failed",
            "ERROR: Server returned 403 Forbidden from googlevideo.com",
            "WARNING: No supported JavaScript runtime. ERROR: Requested format is not available",
        ];
        for c in cases {
            assert_eq!(classify_youtube_text(c), YoutubeErrorKind::ServiceUnavailable, "{c}");
        }
    }

    #[test]
    fn classifies_unknown() {
        assert_eq!(
            classify_youtube_text("ffmpeg exited with code 1: Unknown encoder libopus"),
            YoutubeErrorKind::Unknown
        );
    }
}
