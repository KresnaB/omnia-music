# Omnia Music

Bot musik Discord berbasis Rust dengan `serenity` + `songbird`, siap untuk voice stack modern yang mendukung Discord DAVE (E2EE voice protocol).

## Fitur

- **Modern & Clean Discord Player**:
  - Embed player yang rapi dan ringkas (menampilkan Judul, Uploader, Durasi, status Settings, dan latensi `request-to-audio` ms di footer).
  - Kontrol interaktif emoji-only:
    - Baris 1: `▶️`/`⏸️` (Play/Pause), `⏭️` (Skip), `⏹️` (Stop), `🔀` (Shuffle)
    - Baris 2: `✨` (Autoplay), `🔁`/`🔂` (Loop Mode), `📋` (Queue), `🎤` (Lyrics)
- **31 Slash Commands**:
  - **Playback**: `/play`, `/skip`, `/previous`, `/pause`, `/resume`, `/stop`, `/replay`, `/seek`, `/skipto`
  - **Queue**: `/queue`, `/clear`, `/remove`, `/move`, `/loop`, `/shuffle`, `/autoplay`, `/nowplaying`, `/history`
  - **Playlist Pribadi (SQLite)**: `/playlist <create|import|add|add-current|play|list|view|remove|delete>`
  - **Offline & Cache**: `/offlinemode`, `/normalmode`, `/cache-stats`, `/cache-list`, `/cache-delete`
  - **Server & Utility**: `/lyrics`, `/status`, `/sleep`, `/reconnect`, `/247`, `/djrole`, `/help`
- **Manajemen Playlist Kustom**:
  - Simpan lagu favorit ke playlist server pribadi menggunakan SQLite (`rusqlite`).
  - Impor playlist langsung dari link YouTube dan tambah lagu aktif lewat `/playlist add-current`.
- **Audio Pipeline Cepat & Andal**:
  - Persistent `yt-dlp` worker pool, direct InnerTube search/next, dan parallel hydrate untuk start playback cepat.
  - Preload lagu berikutnya & kandidat autoplay di background agar transisi antar lagu mulus.
  - Fallback otomatis ke audio cache lokal saat YouTube/jaringan mengalami gangguan.
  - Auto-leave saat voice channel kosong (kecuali mode `/247` aktif).
- **Lirik Multi-Provider**: Mengambil synced / plain lyrics dengan fallback otomatis via LRCLIB, NetEase, LyricsPlus, dan Lyrics.ovh.
- **Bypass & Anti-Bot**: Integrasi `yt-dlp` + `deno` + plugin POT `bgutil-ytdlp-pot-provider-rs` / `bgutil-pot`.
- **Docker Deployment**: Multi-stage Rust Docker build & Docker Compose siap untuk multi-bot (`omnia-bot` & `omnia-bot-2`).

## Stack

- Rust (Edition 2024) + `tokio`
- `serenity` v0.12 + `songbird` v0.6 (DAVE voice support)
- `symphonia` v0.5 + `ffmpeg`
- `rusqlite` (SQLite bundled untuk playlist, riwayat, dan pengaturan server)
- `yt-dlp` + `deno` + `bgutil-ytdlp-pot-provider-rs`

## Setup Discord Developer Portal

1. Buka [Discord Developer Portal](https://discord.com/developers/applications)
2. Klik `New Application`, buka menu `Bot`, lalu klik `Add Bot`
3. Copy bot token ke `DISCORD_TOKEN` dan `Application ID` ke `DISCORD_CLIENT_ID`
4. Masuk ke `OAuth2 > URL Generator`, centang Scopes `bot` dan `applications.commands`
5. Centang Bot Permissions minimal: `View Channels`, `Send Messages`, `Embed Links`, `Connect`, `Speak`, `Read Message History`
6. Invite bot ke server Anda
7. Untuk `DEV_GUILD_ID` (opsional), aktifkan `Developer Mode`, klik kanan server, lalu `Copy Server ID`

## Setup Lokal

1. Buat `.env` dan isi `DISCORD_TOKEN`, `DISCORD_CLIENT_ID`, serta `DEV_GUILD_ID` (opsional)
2. Pastikan `cargo` (Rust), `ffmpeg`, `yt-dlp`, `python3`, dan `deno` tersedia
3. Jalankan:

```bash
cargo run --release
```

Jalankan pengujian:

```bash
cargo test
```

## Setup Docker

Struktur folder:

```bash
~/omnia-music/
  .env
  .env.bot2
  cookies.txt
  docker-compose.yml
  storage/
  storage-bot2/
```

Catatan:
- `cookies.txt` di host dipasang ke `/config/cookies.txt` di container (opsional; `YTDLP_COOKIES_FILE` boleh dikosongkan)
- `storage/audio-cache` dipasang ke `/config/audio-cache` (dipakai bersama oleh kedua bot)
- `storage/` dan `storage-bot2/` masing-masing dipasang ke `/app/storage` untuk database `playlists.db` per bot

Jalankan:

```bash
docker compose build omnia-bot
docker compose up -d omnia-bot omnia-bot-2
docker compose ps
docker compose logs -f omnia-bot
```

## Environment

Contoh isi `.env`:

```env
DISCORD_TOKEN=your_discord_bot_token
DISCORD_CLIENT_ID=your_application_client_id
DEV_GUILD_ID=your_test_guild_id
FFMPEG_PATH=/usr/local/bin/ffmpeg
YTDLP_PATH=/usr/local/bin/yt-dlp
YTDLP_COOKIES_FILE=/config/cookies.txt
YTDLP_YOUTUBE_EXTRACTOR_ARGS=youtube:player_client=android
YTDLP_POT_PROVIDER_ARGS=youtubepot-bgutilhttp:base_url=http://bgutil-pot:4416;disable_innertube=1
LRCLIB_BASE_URL=https://lrclib.net
DEFAULT_VOLUME=100
DEFAULT_IDLE_TIMEOUT_MS=180000
EMPTY_CHANNEL_TIMEOUT_MS=180000
DEFAULT_SEARCH_PLATFORM=youtube
LOCAL_AUDIO_CACHE_DIR=/config/audio-cache
LOCAL_AUDIO_CACHE_INDEX_FILE=/config/audio-cache/index.json
```

Jika tidak memakai cookies:

```env
YTDLP_COOKIES_FILE=
```

## Cara Kerja Queue dan Preload

- Jika user paste playlist URL, bot mengambil hingga 100 lagu pertama ke dalam antrean.
- Saat lagu mulai diputar, bot menyiapkan metadata dan stream URL lagu berikutnya di background.
- Jika queue kosong tetapi autoplay aktif, bot otomatis menyiapkan kandidat autoplay sebelum lagu selesai.

## Troubleshooting

Tes `yt-dlp` di dalam container:

```bash
docker compose exec omnia-bot yt-dlp --no-playlist --default-search ytsearch --dump-single-json "ytsearch1:alan walker faded"
```

Cek runtime JavaScript untuk challenge solver:

```bash
docker compose exec omnia-bot deno --version
```

Cek log bot dan timing playback:

```bash
docker compose logs --tail=100 omnia-bot
```

Format log timing per lagu:

```text
[PLAYABLE:GUILD_ID] request_to_audio=240ms hydrate=0ms pipeline=153ms
```

## Catatan

- Spotify dan Apple Music tidak di-stream langsung karena DRM; bot mencocokkan metadata lalu memutar hasil resolusi dari YouTube via `yt-dlp`.
- Jika `DEV_GUILD_ID` diisi, slash command didaftarkan ke guild tersebut agar pembaruan langsung aktif tanpa menunggu propagasi global Discord.
