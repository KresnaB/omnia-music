use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

const WORKER_PY: &str = r#"
import json, os, shutil, sys, io, contextlib

yt_path = sys.argv[1] if len(sys.argv) > 1 else "/usr/local/bin/yt-dlp"
resolved_yt = yt_path if (yt_path and os.path.exists(yt_path)) else (shutil.which(yt_path) if yt_path else None) or "/usr/local/bin/yt-dlp"
if resolved_yt and os.path.exists(resolved_yt) and resolved_yt not in sys.path:
    sys.path.insert(0, resolved_yt)
plugins = os.environ.get("PYTHONPATH", "/root/yt-dlp-plugins")
for p in plugins.split(":"):
    if p and p not in sys.path:
        sys.path.insert(0, p)

import yt_dlp

def parse_ext(raw_list):
    out = {}
    for raw in raw_list:
        if not raw or ":" not in raw:
            continue
        ext, rest = raw.split(":", 1)
        d = out.setdefault(ext.strip().lower(), {})
        for part in rest.split(";"):
            if "=" in part:
                k, v = part.split("=", 1)
                d[k.strip()] = [x.strip() for x in v.split(",")]
            elif part.strip():
                d[part.strip()] = []
    return out

ydl_cache = {}

def get_ydl(req):
    key = (
        bool(req.get("flat")),
        int(req.get("playlist_end") or 0),
        bool(req.get("no_playlist")),
        req.get("youtube_args") or "",
        req.get("pot_args") or "",
        req.get("cookies") or "",
        req.get("default_search") or "youtube",
    )
    if key in ydl_cache:
        return ydl_cache[key]
    if len(ydl_cache) > 16:
        ydl_cache.clear()

    ext_list = []
    if req.get("youtube_args"):
        ext_list.append(req["youtube_args"])
    if req.get("pot_args"):
        ext_list.append(req["pot_args"])

    opts = {
        "quiet": True,
        "no_warnings": True,
        "skip_download": True,
        "socket_timeout": 15,
        "default_search": req.get("default_search") or "youtube",
        "extractor_args": parse_ext(ext_list),
    }
    if req.get("cookies"):
        opts["cookiefile"] = req["cookies"]
    if req.get("flat"):
        opts["extract_flat"] = "in_playlist"
    else:
        opts["format"] = "bestaudio/best"
    if req.get("no_playlist"):
        opts["noplaylist"] = True
    pe = int(req.get("playlist_end") or 0)
    if pe > 0:
        opts["playlistend"] = pe

    ydl = yt_dlp.YoutubeDL(opts)
    ydl_cache[key] = ydl
    return ydl

ENTRY_KEYS = (
    "_type", "id", "title", "fulltitle", "webpage_url", "original_url", "url",
    "duration", "uploader", "channel", "artist", "thumbnail",
    "extractor_key", "ie_key", "http_headers",
)
FMT_KEYS = ("url", "vcodec", "acodec", "abr", "tbr", "ext", "http_headers")

def slim_fmt(f):
    if not isinstance(f, dict):
        return None
    out = {}
    for k in FMT_KEYS:
        v = f.get(k)
        if v is not None:
            out[k] = v
    return out if out.get("url") else None

def slim_entry(info):
    if not isinstance(info, dict):
        return None
    out = {}
    for k in ENTRY_KEYS:
        v = info.get(k)
        if v is not None:
            out[k] = v
    reqs = info.get("requested_downloads")
    if isinstance(reqs, list):
        slim_reqs = [sf for sf in (slim_fmt(f) for f in reqs) if sf]
        if slim_reqs:
            out["requested_downloads"] = slim_reqs
    fmts = info.get("formats")
    if isinstance(fmts, list):
        audio = []
        last_audio_http = None
        for f in fmts:
            if not isinstance(f, dict):
                continue
            u = f.get("url")
            if not isinstance(u, str) or not (u.startswith("http://") or u.startswith("https://")):
                continue
            acodec = f.get("acodec")
            if not acodec or acodec == "none":
                continue
            sf = slim_fmt(f)
            if not sf:
                continue
            last_audio_http = sf
            if f.get("vcodec") == "none":
                audio.append(sf)
        if audio:
            out["formats"] = audio
        elif last_audio_http:
            out["formats"] = [last_audio_http]
    entries = info.get("entries")
    if entries is not None:
        out["entries"] = [se for se in (slim_entry(e) for e in entries) if se is not None]
    return out

sys.stdout.write(json.dumps({"ready": True}) + "\n")
sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        req = json.loads(line)
        ydl = get_ydl(req)
        err_buf = io.StringIO()
        with contextlib.redirect_stderr(err_buf), contextlib.redirect_stdout(io.StringIO()):
            info = ydl.extract_info(req["target"], download=False)
            clean = slim_entry(info) if info is not None else None
        resp = {"ok": True, "payload": clean, "stderr": err_buf.getvalue()}
    except Exception as e:
        resp = {"ok": False, "error": str(e), "stderr": ""}
    sys.stdout.write(json.dumps(resp, ensure_ascii=False, default=str) + "\n")
    sys.stdout.flush()
"#;

#[derive(Debug, Serialize)]
pub struct WorkerRequest {
    pub target: String,
    pub flat: bool,
    pub playlist_end: usize,
    pub no_playlist: bool,
    pub youtube_args: Option<String>,
    pub pot_args: Option<String>,
    pub cookies: Option<String>,
    pub default_search: String,
}

#[derive(Debug, Deserialize)]
struct WorkerResponse {
    ok: bool,
    payload: Option<Value>,
    error: Option<String>,
    #[serde(default)]
    stderr: String,
}

struct WorkerProc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl WorkerProc {
    async fn spawn(yt_dlp_path: &str) -> Result<Self, String> {
        let mut cmd = Command::new("python3");
        cmd.args(["-u", "-c", WORKER_PY, yt_dlp_path])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if std::env::var_os("PYTHONPATH").is_none() {
            cmd.env("PYTHONPATH", "/root/yt-dlp-plugins");
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("worker spawn failed: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "worker stdin missing".to_string())?;
        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| "worker stdout missing".to_string())?;
        let mut stdout = BufReader::new(stdout_pipe);

        let mut ready_line = String::new();
        tokio::time::timeout(Duration::from_secs(10), stdout.read_line(&mut ready_line))
            .await
            .map_err(|_| "worker ready timeout".to_string())?
            .map_err(|e| format!("worker ready read failed: {e}"))?;

        if !ready_line.contains("\"ready\"") {
            let _ = child.kill().await;
            return Err("worker failed to initialize yt_dlp".into());
        }

        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    async fn query(&mut self, req: &WorkerRequest) -> Result<Value, (String, String)> {
        let mut line = serde_json::to_string(req).map_err(|e| (e.to_string(), String::new()))?;
        line.push('\n');

        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| (format!("worker write failed: {e}"), String::new()))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| (format!("worker flush failed: {e}"), String::new()))?;

        let mut resp_line = String::new();
        tokio::time::timeout(Duration::from_secs(30), self.stdout.read_line(&mut resp_line))
            .await
            .map_err(|_| ("yt-dlp worker timed out after 30s".to_string(), String::new()))?
            .map_err(|e| (format!("worker read failed: {e}"), String::new()))?;

        if resp_line.is_empty() {
            return Err(("worker exited unexpectedly".to_string(), String::new()));
        }

        let parsed: WorkerResponse = serde_json::from_str(&resp_line)
            .map_err(|e| (format!("worker invalid JSON: {e}"), String::new()))?;
        if parsed.ok {
            parsed
                .payload
                .ok_or_else(|| ("yt-dlp returned empty payload".to_string(), parsed.stderr))
        } else {
            Err((
                parsed.error.unwrap_or_else(|| "unknown worker error".into()),
                parsed.stderr,
            ))
        }
    }
}

pub struct YtDlpWorkerPool {
    yt_dlp_path: String,
    pool: Mutex<Vec<WorkerProc>>,
    max_idle: usize,
}

impl YtDlpWorkerPool {
    pub fn new(yt_dlp_path: impl Into<String>) -> Self {
        Self {
            yt_dlp_path: yt_dlp_path.into(),
            pool: Mutex::new(Vec::new()),
            max_idle: 2,
        }
    }

    pub async fn warm_idle(&self, target_count: usize) {
        let want = target_count.min(self.max_idle);
        let current = self.pool.lock().await.len();
        let needed = want.saturating_sub(current);
        if needed == 0 {
            return;
        }
        let mut futs = Vec::with_capacity(needed);
        for _ in 0..needed {
            let path = self.yt_dlp_path.clone();
            futs.push(async move { WorkerProc::spawn(&path).await });
        }
        let spawned = futures_util::future::join_all(futs).await;
        let mut guard = self.pool.lock().await;
        for res in spawned {
            if let Ok(mut worker) = res {
                if guard.len() < self.max_idle {
                    guard.push(worker);
                } else {
                    let _ = worker.child.kill().await;
                }
            }
        }
    }

    pub async fn extract(&self, req: &WorkerRequest) -> Result<Value, (String, String, bool)> {
        // bool in Err = true if worker infrastructure itself failed (fallback to CLI)
        let mut proc = {
            let mut guard = self.pool.lock().await;
            guard.pop()
        };

        if proc.is_none() {
            proc = Some(
                WorkerProc::spawn(&self.yt_dlp_path)
                    .await
                    .map_err(|e| (e, String::new(), true))?,
            );
        }

        let mut worker = proc.unwrap();
        match worker.query(req).await {
            Ok(val) => {
                let mut guard = self.pool.lock().await;
                if guard.len() < self.max_idle {
                    guard.push(worker);
                } else {
                    let _ = worker.child.kill().await;
                }
                Ok(val)
            }
            Err((err, stderr)) => {
                let infra_broken = err.contains("worker write failed")
                    || err.contains("worker flush failed")
                    || err.contains("worker read failed")
                    || err.contains("worker exited")
                    || err.contains("timed out");
                if infra_broken {
                    let _ = worker.child.kill().await;
                } else {
                    let mut guard = self.pool.lock().await;
                    if guard.len() < self.max_idle {
                        guard.push(worker);
                    } else {
                        let _ = worker.child.kill().await;
                    }
                }
                Err((err, stderr, infra_broken))
            }
        }
    }
}
