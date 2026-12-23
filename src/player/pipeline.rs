use crate::config::Config;
use crate::services::youtube_errors::{YoutubeError, create_youtube_error};
use crate::services::ytdlp::{
    Track, build_youtube_client_candidates, is_retryable_youtube_client_error,
};
use crate::utils::format::{now_unix_ms, truncate};
use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use songbird::input::codecs::{get_codec_registry, get_probe};
use songbird::input::{ChildContainer, File, HttpRequest, Input, RawAdapter};
use symphonia::core::io::{MediaSource, ReadOnlySource};
use url::Url;
use std::collections::HashMap;
use std::io::{Cursor, Read, Result as IoResult, Seek, SeekFrom};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const CROSSFADE_DURATION_SECONDS: u64 = 3;
pub const CROSSFADE_FADE_IN_DURATION_SECONDS: u64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMode {
    Local,
    Url,
    Stdin,
}

struct PrefixedChildReader {
    prefix: Cursor<Vec<u8>>,
    inner: ChildContainer,
}

impl Read for PrefixedChildReader {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        let n = self.prefix.read(buf)?;
        if n > 0 {
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

impl Seek for PrefixedChildReader {
    fn seek(&mut self, _pos: SeekFrom) -> IoResult<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "stream is not seekable",
        ))
    }
}

impl MediaSource for PrefixedChildReader {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

pub fn build_http_headers(track: &Track) -> String {
    let mut headers: HashMap<String, String> = track.http_headers.clone().unwrap_or_default();

    if let Some(wp) = track.webpage_url.as_deref()
        && (wp.starts_with("http://") || wp.starts_with("https://"))
    {
        headers
            .entry("Referer".to_string())
            .or_insert_with(|| wp.to_string());
    }
    headers
        .entry("Origin".to_string())
        .or_insert_with(|| "https://www.youtube.com".to_string());
    headers.entry("User-Agent".to_string()).or_insert_with(|| {
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36"
            .to_string()
    });

    let mut entries: Vec<(String, String)> = headers
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    entries
        .into_iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect::<Vec<_>>()
        .join("")
}

fn build_http_header_map(track: &Track) -> HeaderMap {
    let mut map = HeaderMap::new();
    let mut raw: HashMap<String, String> = track.http_headers.clone().unwrap_or_default();
    let is_mobile_ua = raw
        .get("User-Agent")
        .is_some_and(|ua| ua.starts_with("com.google."));
    if !is_mobile_ua {
        if let Some(wp) = track.webpage_url.as_deref()
            && (wp.starts_with("http://") || wp.starts_with("https://"))
        {
            raw.entry("Referer".to_string())
                .or_insert_with(|| wp.to_string());
        }
        raw.entry("Origin".to_string())
            .or_insert_with(|| "https://www.youtube.com".to_string());
        raw.entry("User-Agent".to_string()).or_insert_with(|| {
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36"
                .to_string()
        });
    }
    for (k, v) in raw {
        if v.is_empty() {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            map.insert(name, val);
        }
    }
    map
}

pub fn extract_content_length(url: &str) -> Option<u64> {
    let parsed = Url::parse(url).ok()?;
    for (k, v) in parsed.query_pairs() {
        if k == "clen"
            && let Ok(n) = v.parse::<u64>()
            && n > 0
        {
            return Some(n);
        }
    }
    None
}

pub fn is_hls_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains(".m3u8") || lower.contains("manifest.googlevideo.com")
}

pub fn build_yt_dlp_pipe_args(
    config: &Config,
    track: &Track,
    youtube_args_override: Option<&str>,
) -> Vec<String> {
    let target = track
        .webpage_url
        .as_deref()
        .or(track.url.as_deref())
        .or(track.search_query.as_deref())
        .unwrap_or(track.title.as_str());

    let mut args = vec![
        "--default-search".into(),
        config.default_search_platform.clone(),
        "--no-warnings".into(),
        "--no-progress".into(),
        "--no-playlist".into(),
        "-f".into(),
        "bestaudio/best".into(),
        "--socket-timeout".into(),
        "15".into(),
        "-o".into(),
        "-".into(),
        target.to_string(),
    ];

    if let Some(yt) = youtube_args_override
        && !yt.is_empty()
    {
        args.push("--extractor-args".into());
        args.push(yt.to_string());
    }
    if !config.yt_dlp_pot_provider_args.is_empty() {
        args.push("--extractor-args".into());
        args.push(config.yt_dlp_pot_provider_args.clone());
    }
    if !config.yt_dlp_cookies_file.is_empty() {
        args.push("--cookies".into());
        args.push(config.yt_dlp_cookies_file.clone());
    }
    args
}

pub fn build_ffmpeg_args_for_input(
    track: &Track,
    input_mode: InputMode,
    fade_in: bool,
) -> Vec<String> {
    let headers = if input_mode == InputMode::Url {
        build_http_headers(track)
    } else {
        String::new()
    };

    let mut args = vec![
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-threads".into(),
        "2".into(),
    ];

    if input_mode == InputMode::Local {
        args.extend([
            "-fflags".into(),
            "+genpts".into(),
            "-probesize".into(),
            "2M".into(),
            "-analyzeduration".into(),
            "2M".into(),
        ]);
    } else if input_mode == InputMode::Url {
        args.extend([
            "-fflags".into(),
            "+discardcorrupt+genpts".into(),
            "-probesize".into(),
            "2M".into(),
            "-analyzeduration".into(),
            "2M".into(),
        ]);
    } else {
        args.extend([
            "-fflags".into(),
            "+discardcorrupt+genpts".into(),
            "-probesize".into(),
            "8M".into(),
            "-analyzeduration".into(),
            "5M".into(),
        ]);
    }

    if track.seek_seconds > 0 {
        args.push("-ss".into());
        args.push(track.seek_seconds.to_string());
    }

    if input_mode == InputMode::Url {
        args.extend([
            "-reconnect".into(),
            "1".into(),
            "-reconnect_streamed".into(),
            "1".into(),
            "-reconnect_on_network_error".into(),
            "1".into(),
            "-reconnect_on_http_error".into(),
            "4xx,5xx".into(),
            "-reconnect_delay_max".into(),
            "5".into(),
        ]);
    }

    if !headers.is_empty() {
        args.push("-headers".into());
        args.push(headers);
    }

    let input_arg = match input_mode {
        InputMode::Stdin => "pipe:0".to_string(),
        InputMode::Local => track
            .local_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        InputMode::Url => track.stream_url.clone().unwrap_or_default(),
    };

    let mut af_filter = "aresample=async=1:min_hard_comp=0.100:first_pts=0".to_string();
    if fade_in {
        af_filter.push_str(&format!(
            ",afade=t=in:ss=0:d={CROSSFADE_FADE_IN_DURATION_SECONDS}"
        ));
    }

    args.extend([
        "-i".into(),
        input_arg,
        "-vn".into(),
        "-sn".into(),
        "-dn".into(),
        "-map".into(),
        "a?".into(),
        "-af".into(),
        af_filter,
        "-f".into(),
        "f32le".into(),
        "-ar".into(),
        "48000".into(),
        "-ac".into(),
        "2".into(),
        "pipe:1".into(),
    ]);

    args
}

pub fn build_crossfade_ffmpeg_args(
    current: &Track,
    next: &Track,
    current_position: f64,
) -> Vec<String> {
    let mut args = vec![
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-fflags".into(),
        "+discardcorrupt+genpts".into(),
        "-probesize".into(),
        "32M".into(),
        "-analyzeduration".into(),
        "15M".into(),
    ];

    if current_position > 0.0 {
        args.push("-ss".into());
        args.push(format!("{current_position:.3}"));
    }
    args.push("-t".into());
    args.push(CROSSFADE_DURATION_SECONDS.to_string());

    if current.local_path.is_none() {
        let headers = build_http_headers(current);
        if !headers.is_empty() {
            args.push("-headers".into());
            args.push(headers);
        }
        args.extend([
            "-reconnect".into(),
            "1".into(),
            "-reconnect_streamed".into(),
            "1".into(),
            "-reconnect_on_network_error".into(),
            "1".into(),
            "-reconnect_on_http_error".into(),
            "4xx,5xx".into(),
            "-reconnect_delay_max".into(),
            "5".into(),
        ]);
    }
    args.push("-i".into());
    args.push(
        current
            .local_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| current.stream_url.clone())
            .unwrap_or_default(),
    );

    args.extend([
        "-fflags".into(),
        "+discardcorrupt+genpts".into(),
        "-probesize".into(),
        "32M".into(),
        "-analyzeduration".into(),
        "15M".into(),
    ]);

    if next.local_path.is_none() {
        let headers = build_http_headers(next);
        if !headers.is_empty() {
            args.push("-headers".into());
            args.push(headers);
        }
        args.extend([
            "-reconnect".into(),
            "1".into(),
            "-reconnect_streamed".into(),
            "1".into(),
            "-reconnect_on_network_error".into(),
            "1".into(),
            "-reconnect_on_http_error".into(),
            "4xx,5xx".into(),
            "-reconnect_delay_max".into(),
            "5".into(),
        ]);
    }
    args.push("-i".into());
    args.push(
        next.local_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| next.stream_url.clone())
            .unwrap_or_default(),
    );

    args.extend([
        "-filter_complex".into(),
        format!("[0:a][1:a]acrossfade=d={CROSSFADE_DURATION_SECONDS}:c1=tri:c2=tri[out]"),
        "-map".into(),
        "[out]".into(),
        "-f".into(),
        "f32le".into(),
        "-ar".into(),
        "48000".into(),
        "-ac".into(),
        "2".into(),
        "pipe:1".into(),
    ]);
    args
}

fn spawn_stderr_collector(pipe: Option<std::process::ChildStderr>) -> Arc<Mutex<String>> {
    let buf = Arc::new(Mutex::new(String::new()));
    if let Some(mut stderr) = pipe {
        let target = Arc::clone(&buf);
        std::thread::spawn(move || {
            let mut tmp = [0u8; 2048];
            loop {
                match stderr.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&tmp[..n]);
                        if let Ok(mut g) = target.lock() {
                            if g.len() < 4096 {
                                g.push_str(&chunk);
                            }
                        }
                    }
                }
            }
        });
    }
    buf
}

fn kill_and_wait_all(children: &mut [Child]) {
    for c in children.iter_mut() {
        let _ = c.kill();
    }
    for c in children.iter_mut().rev() {
        let _ = c.wait();
    }
}

fn probe_first_audio_bytes(
    mut ffmpeg: Child,
    source: Option<Child>,
    ffmpeg_err: Arc<Mutex<String>>,
    source_err: Arc<Mutex<String>>,
) -> Result<Input, YoutubeError> {
    let Some(mut stdout) = ffmpeg.stdout.take() else {
        let mut children: Vec<Child> = source.into_iter().collect();
        children.push(ffmpeg);
        kill_and_wait_all(&mut children);
        return Err(create_youtube_error(
            "pipeline",
            "",
            "",
            "ffmpeg missing stdout pipe",
        ));
    };

    // Read an initial chunk (at least 4 bytes = 1 mono/half-stereo sample) to verify
    // the pipeline actually produces PCM data before handing it to Songbird.
    let mut first = vec![0u8; 4096];
    let mut filled = 0;
    while filled < 64 {
        match stdout.read(&mut first[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                ffmpeg.stdout = Some(stdout);
                let mut children: Vec<Child> = source.into_iter().collect();
                children.push(ffmpeg);
                kill_and_wait_all(&mut children);
                let f_err = ffmpeg_err.lock().map(|g| g.clone()).unwrap_or_default();
                let s_err = source_err.lock().map(|g| g.clone()).unwrap_or_default();
                let combined = format!("{s_err}\n{f_err}").trim().to_string();
                return Err(create_youtube_error(
                    "pipeline",
                    "",
                    &combined,
                    &format!("audio stream read failed: {e}"),
                ));
            }
        }
    }

    if filled == 0 {
        ffmpeg.stdout = Some(stdout);
        let mut children: Vec<Child> = source.into_iter().collect();
        children.push(ffmpeg);
        kill_and_wait_all(&mut children);
        let f_err = ffmpeg_err.lock().map(|g| g.clone()).unwrap_or_default();
        let s_err = source_err.lock().map(|g| g.clone()).unwrap_or_default();
        let combined = [s_err.trim(), f_err.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" | ");
        let msg = if combined.is_empty() {
            "ffmpeg berhenti sebelum stream audio siap".to_string()
        } else {
            format!("stream pipe exited: {}", truncate(&combined, 700))
        };
        return Err(create_youtube_error("pipeline", "", &combined, &msg));
    }

    first.truncate(filled);
    ffmpeg.stdout = Some(stdout);
    let mut children = Vec::new();
    if let Some(src) = source {
        children.push(src);
    }
    children.push(ffmpeg);

    let reader = PrefixedChildReader {
        prefix: Cursor::new(first),
        inner: ChildContainer::new(children),
    };
    let raw = RawAdapter::new(ReadOnlySource::new(reader), 48_000, 2);
    Ok(raw.into())
}

fn spawn_single_attempt_blocking(
    config: &Config,
    track: &Track,
    input_mode: InputMode,
    youtube_args: Option<&str>,
    fade_in: bool,
) -> Result<Input, YoutubeError> {
    let (source_child, source_err, ffmpeg_stdin) = if input_mode != InputMode::Stdin {
        (None, Arc::new(Mutex::new(String::new())), Stdio::null())
    } else {
        let mut yt_cmd = Command::new(&config.yt_dlp_path);
        yt_cmd
            .args(build_yt_dlp_pipe_args(config, track, youtube_args))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if std::env::var_os("PYTHONPATH").is_none() {
            yt_cmd.env("PYTHONPATH", "/root/yt-dlp-plugins");
        }

        let mut yt_child = yt_cmd.spawn().map_err(|e| {
            create_youtube_error("pipeline", "", "", &format!("yt-dlp spawn failed: {e}"))
        })?;
        let yt_err = spawn_stderr_collector(yt_child.stderr.take());
        let yt_out = yt_child.stdout.take().ok_or_else(|| {
            create_youtube_error("pipeline", "", "", "yt-dlp stdout pipe unavailable")
        })?;
        (Some(yt_child), yt_err, Stdio::from(yt_out))
    };

    let ff_args = build_ffmpeg_args_for_input(track, input_mode, fade_in);
    let mut ff_cmd = Command::new(&config.ffmpeg_path);
    ff_cmd
        .args(&ff_args)
        .stdin(ffmpeg_stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut ff_child = match ff_cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            if let Some(mut s) = source_child {
                let _ = s.kill();
                let _ = s.wait();
            }
            return Err(create_youtube_error(
                "pipeline",
                "",
                "",
                &format!("ffmpeg spawn failed: {e}"),
            ));
        }
    };
    let ff_err = spawn_stderr_collector(ff_child.stderr.take());
    probe_first_audio_bytes(ff_child, source_child, ff_err, source_err)
}

const STREAM_URL_FRESH_MS: u64 = 30 * 60 * 1000;

pub fn has_fresh_stream_url(track: &Track) -> bool {
    track.stream_url.is_some()
        && track
            .prepared_at
            .is_some_and(|ts| now_unix_ms().saturating_sub(ts) < STREAM_URL_FRESH_MS)
}

pub async fn create_audio_pipeline(
    config: &Config,
    http: &Client,
    track: &Track,
    fade_in: bool,
    preferred_client: Option<Option<String>>,
) -> Result<(Input, Option<Option<String>>), YoutubeError> {
    if track.local_path.is_none()
        && track.stream_url.is_none()
        && track.webpage_url.is_none()
        && track.url.is_none()
        && track.title.is_empty()
    {
        return Err(create_youtube_error(
            "pipeline",
            "",
            "",
            &format!(
                "Gagal mendapatkan sumber audio untuk \"{}\". Coba ulangi /play atau gunakan judul lagu.",
                truncate(&track.title, 50)
            ),
        ));
    }

    let is_local = track.local_path.is_some();

    // Direct Symphonia / Opus passthrough for local files (no ffmpeg spawn when no fade/seek).
    if let Some(ref local_path) = track.local_path
        && !fade_in
        && track.seek_seconds == 0
    {
        let input: Input = File::new(local_path.clone()).into();
        if let Ok(Ok(playable)) = tokio::time::timeout(
            Duration::from_secs(6),
            input.make_playable_async(get_codec_registry(), get_probe()),
        )
        .await
        {
            return Ok((playable, None));
        }
        tracing::debug!(
            "Direct Symphonia local probe failed for \"{}\", falling back to ffmpeg",
            truncate(&track.title, 80)
        );
    }

    if !is_local && has_fresh_stream_url(track) {
        // Direct Songbird HttpRequest + Opus frame passthrough / Symphonia (no ffmpeg transcode).
        if !fade_in
            && track.seek_seconds == 0
            && let Some(ref stream_url) = track.stream_url
            && !is_hls_url(stream_url)
        {
            let mut req = HttpRequest::new_with_headers(
                http.clone(),
                stream_url.clone(),
                build_http_header_map(track),
            );
            req.content_length = extract_content_length(stream_url);
            let input: Input = req.into();
            match tokio::time::timeout(
                Duration::from_secs(8),
                input.make_playable_async(get_codec_registry(), get_probe()),
            )
            .await
            {
                Ok(Ok(playable)) => {
                    tracing::info!(
                        "[PIPELINE] Direct Symphonia/Opus stream ready for \"{}\"",
                        truncate(&track.title, 80)
                    );
                    return Ok((playable, None));
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        "[PIPELINE] Direct HttpRequest/Opus probe failed for \"{}\" ({e:?}), falling back to ffmpeg",
                        truncate(&track.title, 80)
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        "[PIPELINE] Direct HttpRequest/Opus probe timed out for \"{}\", falling back to ffmpeg",
                        truncate(&track.title, 80)
                    );
                }
            }
        }

        let cfg_clone = config.clone();
        let track_clone = track.clone();
        let direct_fut = tokio::task::spawn_blocking(move || {
            spawn_single_attempt_blocking(&cfg_clone, &track_clone, InputMode::Url, None, fade_in)
        });
        if let Ok(Ok(Ok(input))) = tokio::time::timeout(Duration::from_secs(12), direct_fut).await
        {
            return Ok((input, None));
        }
        tracing::warn!(
            "Direct streamUrl ffmpeg probe failed for \"{}\", falling back to yt-dlp pipe",
            truncate(&track.title, 80)
        );
    }

    let candidates: Vec<Option<String>> = if is_local {
        vec![None]
    } else {
        let base = build_youtube_client_candidates(&config.yt_dlp_youtube_args);
        if let Some(pref) = preferred_client {
            let mut ordered = Vec::with_capacity(base.len());
            ordered.push(pref.clone());
            for c in base {
                if c != pref {
                    ordered.push(c);
                }
            }
            ordered
        } else {
            base
        }
    };

    let mut last_err: Option<YoutubeError> = None;
    for (idx, yt_args) in candidates.iter().enumerate() {
        let cfg_clone = config.clone();
        let track_clone = track.clone();
        let args_clone = yt_args.clone();
        let mode = if is_local {
            InputMode::Local
        } else {
            InputMode::Stdin
        };
        let fut = tokio::task::spawn_blocking(move || {
            spawn_single_attempt_blocking(
                &cfg_clone,
                &track_clone,
                mode,
                args_clone.as_deref(),
                fade_in,
            )
        });

        let attempt = tokio::time::timeout(Duration::from_secs(20), fut)
            .await
            .map_err(|_| {
                create_youtube_error(
                    "pipeline",
                    "",
                    "",
                    "pembuatan audio pipeline timeout setelah 20 detik",
                )
            })
            .and_then(|join_res| {
                join_res.map_err(|e| {
                    create_youtube_error("pipeline", "", "", &format!("pipeline task panic: {e}"))
                })?
            });

        match attempt {
            Ok(input) => {
                let used_fallback = (!is_local && idx > 0).then(|| yt_args.clone());
                return Ok((input, used_fallback));
            }
            Err(err) => {
                let has_next = !is_local && idx < candidates.len() - 1;
                if has_next && is_retryable_youtube_client_error(&err) {
                    tracing::warn!(
                        "Client {:?} failed ({}), trying fallback...",
                        yt_args.as_deref().unwrap_or("default"),
                        truncate(&err.message, 140)
                    );
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| {
        create_youtube_error("pipeline", "", "", "unknown audio pipeline failure")
    }))
}

pub async fn create_crossfade_pipeline(
    config: &Config,
    current: &Track,
    next: &Track,
    current_position: f64,
) -> Result<Input, String> {
    let ff_args = build_crossfade_ffmpeg_args(current, next, current_position);
    let ff_path = config.ffmpeg_path.clone();

    let fut = tokio::task::spawn_blocking(move || {
        let mut ff_child = Command::new(&ff_path)
            .args(&ff_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("ffmpeg crossfade spawn failed: {e}"))?;
        let ff_err = spawn_stderr_collector(ff_child.stderr.take());
        probe_first_audio_bytes(ff_child, None, ff_err, Arc::new(Mutex::new(String::new())))
            .map_err(|e| e.message)
    });

    tokio::time::timeout(Duration::from_secs(20), fut)
        .await
        .map_err(|_| "crossfade pipeline timeout".to_string())?
        .map_err(|e| format!("crossfade task error: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_track() -> Track {
        Track {
            id: "RRKJiM9Njr8".into(),
            title: "Welcome to the Black Parade".into(),
            url: Some("https://www.youtube.com/watch?v=RRKJiM9Njr8".into()),
            webpage_url: Some("https://www.youtube.com/watch?v=RRKJiM9Njr8".into()),
            stream_url: None,
            local_path: None,
            duration: 311,
            uploader: "My Chemical Romance".into(),
            thumbnail: None,
            source: "youtube".into(),
            search_query: None,
            prepared_at: None,
            seek_seconds: 15,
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
        }
    }

    #[test]
    fn ffmpeg_args_include_seek_and_fade() {
        let track = sample_track();
        let args = build_ffmpeg_args_for_input(&track, InputMode::Stdin, true);
        assert!(args.windows(2).any(|w| w == ["-ss", "15"]));
        assert!(args.iter().any(|a| a.contains("afade=t=in:ss=0:d=2")));
        assert!(args.windows(2).any(|w| w == ["-f", "f32le"]));
    }

    #[test]
    fn crossfade_args_use_acrossfade() {
        let t1 = sample_track();
        let t2 = sample_track();
        let args = build_crossfade_ffmpeg_args(&t1, &t2, 42.5);
        assert!(args.iter().any(|a| a.contains("acrossfade=d=3:c1=tri:c2=tri")));
        assert!(args.windows(2).any(|w| w == ["-ss", "42.500"]));
    }

    #[tokio::test]
    async fn raw_adapter_decodes_with_songbird_registry() {
        let pcm_bytes = vec![0u8; 48_000 * 2 * 4 / 10]; // 100ms stereo f32le silence
        let cursor = Cursor::new(pcm_bytes);
        let raw = RawAdapter::new(cursor, 48_000, 2);
        let input: Input = raw.into();
        let playable = input
            .make_playable_async(
                songbird::input::codecs::get_codec_registry(),
                songbird::input::codecs::get_probe(),
            )
            .await;
        assert!(playable.is_ok(), "RawAdapter must decode with songbird registry: {:?}", playable.err());
    }

    #[test]
    fn fresh_stream_url_detection() {
        let mut t = sample_track();
        assert!(!has_fresh_stream_url(&t));
        t.stream_url = Some("https://rr1---sn.googlevideo.com/videoplayback".into());
        t.prepared_at = Some(now_unix_ms());
        assert!(has_fresh_stream_url(&t));
        t.prepared_at = Some(now_unix_ms().saturating_sub(35 * 60 * 1000));
        assert!(!has_fresh_stream_url(&t));
    }

    #[test]
    fn url_helpers_and_fast_probe_args() {
        assert_eq!(
            extract_content_length("https://rr1.googlevideo.com/videoplayback?itag=251&clen=4006438"),
            Some(4006438)
        );
        assert_eq!(
            extract_content_length("https://rr1.googlevideo.com/videoplayback?itag=251"),
            None
        );
        assert!(is_hls_url("https://manifest.googlevideo.com/api/manifest/hls_playlist/foo"));
        assert!(!is_hls_url("https://rr1.googlevideo.com/videoplayback?itag=251"));

        let track = sample_track();
        let url_args = build_ffmpeg_args_for_input(&track, InputMode::Url, false);
        assert!(url_args.windows(2).any(|w| w == ["-probesize", "2M"]));
        assert!(url_args.windows(2).any(|w| w == ["-analyzeduration", "2M"]));
    }
}
