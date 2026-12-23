use regex::Regex;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

static TITLE_NOISE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*[\(\[][^\)\]]*\b(official|music video|lyrics?|audio|visuali[sz]er|mv|hd|4k)\b[^\)\]]*[\)\]]")
        .expect("valid title noise regex")
});

static TRANSIENT_NETWORK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)aborted|network|socket|websocket|econnreset|etimedout|eai_again|enotfound|ecanceled|gateway|connect|disconnect|getaddrinfo|name resolution|googlevideo")
        .expect("valid network regex")
});

pub fn format_duration(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes:02}:{secs:02}")
    }
}

pub fn truncate(value: &str, max: usize) -> String {
    if value.is_empty() || max == 0 {
        return String::new();
    }
    let count = value.chars().count();
    if count <= max {
        return value.to_string();
    }
    if max <= 3 {
        return value.chars().take(max).collect();
    }
    let prefix: String = value.chars().take(max - 3).collect();
    format!("{prefix}...")
}

pub fn display_title(title: &str) -> String {
    let cleaned = TITLE_NOISE_RE.replace_all(title, "").trim().to_string();
    if cleaned.is_empty() {
        title.to_string()
    } else {
        cleaned
    }
}

pub fn format_progress(elapsed: f64, total: u64) -> String {
    let elapsed_secs = elapsed.max(0.0).floor() as u64;
    if total == 0 {
        return format!("`{}` • LIVE", format_duration(elapsed_secs));
    }
    format!(
        "`{}/{}`",
        format_duration(elapsed_secs.min(total)),
        format_duration(total)
    )
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn now_unix_plus(ms: u64) -> u64 {
    (now_unix_ms() + ms) / 1000
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    let mut size = bytes as f64 / 1024.0;
    let mut unit_index = 0;
    while size >= 1024.0 && unit_index < UNITS.len() - 1 {
        size /= 1024.0;
        unit_index += 1;
    }
    if size >= 10.0 {
        format!("{size:.1} {}", UNITS[unit_index])
    } else {
        format!("{size:.2} {}", UNITS[unit_index])
    }
}

pub fn is_transient_network_error(text: &str) -> bool {
    TRANSIENT_NETWORK_RE.is_match(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_duration_cases() {
        assert_eq!(format_duration(0), "00:00");
        assert_eq!(format_duration(65), "01:05");
        assert_eq!(format_duration(3661), "01:01:01");
    }

    #[test]
    fn truncate_unicode_safe() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello world", 8), "hello...");
        assert_eq!(truncate("🎵🎶🎸🎹🥁", 4), "🎵...");
    }

    #[test]
    fn display_title_strips_noise() {
        assert_eq!(
            display_title("My Chemical Romance - Helena (Official Music Video)"),
            "My Chemical Romance - Helena"
        );
        assert_eq!(display_title("Official Audio"), "Official Audio");
    }

    #[test]
    fn format_progress_cases() {
        assert_eq!(format_progress(12.0, 0), "`00:12` • LIVE");
        assert_eq!(format_progress(-5.0, 60), "`00:00/01:00`");
        assert_eq!(format_progress(30.0, 60), "`00:30/01:00`");
        assert_eq!(format_progress(90.0, 60), "`01:00/01:00`");
        assert_eq!(format_progress(3661.0, 7200), "`01:01:01/02:00:00`");
    }

    #[test]
    fn format_bytes_cases() {
        assert_eq!(format_bytes(500), "500 B");
        assert_eq!(format_bytes(1024), "1.00 KB");
        assert_eq!(format_bytes(10 * 1024 * 1024), "10.0 MB");
    }

    #[test]
    fn transient_network_detection() {
        assert!(is_transient_network_error("ECONNRESET on socket"));
        assert!(!is_transient_network_error("Invalid playlist position"));
    }
}
