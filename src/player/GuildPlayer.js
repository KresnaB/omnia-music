import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";
import {
  AudioPlayerStatus,
  NoSubscriberBehavior,
  VoiceConnectionDisconnectReason,
  VoiceConnectionStatus,
  StreamType,
  createAudioPlayer,
  createAudioResource,
  demuxProbe,
  entersState,
  getVoiceConnection,
  joinVoiceChannel,
} from "@discordjs/voice";
import {
  ActionRowBuilder,
  ButtonBuilder,
  ButtonStyle,
  EmbedBuilder,
} from "discord.js";
import { config } from "../config.js";
import {
  createYoutubeServiceError,
  getYoutubeErrorKind,
  isYoutubeServiceUnavailableError,
  isYoutubeTrackUnavailableError,
} from "../services/youtubeErrors.js";
import {
  buildYoutubeClientCandidates,
  isRetryableYoutubeClientError,
} from "../services/ytdlp.js";
import {
  displayTitle,
  formatDuration,
  isTransientNetworkError,
  nowUnixPlus,
  progressBar,
  truncate,
} from "../utils/format.js";

const NOW_PLAYING_PROGRESS_INTERVAL_MS = 15_000;

function isUrl(value) {
  return /^https?:\/\//i.test(String(value || "").trim());
}

function needsAutoplaySeedHydration(track) {
  if (!track) {
    return false;
  }

  return Boolean(
    track.metadataPending ||
    !track.id ||
    !track.uploader ||
    track.uploader === "Loading..." ||
    isUrl(track.title) ||
    (isUrl(track.url) && String(track.id || "").length !== 11),
  );
}

function cloneTrack(track) {
  return structuredClone({
    ...track,
    preparedAt: null,
    seekSeconds: 0,
  });
}

function getTrackIdentity(track) {
  if (!track) {
    return null;
  }

  return (
    track.id ||
    track.canonicalKey ||
    track.webpageUrl ||
    track.url ||
    track.title ||
    null
  );
}

function withTimeout(promise, timeoutMs, label) {
  return new Promise((resolve, reject) => {
    const timeout = setTimeout(() => {
      reject(
        new Error(
          `${label} timeout setelah ${Math.ceil(timeoutMs / 1000)} detik`,
        ),
      );
    }, timeoutMs);

    Promise.resolve(promise)
      .then((value) => {
        clearTimeout(timeout);
        resolve(value);
      })
      .catch((error) => {
        clearTimeout(timeout);
        reject(error);
      });
  });
}

const VOICE_RECONNECT_BASE_DELAY_MS = 5_000;
const VOICE_RECONNECT_MAX_DELAY_MS = 60_000;
const VOICE_RECONNECT_MAX_ATTEMPTS = 12;
const YOUTUBE_PROBE_COOLDOWN_MS = 2 * 60 * 1000;
const TRACK_PREPARE_TIMEOUT_MS = 45_000;
const PIPELINE_CREATE_TIMEOUT_MS = 20_000;
const CROSSFADE_DURATION_SECONDS = 3;
const CROSSFADE_FADE_IN_DURATION_SECONDS = 2;

export class GuildPlayer {
  constructor({ client, guildId, ytdlp, lyrics, audioCache, playlists = null }) {
    console.log(`[GUILDPLAYER:${guildId}] Creating GuildPlayer instance`);
    this.client = client;
    this.guildId = guildId;
    this.ytdlp = ytdlp;
    this.lyrics = lyrics;
    this.audioCache = audioCache;
    this.playlists = playlists;
    this.mode247 = Boolean(this.playlists?.getGuildSettings?.(guildId)?.mode247);
    this.skipVotes = new Set();
    this.queue = [];
    this.history = [];
    this.current = null;
    this.currentProcess = null;
    this.currentSourceProcess = null;
    this.currentMessage = null;
    this.playNonce = 0;
    this.loopMode = "off";
    this.autoplay = false;
    this.shuffleActive = false;
    this.preloading = null;
    this.idleTimeout = null;
    this.emptyChannelTimeout = null;
    this.sleepTimeout = null;
    this.sleepUntil = null;
    this.lastTextChannelId = null;
    this.lyricMessages = [];
    this.consecutiveErrors = 0;
    this.skipRequested = false;
    this.skipTransitionActive = false;
    this.skipTransitionTimeout = null;
    this.stopRequested = false;
    this.autoplayPreparePromise = null;
    this.autoplaySeedId = null;
    this.currentMetrics = null;
    this.preloadInFlight = new Set();
    this.playNextPromise = null;
    this.voiceChannelId = null;
    this.voiceReconnectPromise = null;
    this.voiceReconnectTimer = null;
    this.voiceReconnectAttempts = 0;
    this.voiceDisconnectNotified = false;
    this.pausedForVoiceReconnect = false;
    this.voiceStateWatchdogTimer = null;
    this.youtubeStatus = "unknown";
    this.youtubeFailureReason = null;
    this.youtubeFailureKind = null;
    this.youtubeLastFailureReason = null;
    this.youtubeLastFailureKind = null;
    this.youtubeProbePromise = null;
    this.youtubeProbeTimer = null;
    this.youtubeLastCheckedAt = 0;
    this.youtubeLastFailureAt = 0;
    this.youtubeNextProbeAt = null;
    this.offlineMode = false;
    this.offlineModeQuery = null;
    this.offlineModeStartedAt = null;
    this.nowPlayingUpdatePromise = Promise.resolve();
    this.nowPlayingProgressTimer = null;
    this.nowPlayingProgressInFlight = false;
    this.playbackStartedAt = null;
    this.finishedTrack = null;

    this.player = createAudioPlayer({
      behaviors: {
        noSubscriber: NoSubscriberBehavior.Pause,
      },
    });

    this.player.on(AudioPlayerStatus.Playing, async () => {
      this.setSkipTransitionActive(false);
      this.stopRequested = false;
      this.playbackStartedAt = Date.now();
      this.startNowPlayingProgressTimer();
      console.log(`[PLAYING:${this.guildId}] Playing event fired | current=${
        this.current ? truncate(this.current.title, 80) : 'null'
      } | metricsLogged=${
        this.currentMetrics?.logged
      } | queue=${this.queue.length} | autoplay=${this.autoplay} | stopReqReset`);
      if (this.currentMetrics?.logged || !this.current) {
        return;
      }

      this.skipVotes.clear();
      try {
        this.playlists?.recordHistory?.(this.guildId, this.current);
      } catch (err) {
        console.warn(`[history:${this.guildId}] failed to record:`, err?.message);
      }
      this.currentMetrics.logged = true;
      const now = Date.now();
      const metrics = this.currentMetrics;
      console.log(
        `[timing:${this.guildId}] "${truncate(this.current.title, 80)}" request_to_playing=${now - metrics.requestStartedAt}ms queue_wait=${metrics.playNextStartedAt - metrics.requestStartedAt}ms hydrate=${metrics.hydrateMs}ms pipeline=${metrics.pipelineMs}ms`,
      );

      if (this.current.metadataPending) {
        try {
          await this.ytdlp.hydrateMetadata(this.current);
          await this.publishNowPlaying("metadata");
        } catch (error) {
          console.warn(
            `[player:${this.guildId}] metadata refresh failed:`,
            error.message,
          );
        }
      }
    });

    this.player.on(AudioPlayerStatus.Paused, () => {
      this.clearNowPlayingProgressTimer();
    });

    this.player.on(AudioPlayerStatus.AutoPaused, () => {
      this.clearNowPlayingProgressTimer();
    });

    this.player.on(AudioPlayerStatus.Idle, async () => {
      this.clearNowPlayingProgressTimer();
      console.log(`[IDLE:${this.guildId}] Idle event fired | skipTransitionActive=${this.skipTransitionActive} | skipRequested=${this.skipRequested} | stopRequested=${this.stopRequested} | current=${this.current ? truncate(this.current.title, 80) : 'null'} | queue=${this.queue.length} | autoplay=${this.autoplay} | loopMode=${this.loopMode}`);

      // Jika crossfade skip sedang aktif, transisi ini berasal dari
      // skip() yang sudah menangani queue management. Jangan proses ulang.
      if (this.skipTransitionActive) {
        console.log(`[IDLE:${this.guildId}] skipTransitionActive=true, skipping idle processing (crossfade skip in progress)`);
        this.skipRequested = false;
        this.stopRequested = false;
        this.playbackStartedAt = null;
            // Jangan kill process karena crossfade pipeline sudah dipasang
        // Jangan ubah current/queue karena crossfade skip sudah mengaturnya
        return;
      }

      this.killCurrentProcesses("idle");

      const finished = this.current;
      const wasSkipped = this.skipRequested;
      const wasStopped = this.stopRequested;
      console.log(`[IDLE:${this.guildId}] Track finished | title=${
        finished ? truncate(finished.title, 80) : 'null'
      } | wasSkipped=${wasSkipped} | wasStopped=${wasStopped} | loopMode=${this.loopMode} | queueBefore=${this.queue.length} | historyBefore=${this.history.length}`);
      this.skipRequested = false;
      this.stopRequested = false;
      this.playbackStartedAt = null;
        if (finished) {
        this.consecutiveErrors = 0;
        if (wasStopped) {
          console.log(`[IDLE:${this.guildId}] wasStopped=true, resetting seekSeconds`);
          finished.seekSeconds = 0;
        } else if (wasSkipped) {
          console.log(`[IDLE:${this.guildId}] wasSkipped=true, pushing to history`);
          finished.seekSeconds = 0;
          this.history.push(finished);
          if (this.history.length > 25) {
            this.history = this.history.slice(-25);
          }
        } else {
          console.log(`[IDLE:${this.guildId}] Natural completion, calling handleTrackCompletion`);
          this.handleTrackCompletion(finished);
        }
      }
      this.finishedTrack = finished;
      this.current = null;
      console.log(`[IDLE:${this.guildId}] State after completion | queue=${this.queue.length} | history=${this.history.length} | current=null`);
      if (wasStopped) {
        console.log(`[IDLE:${this.guildId}] wasStopped=true, resetting idle timer and returning`);
        this.skipTransitionActive = false;
        this.resetIdleTimer();
        return;
      }
      console.log(`[IDLE:${this.guildId}] Calling queuePlayNext("idle")`);
      await this.queuePlayNext("idle");
    });

    this.player.on("error", async (error) => {
      console.error(`[PLAYER_ERROR:${this.guildId}] Player error event`, error);
      console.log(`[PLAYER_ERROR:${this.guildId}] consecutiveErrors=${this.consecutiveErrors} | current=${this.current ? truncate(this.current.title, 80) : 'null'} | queue=${this.queue.length}`);
      this.killCurrentProcesses("player-error");

      this.consecutiveErrors++;
      const youtubeErrorKind = getYoutubeErrorKind(error);
      const isServiceError =
        isYoutubeServiceUnavailableError(error) ||
        isTransientNetworkError(error);
      const isTrackUnavailable = isYoutubeTrackUnavailableError(error);
      if (isServiceError) {
        this.setYoutubeUnavailable(error);
      } else if (isTrackUnavailable) {
        this.setYoutubeHealthy();
        this.consecutiveErrors = 0;
      }
      const errorMessage = isServiceError
        ? "Gangguan akses YouTube terdeteksi. Beralih ke cache lokal..."
        : isTrackUnavailable
          ? "Lagu ini tidak tersedia atau dibatasi oleh YouTube. Melewati..."
          : `Playback error: ${error.message}. Mencoba lagu berikutnya...`;

      console.log(
        `[PLAYER_ERROR:${this.guildId}] youtubeErrorKind=${youtubeErrorKind} | serviceError=${isServiceError}`,
      );

      if (this.consecutiveErrors < 3) {
        await this.sendStatusMessage(errorMessage);
        void this.queuePlayNext(isServiceError ? "youtube-failover" : "error");
      } else {
        this.skipTransitionActive = false;
        await this.sendStatusMessage(
          `Terlalu banyak error berturut-turut. Playback dihentikan.`,
        );
        await this.stop();
      }
    });
  }

  status() {
    return {
      connected: Boolean(getVoiceConnection(this.guildId)),
      queueSize: this.queue.length,
      paused: this.player.state.status === AudioPlayerStatus.Paused,
      loopMode: this.loopMode,
      autoplay: this.autoplay,
      current: this.current,
      sleepUntil: this.sleepUntil,
      youtubeStatus: this.youtubeStatus,
      youtubeFailureReason: this.youtubeFailureReason,
      youtubeFailureKind: this.youtubeFailureKind,
      youtubeLastFailureReason: this.youtubeLastFailureReason,
      youtubeLastFailureKind: this.youtubeLastFailureKind,
      youtubeLastCheckedAt: this.youtubeLastCheckedAt,
      youtubeLastFailureAt: this.youtubeLastFailureAt,
      youtubeNextProbeAt: this.youtubeNextProbeAt,
      offlineMode: this.offlineMode,
      offlineModeQuery: this.offlineModeQuery,
      offlineModeStartedAt: this.offlineModeStartedAt,
      mode247: this.mode247,
    };
  }

  setMode247(enabled) {
    this.mode247 = Boolean(enabled);
    if (this.mode247) {
      clearTimeout(this.idleTimeout);
      this.idleTimeout = null;
      this.clearEmptyChannelTimeout();
    } else {
      if (!this.current && this.voiceChannelId) {
        this.resetIdleTimer();
      }
      void this.refreshEmptyChannelTimeout();
    }
    return this.mode247;
  }

  setNormalMode(reason = "manual") {
    const wasOffline = this.offlineMode;
    this.offlineMode = false;
    this.offlineModeQuery = null;
    this.offlineModeStartedAt = null;
    if (wasOffline) {
      console.log(`[MODE:${this.guildId}] Offline mode disabled | reason=${reason}`);
      void this.publishNowPlaying("mode-update");
    }
    return wasOffline;
  }

  async enableOfflineMode({ member, textChannel, query }) {
    const voiceChannel = member.voice.channel;
    if (!voiceChannel) {
      throw new Error("Kamu harus berada di voice channel terlebih dahulu");
    }

    const requester = { id: member.id, name: member.displayName };
    const requestStartedAt = Date.now();
    const tracks = await this.audioCache.resolveQueryToTracks(
      query,
      {
        requester,
        addedAt: requestStartedAt,
        originalQuery: `Offline: ${query}`,
        requestStartedAt,
        offlineModeTrack: true,
      },
      { limit: config.maxPlaylistTracks },
    );

    if (tracks.length === 0) {
      throw new Error(
        `Cache lokal tidak menemukan lagu atau artis untuk "${truncate(query, 120)}".`,
      );
    }

    this.lastTextChannelId = textChannel.id;
    await this.ensureVoice(voiceChannel);
    await this.stop({ disconnect: false, resetPlaybackMode: false });

    this.offlineMode = true;
    this.offlineModeQuery = query;
    this.offlineModeStartedAt = Date.now();
    this.stopRequested = false;
    this.insertUserTracks(tracks);
    void this.publishNowPlaying("offline-mode");
    void this.queuePlayNext("offline-mode");

    return { type: "offline", tracks };
  }

  async playPlaylist({ member, textChannel, name, tracks }) {
    const voiceChannel = member?.voice?.channel;
    if (!voiceChannel) {
      throw new Error("Kamu harus berada di voice channel terlebih dahulu");
    }
    if (!Array.isArray(tracks) || tracks.length === 0) {
      throw new Error(`Playlist "${name}" tidak memiliki lagu.`);
    }

    this.lastTextChannelId = textChannel.id;
    await this.ensureVoice(voiceChannel);

    const requester = { id: member.id, name: member.displayName || member.user?.username || 'User' };
    const userTracks = tracks.map((track) => ({
      ...track,
      requester,
      addedAt: Date.now(),
      originalQuery: `Playlist: ${name}`,
      requestStartedAt: Date.now(),
    }));

    if (userTracks[0] && !userTracks[0].streamUrl && !userTracks[0].localPath) {
      try {
        await this.ytdlp.hydrate(userTracks[0]);
      } catch (error) {
        console.warn(`[PLAYLIST:${this.guildId}] first track pre-hydrate failed: ${error.message}`);
      }
    }

    this.insertUserTracks(userTracks);
    void this.publishNowPlaying("queue-update");

    if (!this.current) {
      void this.queuePlayNext("enqueue-playlist");
    } else {
      void this.preloadUpcomingTracks();
    }

    return { type: "playlist", playlistTitle: name, tracks: userTracks };
  }

  setYoutubeHealthy() {
    this.youtubeStatus = "up";
    this.youtubeFailureReason = null;
    this.youtubeFailureKind = null;
    this.youtubeNextProbeAt = null;
    clearTimeout(this.youtubeProbeTimer);
    this.youtubeProbeTimer = null;
  }

  setYoutubeUnavailable(error) {
    const reason = error?.message || String(error || "");
    this.youtubeStatus = "down";
    this.youtubeFailureReason = reason || "YouTube sedang bermasalah";
    this.youtubeFailureKind = getYoutubeErrorKind(error);
    this.youtubeLastFailureReason = this.youtubeFailureReason;
    this.youtubeLastFailureKind = this.youtubeFailureKind;
    this.youtubeLastFailureAt = Date.now();
    this.youtubeNextProbeAt = Date.now() + YOUTUBE_PROBE_COOLDOWN_MS;
    clearTimeout(this.youtubeProbeTimer);
    this.youtubeProbeTimer = setTimeout(() => {
      this.youtubeProbeTimer = null;
      void this.scheduleYoutubeAvailabilityProbe({ force: true });
    }, YOUTUBE_PROBE_COOLDOWN_MS);
    this.youtubeProbeTimer.unref?.();
  }

  waitForPlaybackStart(timeoutMs = 5_000) {
    if (
      this.player.state.status === AudioPlayerStatus.Playing ||
      this.player.state.status === AudioPlayerStatus.Paused
    ) {
      return Promise.resolve();
    }

    return new Promise((resolve, reject) => {
      const timeout = setTimeout(() => {
        cleanup();
        reject(new Error("playback start timeout"));
      }, timeoutMs);

      const onPlaying = () => {
        cleanup();
        resolve();
      };

      const cleanup = () => {
        clearTimeout(timeout);
        this.player.off(AudioPlayerStatus.Playing, onPlaying);
      };

      this.player.on(AudioPlayerStatus.Playing, onPlaying);
    });
  }

  scheduleYoutubeAvailabilityProbe({ waitForPlaybackStart = false, force = false } = {}) {
    if (this.offlineMode) {
      return Promise.resolve();
    }
    if (this.youtubeProbePromise) {
      return this.youtubeProbePromise;
    }

    if (!force && Date.now() - this.youtubeLastCheckedAt < YOUTUBE_PROBE_COOLDOWN_MS) {
      return Promise.resolve();
    }

    this.youtubeProbePromise = (async () => {
      try {
        if (waitForPlaybackStart) {
          await this.waitForPlaybackStart().catch(() => null);
        }

        await this.ytdlp.resolve("music", { bypassCache: true });
        this.setYoutubeHealthy();
      } catch (error) {
        if (isYoutubeServiceUnavailableError(error)) {
          this.setYoutubeUnavailable(error);
        } else if (isYoutubeTrackUnavailableError(error)) {
          this.setYoutubeHealthy();
        } else {
          console.warn(
            `[player:${this.guildId}] youtube probe failed:`,
            error.message,
          );
        }
      } finally {
        this.youtubeLastCheckedAt = Date.now();
        this.youtubeProbePromise = null;
        if (this.current) {
          void this.publishNowPlaying("youtube-probe");
        }
      }
    })();

    return this.youtubeProbePromise;
  }

  getYoutubeStatusLabel() {
    if (this.offlineMode) {
      return "Tidak digunakan (offline cache-only)";
    }

    if (this.youtubeStatus === "down") {
      return `Error, failover ke cache${this.youtubeFailureReason ? `: ${truncate(this.youtubeFailureReason, 120)}` : ""}`;
    }

    if (this.youtubeStatus === "up") {
      return "Normal";
    }

    return "Belum diperiksa";
  }

  getElapsedSeconds() {
    if (!this.current) {
      return 0;
    }
    // playbackDuration milik resource tidak ikut bertambah saat dijeda,
    // berbeda dengan selisih Date.now() yang terus berjalan.
    const playedMs = this.player?.state?.resource?.playbackDuration;
    if (typeof playedMs === "number") {
      return playedMs / 1000 + (this.current.seekSeconds || 0);
    }
    if (!this.playbackStartedAt) {
      return 0;
    }
    return (Date.now() - this.playbackStartedAt) / 1000 + (this.current.seekSeconds || 0);
  }

  buildCrossfadeFfmpegArgs(currentTrack, nextTrack, currentPosition) {
    const args = ["-nostdin", "-hide_banner", "-loglevel", "error"];

    // First input: current track from current position, hanya ambil CROSSFADE_DURATION detik
    // sehingga acrossfade langsung mulai dari awal (crossfade segera, tidak menunggu lagu habis)
    args.push(
      "-fflags", "+discardcorrupt+genpts",
      "-probesize", "32M",
      "-analyzeduration", "15M",
    );

    if (currentPosition > 0) {
      args.push("-ss", String(currentPosition));
    }

    // Batasi durasi input pertama hanya sepanjang crossfade
    args.push("-t", String(CROSSFADE_DURATION_SECONDS));

    if (!currentTrack.localPath) {
      const headers = this.buildHttpHeaders(currentTrack);
      if (headers) {
        args.push("-headers", headers);
      }
      args.push(
        "-reconnect", "1",
        "-reconnect_streamed", "1",
        "-reconnect_on_network_error", "1",
        "-reconnect_on_http_error", "4xx,5xx",
        "-reconnect_delay_max", "5",
      );
    }

    args.push("-i", currentTrack.localPath || currentTrack.streamUrl);

    // Second input: next track dari awal
    args.push(
      "-fflags", "+discardcorrupt+genpts",
      "-probesize", "32M",
      "-analyzeduration", "15M",
    );

    if (!nextTrack.localPath) {
      const nextHeaders = this.buildHttpHeaders(nextTrack);
      if (nextHeaders) {
        args.push("-headers", nextHeaders);
      }
      args.push(
        "-reconnect", "1",
        "-reconnect_streamed", "1",
        "-reconnect_on_network_error", "1",
        "-reconnect_on_http_error", "4xx,5xx",
        "-reconnect_delay_max", "5",
      );
    }

    args.push("-i", nextTrack.localPath || nextTrack.streamUrl);

    // Crossfade filter: karena input pertama hanya CROSSFADE_DURATION detik,
    // acrossfade langsung crossfade dari awal (d = CROSSFADE_DURATION)
    // Hasil: 3 detik fading dari track_lama ke track_baru, lalu track_baru lanjut
    args.push(
      "-filter_complex",
      `[0:a][1:a]acrossfade=d=${CROSSFADE_DURATION_SECONDS}:c1=tri:c2=tri[out]`,
      "-map", "[out]",
      "-c:a", "libopus",
      "-application", "audio",
      "-frame_duration", "20",
      "-compression_level", "10",
      "-b:a", "128k",
      "-ar", "48000",
      "-ac", "2",
      "-f", "ogg",
      "pipe:1",
    );

    return args;
  }

  async createCrossfadePipeline(currentTrack, nextTrack, currentPosition) {
    const ffmpegArgs = this.buildCrossfadeFfmpegArgs(currentTrack, nextTrack, currentPosition);
    const process = spawn(config.ffmpegPath, ffmpegArgs, {
      stdio: ["ignore", "pipe", "pipe"],
    });

    let stderr = "";
    let probeReady = false;
    process.stderr.on("data", (chunk) => {
      stderr += chunk.toString();
    });

    const startupFailure = new Promise((_, reject) => {
      process.once("error", (error) => {
        reject(new Error(`ffmpeg crossfade spawn failed: ${error.message}`));
      });
      process.once("close", (code) => {
        if (probeReady) return;
        reject(
          new Error(
            code && stderr.trim()
              ? `ffmpeg crossfade exited with code ${code}: ${truncate(stderr.trim(), 500)}`
              : "ffmpeg crossfade berhenti sebelum stream audio siap",
          ),
        );
      });
    });

    const probe = Promise.race([demuxProbe(process.stdout), startupFailure]);

    return {
      process,
      sourceProcess: null,
      probe,
      markProbeReady: () => { probeReady = true; },
      stderr: () => stderr,
    };
  }

  maybeResumePlayback(reason = "queue-update") {
    const blockedByStopRequested = this.stopRequested;
    const blockedByCurrent = Boolean(this.current);
    const blockedByEmptyQueue = this.queue.length === 0;
    const blockedByPlayNextPromise = Boolean(this.playNextPromise);
    const playerStatus = this.player.state.status;

    console.log(`[MAYBE_RESUME:${this.guildId}] reason=${reason} | stopRequested=${blockedByStopRequested} | current=${blockedByCurrent} | queueEmpty=${blockedByEmptyQueue} | playNextPromise=${blockedByPlayNextPromise} | playerStatus=${playerStatus}`);

    if (
      this.stopRequested ||
      this.current ||
      this.queue.length === 0 ||
      this.playNextPromise
    ) {
      console.log(`[MAYBE_RESUME:${this.guildId}] Blocked: stopReq=${blockedByStopRequested} current=${blockedByCurrent} emptyQueue=${blockedByEmptyQueue} hasPromise=${blockedByPlayNextPromise}`);
      return;
    }

    if (this.player.state.status === AudioPlayerStatus.Idle) {
      console.log(`[MAYBE_RESUME:${this.guildId}] Player idle with ${this.queue.length} tracks in queue, calling queuePlayNext`);
      void this.queuePlayNext(reason);
    } else {
      console.log(`[MAYBE_RESUME:${this.guildId}] Player not idle (${playerStatus}), skipping`);
    }
  }

  async buildCacheFallbackTrack({
    requester,
    originalQuery = "Cache Fallback",
    preferredQuery = "",
    allowRandom = false,
  } = {}) {
    const excludeCanonicalKeys = new Set([
      this.current?.canonicalKey,
      ...this.queue.map((track) => track.canonicalKey),
      ...this.history.map((track) => track.canonicalKey),
    ]);

    const bestMatch = await this.audioCache.getBestMatchTrack({
      query: preferredQuery || originalQuery,
      excludeCanonicalKeys: [...excludeCanonicalKeys].filter(Boolean),
      requester,
      originalQuery,
    });

    if (bestMatch) {
      return bestMatch;
    }

    if (!allowRandom) {
      return null;
    }

    return this.audioCache.getAutoplayCandidate({
      excludeCanonicalKeys: [...excludeCanonicalKeys].filter(Boolean),
      requester,
      originalQuery,
    });
  }

  async enqueue({ member, textChannel, query }) {
    console.log(`[ENQUEUE:${this.guildId}] enqueue called | query="${truncate(query, 100)}" | requester=${member.displayName} (${member.id}) | current=${this.current ? truncate(this.current.title, 80) : 'null'} | queue=${this.queue.length} | autoplay=${this.autoplay} | autoplayPreparePromise=${Boolean(this.autoplayPreparePromise)}`);

    this.lastTextChannelId = textChannel.id;
    const voiceChannel = member.voice.channel;
    if (!voiceChannel) {
      throw new Error("Kamu harus berada di voice channel terlebih dahulu");
    }

    const requester = { id: member.id, name: member.displayName };
    const requestStartedAt = Date.now();

    if (!isUrl(query)) {
      console.log(`[ENQUEUE:${this.guildId}] Query is not URL, checking local cache first`);
      const localTrack = await this.audioCache.resolveQueryToTrack(query, {
        requester,
        addedAt: requestStartedAt,
        originalQuery: query,
        requestStartedAt,
      });

      if (localTrack) {
        console.log(`[ENQUEUE:${this.guildId}] Found in local cache: "${truncate(localTrack.title, 80)}"`);
        const isFirstPlay = !this.current;
        await this.ensureVoice(voiceChannel);
        this.insertUserTracks([localTrack]);
        void this.publishNowPlaying("queue-update");

        if (!this.current) {
          console.log(`[ENQUEUE:${this.guildId}] isFirstPlay=${isFirstPlay}, calling queuePlayNext("enqueue")`);
          void this.queuePlayNext("enqueue");
        } else {
          console.log(`[ENQUEUE:${this.guildId}] Not first, preloading upcoming tracks`);
          void this.preloadUpcomingTracks();
        }

        if (isFirstPlay && !this.offlineMode) {
          void this.scheduleYoutubeAvailabilityProbe({
            waitForPlaybackStart: true,
          });
        }

        return {
          type: "single",
          fromCache: true,
          offlineMode: this.offlineMode,
          isFirstPlay,
          tracks: [localTrack],
        };
      }

      console.log(`[ENQUEUE:${this.guildId}] Not found in local cache | youtubeStatus=${this.youtubeStatus}`);

      if (this.offlineMode) {
        throw new Error(
          `Mode offline aktif dan cache lokal tidak menemukan "${truncate(query, 120)}".`,
        );
      }

      if (this.youtubeStatus === "down") {
        console.log(`[ENQUEUE:${this.guildId}] YouTube is down, trying cache failover`);
        const fallbackTrack = await this.buildCacheFallbackTrack({
          requester,
          originalQuery: `Cache failover untuk: ${query}`,
          preferredQuery: query,
        });

        if (fallbackTrack) {
          console.log(`[ENQUEUE:${this.guildId}] Cache failover track found: "${truncate(fallbackTrack.title, 80)}"`);
          await this.ensureVoice(voiceChannel);
          this.insertUserTracks([fallbackTrack]);
          void this.publishNowPlaying("queue-update");

          if (!this.current) {
            void this.queuePlayNext("enqueue-failover");
          } else {
            void this.preloadUpcomingTracks();
          }

          return {
            type: "single",
            fromCache: true,
            failover: true,
            tracks: [fallbackTrack],
          };
        } else {
          console.log(`[ENQUEUE:${this.guildId}] No cache failover available either, will try YouTube`);
        }
      }
    } else {
      console.log(`[ENQUEUE:${this.guildId}] Query is a URL`);
      if (this.offlineMode) {
        throw new Error("Mode offline aktif. URL YouTube tidak dapat digunakan.");
      }
    }

    this.youtubeStatus = "unknown";
    this.youtubeFailureReason = null;

    const historyMatch = this.playlists?.findHistoryMatch?.(this.guildId, query) || null;
    if (historyMatch) {
      console.log(`[ENQUEUE:${this.guildId}] History hit, skipping yt-dlp search | title="${truncate(historyMatch.title, 80)}"`);
      await this.ensureVoice(voiceChannel);
      const track = {
        ...historyMatch,
        streamUrl: null,
        preparedAt: null,
        seekSeconds: 0,
        httpHeaders: null,
        metadataPending: false,
        requester,
        addedAt: Date.now(),
        originalQuery: query,
        requestStartedAt: Date.now(),
      };
      this.insertUserTracks([track]);
      void this.publishNowPlaying("queue-update");
      const isFirstPlay = !this.current;
      if (!this.current) {
        void this.queuePlayNext("enqueue-history");
      } else {
        void this.preloadUpcomingTracks();
      }
      return { type: "single", fromHistory: true, tracks: [track], isFirstPlay };
    }

    // Jalankan join voice + resolve metadata secara paralel (hemat 2-4 detik)
    let resolved;
    try {
      console.log(`[ENQUEUE:${this.guildId}] Resolving query via ytdlp and joining voice...`);
      [, resolved] = await Promise.all([
        this.ensureVoice(voiceChannel),
        this.ytdlp.resolve(query),
      ]);
      console.log(`[ENQUEUE:${this.guildId}] Resolve succeeded | type=${resolved.type} | tracks=${resolved.tracks?.length || 0}`);
      this.setYoutubeHealthy();
    } catch (error) {
      console.error(`[ENQUEUE:${this.guildId}] Resolve failed: ${error.message}`);
      const youtubeErrorKind = getYoutubeErrorKind(error);
      const isServiceError = isYoutubeServiceUnavailableError(error);
      const isTrackUnavailable = isYoutubeTrackUnavailableError(error);
      console.log(`[ENQUEUE:${this.guildId}] Error analysis | youtubeErrorKind=${youtubeErrorKind}`);

      if (isTrackUnavailable) {
        this.setYoutubeHealthy();
        throw new Error(
          `Lagu tidak tersedia atau dibatasi oleh YouTube: ${truncate(error.message || "unknown error", 250)}`,
          { cause: error },
        );
      }

      if (!isServiceError) {
        console.log(`[ENQUEUE:${this.guildId}] Non-YouTube error, throwing`);
        throw error;
      }

      console.log(`[ENQUEUE:${this.guildId}] YouTube error, trying cache failover`);
      this.setYoutubeUnavailable(error);
      const fallbackTrack = await this.buildCacheFallbackTrack({
        requester,
        originalQuery: `Cache failover untuk: ${query}`,
        preferredQuery: query,
      });

      if (!fallbackTrack) {
        console.error(`[ENQUEUE:${this.guildId}] No cache fallback available, throwing`);
        throw new Error(
          `YouTube sedang error dan cache lokal kosong: ${truncate(error.message || "unknown error", 250)}`,
        );
      }

      console.log(`[ENQUEUE:${this.guildId}] Cache fallback found: "${truncate(fallbackTrack.title, 80)}"`);
      this.insertUserTracks([fallbackTrack]);
      void this.publishNowPlaying("queue-update");

      if (!this.current) {
        console.log(`[ENQUEUE:${this.guildId}] Calling queuePlayNext("enqueue-failover")`);
        void this.queuePlayNext("enqueue-failover");
      } else {
        void this.preloadUpcomingTracks();
      }

      return {
        type: "single",
        fromCache: true,
        failover: true,
        tracks: [fallbackTrack],
      };
    }

    console.log(`[ENQUEUE:${this.guildId}] YouTube resolve succeeded, building tracks`);
    const tracks = resolved.tracks.map((track) => ({
      ...track,
      requester,
      addedAt: Date.now(),
      originalQuery: query,
      requestStartedAt: Date.now(),
    }));

    if (resolved.type === "playlist" && tracks[0]) {
      console.log(`[ENQUEUE:${this.guildId}] Pre-hydrating first playlist track...`);
      try {
        await this.ytdlp.hydrate(tracks[0]);
      } catch (error) {
        console.warn(
          `[ENQUEUE:${this.guildId}] first playlist track pre-hydrate failed: ${error.message}`,
        );
      }
    }

    console.log(`[ENQUEUE:${this.guildId}] Inserting ${tracks.length} tracks into queue`);
    this.insertUserTracks(tracks);
    void this.publishNowPlaying("queue-update");

    const isFirstPlay = !this.current;
    console.log(`[ENQUEUE:${this.guildId}] isFirstPlay=${isFirstPlay} | resolvedTrackCount=${tracks.length} | resolvedType=${resolved.type}`);
    if (!this.current) {
      console.log(`[ENQUEUE:${this.guildId}] No current track, calling queuePlayNext("enqueue")`);
      void this.queuePlayNext("enqueue");
    } else {
      console.log(`[ENQUEUE:${this.guildId}] Current track exists, calling preloadUpcomingTracks`);
      void this.preloadUpcomingTracks();
    }

    if (isFirstPlay) {
      void this.scheduleYoutubeAvailabilityProbe({
        waitForPlaybackStart: true,
      });
    }

    return { ...resolved, tracks, isFirstPlay };
  }

  insertUserTracks(tracks) {
    const autoplayCount = this.queue.filter(t => t.requester?.id === "autoplay").length;
    console.log(`[INSERT_TRACKS:${this.guildId}] Inserting ${tracks.length} user tracks | queueBefore=${this.queue.length} | autoplayInQueue=${autoplayCount} | tracks=${tracks.map(t => truncate(t.title, 50)).join(', ')}`);

    this.shuffleActive = false;

    // Hapus lagu autoplay lama yang sudah mengantre
    const removed = this.queue.filter(
      (track) => track.requester?.id === "autoplay",
    );
    this.queue = this.queue.filter(
      (track) => track.requester?.id !== "autoplay",
    );

    console.log(`[INSERT_TRACKS:${this.guildId}] Removed ${removed.length} autoplay tracks from queue | queueAfterRemove=${this.queue.length}`);

    // Batalkan/reset referensi background promise autoplay lama jika ada
    if (this.autoplaySeedId) {
      console.log(`[INSERT_TRACKS:${this.guildId}] Resetting autoplaySeedId (was ${this.autoplaySeedId})`);
    }
    this.autoplaySeedId = null;

    this.queue.push(...tracks);
    console.log(`[INSERT_TRACKS:${this.guildId}] Queue after push=${this.queue.length}`);
  }

  async ensureVoice(voiceChannel) {
    console.log(`[VOICE:${this.guildId}] ensureVoice | channelId=${voiceChannel.id} | channelName=${voiceChannel.name}`);
    this.voiceChannelId = voiceChannel.id;
    clearTimeout(this.voiceReconnectTimer);
    this.voiceReconnectTimer = null;
    let connection = getVoiceConnection(this.guildId);

    if (connection) {
      const state = connection.state.status;
      if (state === VoiceConnectionStatus.Ready) {
        return connection;
      }

      if (state === VoiceConnectionStatus.Disconnected) {
        const reason = connection.state.reason;
        const closeCode = connection.state.closeCode;
        if (
          reason === VoiceConnectionDisconnectReason.WebSocketClose &&
          closeCode === 4014
        ) {
          // Kicked from channel — destroy dan beri jeda sebelum buat baru
          connection.destroy();
          await new Promise((r) => setTimeout(r, 500));
          connection = null;
        } else {
          try {
            console.log(`[VOICE:${this.guildId}] Trying connection.rejoin() in ensureVoice...`);
            connection.rejoin({ channelId: voiceChannel.id });
            await entersState(connection, VoiceConnectionStatus.Ready, 20_000);
            return connection;
          } catch {
            console.warn(`[VOICE:${this.guildId}] Rejoin in ensureVoice timed out, recreating connection`);
            connection.destroy();
            await new Promise((r) => setTimeout(r, 500));
            connection = null;
          }
        }
      } else if (
        state === VoiceConnectionStatus.Signalling ||
        state === VoiceConnectionStatus.Connecting
      ) {
        try {
          // Beri toleransi hingga 20s untuk DAVE handshake
          await entersState(connection, VoiceConnectionStatus.Ready, 20_000);
          return connection;
        } catch {
          console.warn(
            `[VOICE:${this.guildId}] Connection stuck in ${state} during ensureVoice, recreating connection`,
          );
          connection.destroy();
          await new Promise((r) => setTimeout(r, 500));
          connection = null;
        }
      } else if (state === VoiceConnectionStatus.Destroyed) {
        connection = null;
      }
    }

    const maxJoinAttempts = 2;
    for (let attempt = 1; attempt <= maxJoinAttempts; attempt++) {
      const debugBuffer = [];
      let debugListener = null;
      let stuckTimer = null;

      if (!connection) {
        connection = joinVoiceChannel({
          guildId: this.guildId,
          channelId: voiceChannel.id,
          adapterCreator: voiceChannel.guild.voiceAdapterCreator,
          selfDeaf: false,
          selfMute: false,
          daveEncryption: true,
          debug: true,
        });
        connection.subscribe(this.player);

        // Log perubahan state untuk debugging DAVE handshake
        connection.on("stateChange", (oldState, newState) => {
          console.log(
            `[voice:${this.guildId}] ${oldState.status} → ${newState.status}`,
          );
        });

        debugListener = (message) => {
          const sanitized = String(message).replace(
            /"token"\s*:\s*"[^"]+"/gi,
            '"token":"[REDACTED]"',
          );
          debugBuffer.push(sanitized);
          if (debugBuffer.length > 20) {
            debugBuffer.shift();
          }
        };
        connection.on("debug", debugListener);
      }

      this.attachConnectionHandlers(connection);

      const controller = new AbortController();
      const timeoutId = setTimeout(() => controller.abort(), 25_000);
      const onStateChangeForStuck = (oldState, newState) => {
        if (
          oldState.status === VoiceConnectionStatus.Connecting &&
          newState.status === VoiceConnectionStatus.Signalling
        ) {
          clearTimeout(stuckTimer);
          stuckTimer = setTimeout(() => {
            console.warn(
              `[VOICE:${this.guildId}] Stuck in signalling after connecting→signalling (attempt ${attempt}/${maxJoinAttempts}), aborting early to retry`,
            );
            controller.abort();
          }, 3_000);
        } else if (newState.status !== VoiceConnectionStatus.Signalling) {
          clearTimeout(stuckTimer);
          stuckTimer = null;
        }
      };
      connection.on("stateChange", onStateChangeForStuck);

      try {
        // Timeout 25 detik per percobaan — DAVE handshake membutuhkan lebih banyak waktu
        await entersState(
          connection,
          VoiceConnectionStatus.Ready,
          controller.signal,
        );
        clearTimeout(timeoutId);
        clearTimeout(stuckTimer);
        connection.off("stateChange", onStateChangeForStuck);
        if (debugListener) {
          connection.off("debug", debugListener);
        }
        break;
      } catch (error) {
        clearTimeout(timeoutId);
        clearTimeout(stuckTimer);
        connection.off("stateChange", onStateChangeForStuck);
        if (debugListener) {
          connection.off("debug", debugListener);
        }
        if (debugBuffer.length > 0) {
          console.warn(
            `[VOICE:${this.guildId}] Voice debug trace (attempt ${attempt}/${maxJoinAttempts}):\n${debugBuffer.join("\n")}`,
          );
        }
        connection.destroy();
        connection = null;

        if (attempt < maxJoinAttempts) {
          console.warn(
            `[VOICE:${this.guildId}] Join attempt ${attempt} failed (${error?.message || "aborted"}), retrying after 800ms...`,
          );
          await new Promise((r) => setTimeout(r, 800));
          continue;
        }

        const isAborted =
          error?.name === "AbortError" ||
          error?.message === "The operation was aborted";
        throw new Error(
          isAborted
            ? "Voice connection gagal siap dalam 30 detik. Handshake DAVE/E2EE belum selesai — coba lagi atau hubungi server Discord."
            : `Voice connection gagal: ${error.message}`,
        );
      }
    }

    this.resetIdleTimer();
    this.voiceReconnectAttempts = 0;
    this.voiceDisconnectNotified = false;
    this.refreshEmptyChannelTimeout();
    return connection;
  }

  attachConnectionHandlers(connection) {
    if (connection.__omniaHandlersAttached) {
      return;
    }

    connection.__omniaHandlersAttached = true;
    connection.on(VoiceConnectionStatus.Ready, () => {
      this.clearVoiceStateWatchdog();
      this.voiceReconnectAttempts = 0;
      this.voiceDisconnectNotified = false;
      if (
        this.current &&
        (this.pausedForVoiceReconnect ||
          this.player.state.status === AudioPlayerStatus.Paused)
      ) {
        this.player.unpause();
      }
      this.pausedForVoiceReconnect = false;
    });

    connection.on(VoiceConnectionStatus.Disconnected, () => {
      this.clearVoiceStateWatchdog();
      void this.handleVoiceDisconnected(connection);
    });

    connection.on("stateChange", (oldState, newState) => {
      if (
        oldState.status === VoiceConnectionStatus.Ready &&
        (newState.status === VoiceConnectionStatus.Signalling ||
          newState.status === VoiceConnectionStatus.Connecting)
      ) {
        // Jika koneksi keluar dari Ready ke Signalling/Connecting (misal Discord voice server migration),
        // mulai watchdog agar jika tidak kembali Ready dalam 15 detik, otomatis auto-reconnect.
        this.startVoiceStateWatchdog();
      } else if (newState.status === VoiceConnectionStatus.Ready) {
        this.clearVoiceStateWatchdog();
      }
    });

    connection.on("error", (error) => {
      console.error(
        `[VOICE_ERROR:${this.guildId}] Voice connection error:`,
        error?.message || error,
      );
      if (
        connection.state.status !== VoiceConnectionStatus.Ready &&
        !this.stopRequested
      ) {
        this.scheduleVoiceReconnect();
      }
    });
  }

  clearVoiceStateWatchdog() {
    clearTimeout(this.voiceStateWatchdogTimer);
    this.voiceStateWatchdogTimer = null;
  }

  startVoiceStateWatchdog(timeoutMs = 30_000) {
    this.clearVoiceStateWatchdog();
    this.voiceStateWatchdogTimer = setTimeout(() => {
      this.voiceStateWatchdogTimer = null;
      const connection = getVoiceConnection(this.guildId);
      if (
        connection &&
        connection.state.status !== VoiceConnectionStatus.Ready &&
        !this.stopRequested
      ) {
        console.warn(
          `[VOICE:${this.guildId}] Voice connection stuck in ${connection.state.status} for ${timeoutMs}ms, triggering auto-reconnect`,
        );
        if (
          !this.pausedForVoiceReconnect &&
          this.player.state.status === AudioPlayerStatus.Playing
        ) {
          this.pausedForVoiceReconnect = this.player.pause();
        }
        this.scheduleVoiceReconnect();
      }
    }, timeoutMs);
  }

  async handleVoiceDisconnected(connection) {
    if (this.stopRequested) {
      return;
    }

    if (
      !this.pausedForVoiceReconnect &&
      this.player.state.status === AudioPlayerStatus.Playing
    ) {
      this.pausedForVoiceReconnect = this.player.pause();
    }

    const reason = connection.state.reason;
    const closeCode = connection.state.closeCode;

    // 1. Jika 4014 (kicked dari channel atau dipindah channel oleh user/admin)
    if (
      reason === VoiceConnectionDisconnectReason.WebSocketClose &&
      closeCode === 4014
    ) {
      try {
        await entersState(connection, VoiceConnectionStatus.Connecting, 5_000);
        await entersState(connection, VoiceConnectionStatus.Ready, 20_000);
        return;
      } catch {
        this.scheduleVoiceReconnect();
        return;
      }
    }

    // 2. Disconnect biasa (server migration, connection reset, DAVE epoch change)
    // Coba native connection.rejoin() terlebih dahulu (maks 3 kali percobaan cepat)
    if (connection.rejoinAttempts < 3) {
      const delay = Math.min((connection.rejoinAttempts + 1) * 1_500, 5_000);
      await new Promise((r) => setTimeout(r, delay));
      if (connection.state.status === VoiceConnectionStatus.Disconnected) {
        console.log(
          `[VOICE:${this.guildId}] Calling connection.rejoin() | attempt=${connection.rejoinAttempts + 1}`,
        );
        connection.rejoin();
      }
      try {
        await entersState(connection, VoiceConnectionStatus.Ready, 20_000);
        console.log(`[VOICE:${this.guildId}] Native connection.rejoin() succeeded!`);
        return;
      } catch (err) {
        console.warn(
          `[VOICE:${this.guildId}] Native rejoin failed to reach Ready:`,
          err.message,
        );
      }
    }

    // 3. Jika native rejoin tidak membuahkan hasil, jadwalkan reconnect penuh
    this.scheduleVoiceReconnect();
  }

  scheduleVoiceReconnect() {
    if (
      this.voiceReconnectPromise ||
      this.voiceReconnectTimer ||
      this.stopRequested ||
      !this.voiceChannelId
    ) {
      return;
    }

    const attempt = this.voiceReconnectAttempts + 1;
    const delayMs = Math.min(
      VOICE_RECONNECT_BASE_DELAY_MS * 2 ** Math.max(0, attempt - 1),
      VOICE_RECONNECT_MAX_DELAY_MS,
    );

    this.voiceReconnectTimer = setTimeout(() => {
      this.voiceReconnectTimer = null;
      this.voiceReconnectPromise = this.recoverVoiceConnection(attempt).finally(
        () => {
          this.voiceReconnectPromise = null;
        },
      );
      void this.voiceReconnectPromise;
    }, delayMs);

    if (!this.voiceDisconnectNotified) {
      this.voiceDisconnectNotified = true;
      void this.sendStatusMessage(
        "Koneksi voice terputus. Bot akan mencoba reconnect otomatis.",
      );
    }
  }

  async recoverVoiceConnection(attempt = this.voiceReconnectAttempts + 1) {
    if (!this.voiceChannelId) {
      return;
    }

    const channel = await this.client.channels
      .fetch(this.voiceChannelId)
      .catch(() => null);
    if (!channel?.isVoiceBased?.()) {
      this.voiceReconnectAttempts = 0;
      this.pausedForVoiceReconnect = false;
      this.setNormalMode("voice-channel-unavailable");
      await this.sendStatusMessage(
        "Voice channel tidak ditemukan untuk reconnect otomatis.",
      );
      return;
    }

    try {
      this.voiceReconnectAttempts = attempt;
      const connection = getVoiceConnection(this.guildId);
      if (connection) {
        connection.destroy();
        // Beri jeda 800ms agar Discord Gateway tuntas memproses state disconnect
        // sebelum instance VoiceConnection baru mendaftar (menghindari race condition)
        await new Promise((r) => setTimeout(r, 800));
      }
      await this.ensureVoice(channel);
      if (
        this.current &&
        (this.pausedForVoiceReconnect ||
          this.player.state.status === AudioPlayerStatus.Paused)
      ) {
        this.player.unpause();
      }
      this.pausedForVoiceReconnect = false;
      await this.sendStatusMessage(
        "Koneksi voice terputus. Berhasil reconnect otomatis.",
      );
    } catch (error) {
      const shouldRetry =
        attempt < VOICE_RECONNECT_MAX_ATTEMPTS && !this.stopRequested;
      if (shouldRetry) {
        await this.sendStatusMessage(
          `Reconnect voice otomatis gagal (${attempt}/${VOICE_RECONNECT_MAX_ATTEMPTS}): ${truncate(error.message || "unknown error", 160)}. Akan coba lagi.`,
        );
        this.scheduleVoiceReconnect();
        return;
      }

      this.pausedForVoiceReconnect = false;
      this.setNormalMode("voice-reconnect-failed");
      await this.sendStatusMessage(
        `Reconnect voice otomatis gagal setelah ${attempt} percobaan: ${truncate(error.message || "unknown error", 300)}. Gunakan /reconnect atau /play lagi.`,
      );
    }
  }

  resetIdleTimer() {
    clearTimeout(this.idleTimeout);
    if (this.mode247) {
      this.idleTimeout = null;
      return;
    }
    this.idleTimeout = setTimeout(() => {
      void this.sendStatusMessage(
        `Tidak ada lagu yang diputar selama ${Math.round(config.defaultIdleTimeoutMs / 60000)} menit. Bot disconnect otomatis.`,
      );
      void this.stop({ disconnect: true });
    }, config.defaultIdleTimeoutMs);
  }

  clearEmptyChannelTimeout() {
    clearTimeout(this.emptyChannelTimeout);
    this.emptyChannelTimeout = null;
  }

  scheduleEmptyChannelTimeout() {
    if (
      this.mode247 ||
      this.emptyChannelTimeout ||
      !this.voiceChannelId ||
      this.stopRequested
    ) {
      return;
    }

    this.emptyChannelTimeout = setTimeout(() => {
      this.emptyChannelTimeout = null;
      void this.sendStatusMessage(
        `Tidak ada listener di voice channel selama ${Math.round(config.emptyChannelTimeoutMs / 60000)} menit. Playback dihentikan dan bot disconnect.`,
      );
      void this.stop({ disconnect: true });
    }, config.emptyChannelTimeoutMs);
  }

  async refreshEmptyChannelTimeout() {
    if (!this.voiceChannelId) {
      this.clearEmptyChannelTimeout();
      return;
    }

    const channel = await this.client.channels
      .fetch(this.voiceChannelId)
      .catch(() => null);
    if (!channel?.isVoiceBased?.()) {
      this.clearEmptyChannelTimeout();
      return;
    }

    const hasHumanListener = channel.members?.some(
      (member) => !member.user?.bot,
    );
    if (hasHumanListener) {
      this.clearEmptyChannelTimeout();
      return;
    }

    this.scheduleEmptyChannelTimeout();
  }

  handleTrackCompletion(track) {
    console.log(`[TRACK_COMPLETE:${this.guildId}] Track completed naturally | title=${
      truncate(track.title, 80)
    } | loopMode=${this.loopMode} | queueBefore=${this.queue.length} | historyBefore=${this.history.length}`);

    if (this.loopMode === "track") {
      console.log(`[TRACK_COMPLETE:${this.guildId}] loopMode=track, unshifting clone back to queue`);
      this.queue.unshift(cloneTrack(track));
    } else if (this.loopMode === "queue") {
      console.log(`[TRACK_COMPLETE:${this.guildId}] loopMode=queue, pushing clone to end of queue`);
      this.queue.push(cloneTrack(track));
    } else {
      console.log(`[TRACK_COMPLETE:${this.guildId}] loopMode=off, not re-adding to queue`);
    }

    track.seekSeconds = 0;
    this.history.push(track);
    if (this.history.length > 25) {
      this.history = this.history.slice(-25);
    }
    if (this.queue.length <= 1) {
      this.shuffleActive = false;
    }
    console.log(`[TRACK_COMPLETE:${this.guildId}] After completion | queue=${this.queue.length} | history=${this.history.length} | shuffleActive=${this.shuffleActive}`);
  }

  addLyricMessage(msg) {
    if (!msg) return;
    this.lyricMessages.push(msg);
    if (this.lyricMessages.length > 10) {
      const oldest = this.lyricMessages.shift();
      oldest?.delete().catch(() => null);
    }
  }

  clearLyricMessages() {
    for (const msg of this.lyricMessages) {
      msg.delete().catch(() => null);
    }
    this.lyricMessages = [];
  }

  buildDisabledControlRows() {
    return [
      new ActionRowBuilder().addComponents(
        new ButtonBuilder()
          .setCustomId("player:toggle")
          .setEmoji("⏸️")
          .setStyle(ButtonStyle.Primary)
          .setDisabled(true),
        new ButtonBuilder()
          .setCustomId("player:skip")
          .setEmoji("⏭️")
          .setStyle(ButtonStyle.Secondary)
          .setDisabled(true),
        new ButtonBuilder()
          .setCustomId("player:stop")
          .setEmoji("⏹️")
          .setStyle(ButtonStyle.Danger)
          .setDisabled(true),
        new ButtonBuilder()
          .setCustomId("player:shuffle")
          .setEmoji("🔀")
          .setStyle(ButtonStyle.Secondary)
          .setDisabled(true),
      ),
      new ActionRowBuilder().addComponents(
        new ButtonBuilder()
          .setCustomId("player:autoplay")
          .setEmoji("✨")
          .setStyle(ButtonStyle.Secondary)
          .setDisabled(true),
        new ButtonBuilder()
          .setCustomId("player:loop")
          .setEmoji("🔁")
          .setStyle(ButtonStyle.Secondary)
          .setDisabled(true),
        new ButtonBuilder()
          .setCustomId("player:queue")
          .setEmoji("📋")
          .setStyle(ButtonStyle.Secondary)
          .setDisabled(true),
        new ButtonBuilder()
          .setCustomId("player:lyrics")
          .setEmoji("🎤")
          .setStyle(ButtonStyle.Secondary)
          .setDisabled(true),
      ),
    ];
  }

  async publishIdleMessage() {
    console.log(`[PUBLISH:${this.guildId}] publishIdleMessage called | lastTextChannelId=${this.lastTextChannelId || 'null'} | queue=${this.queue.length} | current=${Boolean(this.current)} | autoplay=${this.autoplay}`);
    const runUpdate = async () => {
      if (!this.lastTextChannelId) {
        console.log(`[PUBLISH:${this.guildId}] No lastTextChannelId, skipping idle message`);
        return;
      }
      const channel = await this.client.channels
        .fetch(this.lastTextChannelId)
        .catch(() => null);
      if (!channel?.isTextBased()) {
        console.log(`[PUBLISH:${this.guildId}] Channel not text-based or not found`);
        return;
      }

      const embed = new EmbedBuilder()
        .setColor(0xf1c40f)
        .setAuthor({ name: "Player Idle" })
        .setTitle("Tidak ada lagu yang sedang diputar")
        .setDescription(
          [
            "Queue habis dan tidak ada lagu berikutnya yang bisa diputar.",
            "",
            `Bot akan disconnect otomatis dalam <t:${nowUnixPlus(config.defaultIdleTimeoutMs)}:R> jika belum ada lagu lagi.`,
          ].join("\n"),
        )
        .setFooter({ text: "Powered by Kubiku Technology" });
      const components = this.buildDisabledControlRows();

      if (this.currentMessage) {
        try {
          this.currentMessage = await this.currentMessage.edit({
            embeds: [embed],
            components,
          });
          return;
        } catch {
          this.currentMessage = null;
        }
      }

      this.currentMessage = await channel.send({ embeds: [embed], components });
    };

    this.nowPlayingUpdatePromise = this.nowPlayingUpdatePromise
      .then(runUpdate, runUpdate)
      .catch(() => null);

    await this.nowPlayingUpdatePromise;
  }

  async preloadUpcomingTracks() {
    const nextTrack = this.queue[0];
    console.log(`[PRELOAD:${this.guildId}] preloadUpcomingTracks | nextTrack=${nextTrack ? truncate(nextTrack.title, 80) : 'null'} | inFlight=${nextTrack?.id ? this.preloadInFlight.has(nextTrack.id) : 'N/A'} | queue=${this.queue.length}`);

    if (!nextTrack?.id || this.preloadInFlight.has(nextTrack.id)) {
      console.log(`[PRELOAD:${this.guildId}] Skipping: no nextTrack or already in flight`);
      return;
    }

    this.preloadInFlight.add(nextTrack.id);
    console.log(`[PRELOAD:${this.guildId}] Preloading track "${truncate(nextTrack.title, 80)}" (id=${nextTrack.id})`);
    try {
      await this.prepareTrackForPlayback(nextTrack, {
        trigger: "preload",
        allowBackgroundDownload: true,
      });
      console.log(`[PRELOAD:${this.guildId}] Preload successful for "${truncate(nextTrack.title, 80)}"`);
    } catch (error) {
      console.warn(
        `[PRELOAD:${this.guildId}] preload failed for ${nextTrack.title}: ${error.message}`,
      );
    } finally {
      this.preloadInFlight.delete(nextTrack.id);
      console.log(`[PRELOAD:${this.guildId}] Preload finished for id=${nextTrack.id}`);
    }
  }

  async prepareTrackForPlayback(
    track,
    { trigger = "play", allowBackgroundDownload = false } = {},
  ) {
    console.log(`[PREPARE:${this.guildId}] prepareTrackForPlayback | title="${truncate(track?.title || 'unknown', 80)}" | trigger=${trigger} | localPath=${Boolean(track?.localPath)} | streamUrl=${Boolean(track?.streamUrl)} | youtubeStatus=${this.youtubeStatus} | metadataPending=${track?.metadataPending}`);

    if (track.localPath) {
      console.log(`[PREPARE:${this.guildId}] Already has localPath, using cache`);
      track.cacheStatus = "cached";
      track.cacheError = null;
      return track;
    }

    console.log(`[PREPARE:${this.guildId}] Checking audio cache for local reference...`);
    await this.audioCache.hydrateLocalReference(track);

    if (track.localPath) {
      console.log(`[PREPARE:${this.guildId}] Found in audio cache: ${track.localPath}`);
      track.cacheStatus = "cached";
      track.cacheError = null;
      return track;
    }

    console.log(`[PREPARE:${this.guildId}] Not in cache, need stream URL`);

    if (this.offlineMode) {
      throw new Error(
        `Mode offline aktif dan "${truncate(track.title, 80)}" tidak tersedia di cache lokal.`,
      );
    }

    if (this.youtubeStatus === "down") {
      console.error(`[PREPARE:${this.guildId}] YouTube is down, throwing`);
      throw createYoutubeServiceError(
        "YouTube sedang error, playback dibatasi ke lagu cache lokal.",
      );
    }

    if (track.metadataPending) {
      console.log(`[PREPARE:${this.guildId}] Track has pending metadata, hydrating...`);
      await this.ytdlp.hydrateMetadata(track);
      console.log(`[PREPARE:${this.guildId}] Metadata hydrated`);
    }

    track.cacheStatus = track.localPath ? "cached" : "skipped";
    track.cacheError = null;

    return track;
  }

  async prepareAutoplayTrack() {
    const seed = this.current || this.history[this.history.length - 1];
    const seedKey = getTrackIdentity(seed);
    console.log(`[AUTOPLAY:${this.guildId}] prepareAutoplayTrack called | autoplay=${this.autoplay} | seed=${seed ? truncate(seed.title, 80) : 'null'} | seedKey=${seedKey || 'null'} | queue=${this.queue.length} | current=${this.current ? truncate(this.current.title, 80) : 'null'} | historyLast=${this.history.length > 0 ? truncate(this.history[this.history.length-1].title, 50) : 'none'} | autoplayPreparePromise=${Boolean(this.autoplayPreparePromise)} | autoplaySeedId=${this.autoplaySeedId || 'null'}`);

    if (!this.autoplay || !seed) {
      console.log(`[AUTOPLAY:${this.guildId}] Skipping: autoplay=${this.autoplay} seed=${Boolean(seed)}`);
      return;
    }

    if (this.queue.length > 0) {
      console.log(`[AUTOPLAY:${this.guildId}] Queue has ${this.queue.length} tracks, preloading instead of autoplay`);
      await this.preloadUpcomingTracks();
      return;
    }

    const hasAutoplayQueued = this.queue.some(
      (track) => track.requester?.id === "autoplay",
    );
    if (hasAutoplayQueued) {
      console.log(`[AUTOPLAY:${this.guildId}] Autoplay track already queued, skipping`);
      return;
    }

    if (this.autoplayPreparePromise && this.autoplaySeedId === seedKey) {
      console.log(`[AUTOPLAY:${this.guildId}] Waiting for existing autoplayPreparePromise with same seedKey`);
      await this.autoplayPreparePromise;
      // Cek apakah promise tadi benar-benar menghasilkan track di queue
      const gotTrack = this.queue.some(
        (track) => track.requester?.id === "autoplay",
      );
      if (gotTrack) {
        console.log(`[AUTOPLAY:${this.guildId}] Existing promise added track, queue now has ${this.queue.length} tracks`);
        return;
      }
      // Promise selesai tapi gagal push track — reset state dan lanjut retry
      this.autoplayPreparePromise = null;
      this.autoplaySeedId = null;
      console.log(`[AUTOPLAY:${this.guildId}] autoplay promise selesai tanpa hasil, retry...`);
    }

    this.autoplaySeedId = seedKey;
    console.log(`[AUTOPLAY:${this.guildId}] Starting autoplay preparation | seedKey=${seedKey} | youtubeStatus=${this.youtubeStatus}`);

    this.autoplayPreparePromise = (async () => {
      try {
        const enqueueCacheAutoplay = async (
          originalQuery = "Cache Autoplay",
        ) => {
          console.log(`[AUTOPLAY:${this.guildId}] Trying cache autoplay | originalQuery="${originalQuery}" | seedKey=${seedKey}`);
          const cached = await this.buildCacheFallbackTrack({
            requester: { id: "autoplay", name: "Autoplay Cache" },
            originalQuery,
            preferredQuery: `${seed.title || ""} ${seed.uploader || ""}`.trim(),
            allowRandom: true,
          });

          if (cached && this.autoplaySeedId === seedKey) {
            console.log(`[AUTOPLAY:${this.guildId}] Cache autoplay found track: "${truncate(cached.title, 80)}"`);
            this.queue.push(cached);
            this.shuffleActive = false;
            void this.publishNowPlaying("queue-update");
            console.log(`[AUTOPLAY:${this.guildId}] Calling maybeResumePlayback after cache autoplay`);
            this.maybeResumePlayback("autoplay-cache-ready");
          } else {
            console.log(`[AUTOPLAY:${this.guildId}] Cache autoplay: no track found or seedId changed | cached=${Boolean(cached)} seedIdMatch=${this.autoplaySeedId === seedKey}`);
          }
          return Boolean(cached);
        };

        if (this.offlineMode || this.youtubeStatus === "down") {
          console.log(`[AUTOPLAY:${this.guildId}] YouTube is down, trying cache`);
          await enqueueCacheAutoplay("Cache Autoplay");
          return;
        }

        if (needsAutoplaySeedHydration(seed)) {
          console.log(`[AUTOPLAY:${this.guildId}] Seed needs hydration, calling hydrateMetadata`);
          await this.ytdlp.hydrateMetadata(seed);
          console.log(`[AUTOPLAY:${this.guildId}] Seed hydrated`);
        }

        let query;
        if (seed.source === "youtube" && seed.id && seed.id.length === 11) {
          query = `https://www.youtube.com/watch?v=${seed.id}&list=RD${seed.id}`;
          console.log(`[AUTOPLAY:${this.guildId}] Using YouTube mix query for autoplay: ${query}`);
        } else {
          query = `ytsearch5:${seed.uploader || seed.title} best hits audio`;
          console.log(`[AUTOPLAY:${this.guildId}] Using search query for autoplay: ${query}`);
        }

        console.log(`[AUTOPLAY:${this.guildId}] Resolving autoplay query...`);
        const auto = await this.ytdlp.resolve(query);
        console.log(`[AUTOPLAY:${this.guildId}] Resolve returned ${auto.tracks.length} tracks`);

        const candidates = auto.tracks.filter(
          (t) => t.id !== seed.id && !this.history.some((h) => h.id === t.id),
        );
        console.log(`[AUTOPLAY:${this.guildId}] Filtered candidates: ${candidates.length} tracks (excluded seed and history)`);

        const chosen =
          candidates.length > 0
            ? candidates[
                Math.floor(Math.random() * Math.min(candidates.length, 5))
              ]
            : auto.tracks[0];

        if (!chosen) {
          console.log(`[AUTOPLAY:${this.guildId}] No track chosen from autoplay results`);
          return;
        }

        console.log(`[AUTOPLAY:${this.guildId}] Chosen track: "${truncate(chosen.title, 80)}" (id=${chosen.id})`);

        const prepared = {
          ...chosen,
          requester: { id: "autoplay", name: "Autoplay" },
          addedAt: Date.now(),
          originalQuery: "Autoplay Suggestion",
        };

        console.log(`[AUTOPLAY:${this.guildId}] Hydrating chosen track...`);
        await this.ytdlp.hydrate(prepared);
        console.log(`[AUTOPLAY:${this.guildId}] Track hydrated | localPath=${Boolean(prepared.localPath)} | streamUrl=${Boolean(prepared.streamUrl)}`);

        // Abaikan push jika referensi seed sudah di-reset oleh enqueue manual user
        if (this.autoplaySeedId !== seedKey) {
          console.log(`[AUTOPLAY:${this.guildId}] seedId changed after hydration, aborting push | expected=${seedKey} actual=${this.autoplaySeedId}`);
          return;
        }

        const isDuplicate = (track) => {
          if (track.id && prepared.id && track.id === prepared.id) return true;
          if (
            track.canonicalKey &&
            prepared.canonicalKey &&
            track.canonicalKey === prepared.canonicalKey
          )
            return true;
          return false;
        };

        const existsInQueue = this.queue.some(isDuplicate);
        const existsInHistory = this.history.some(isDuplicate);
        const isCurrent = this.current && isDuplicate(this.current);

        console.log(`[AUTOPLAY:${this.guildId}] Duplicate check | inQueue=${existsInQueue} | inHistory=${existsInHistory} | isCurrent=${isCurrent}`);

        if (!existsInQueue && !existsInHistory && !isCurrent) {
          console.log(`[AUTOPLAY:${this.guildId}] Pushing autoplay track to queue | queueBefore=${this.queue.length}`);
          this.queue.push(prepared);
          this.shuffleActive = false;
          void this.publishNowPlaying("queue-update");
          console.log(`[AUTOPLAY:${this.guildId}] Calling maybeResumePlayback | queueAfter=${this.queue.length} | playerStatus=${this.player.state.status}`);
          this.maybeResumePlayback("autoplay-ready");
        } else {
          console.log(`[AUTOPLAY:${this.guildId}] Track is duplicate, trying secondary search or cache fallback...`);
          let fallbackChosen = null;
          try {
            const fallbackQuery = `ytsearch5:${seed.uploader || seed.title} top songs`;
            const searchAuto = await this.ytdlp.resolve(fallbackQuery);
            const freshCandidates = searchAuto.tracks.filter(
              (t) => t.id !== seed.id && !this.history.some((h) => h.id === t.id) && !this.queue.some((q) => q.id === t.id),
            );
            if (freshCandidates.length > 0) {
              fallbackChosen = freshCandidates[Math.floor(Math.random() * Math.min(freshCandidates.length, 3))];
            }
          } catch {
            fallbackChosen = null;
          }

          if (fallbackChosen && this.autoplaySeedId === seedKey) {
            const fallbackPrepared = {
              ...fallbackChosen,
              requester: { id: "autoplay", name: "Autoplay" },
              addedAt: Date.now(),
              originalQuery: "Autoplay Secondary Search",
            };
            await this.ytdlp.hydrate(fallbackPrepared);
            if (this.autoplaySeedId === seedKey) {
              this.queue.push(fallbackPrepared);
              this.shuffleActive = false;
              void this.publishNowPlaying("queue-update");
              this.maybeResumePlayback("autoplay-ready");
              return;
            }
          }

          await enqueueCacheAutoplay("Autoplay Duplicate Failover");
        }
      } catch (error) {
        console.error(`[AUTOPLAY:${this.guildId}] autoplay prepare error:`, error.message);
        const isServiceError =
          isYoutubeServiceUnavailableError(error) ||
          isTransientNetworkError(error);
        const isTrackUnavailable = isYoutubeTrackUnavailableError(error);
        const canFailoverToCache =
          !isTrackUnavailable &&
          (isServiceError || this.youtubeStatus === "down");

        console.log(`[AUTOPLAY:${this.guildId}] Error analysis | canFailoverToCache=${canFailoverToCache} | youtubeErrorKind=${getYoutubeErrorKind(error)} | isNetworkError=${isTransientNetworkError(error)} | youtubeStatus=${this.youtubeStatus}`);

        if (isTrackUnavailable) {
          this.setYoutubeHealthy();
        }

        if (canFailoverToCache) {
          this.setYoutubeUnavailable(error);
          console.log(`[AUTOPLAY:${this.guildId}] Trying cache failover after error`);
          const enqueued = await this.buildCacheFallbackTrack({
            requester: { id: "autoplay", name: "Autoplay Cache" },
            originalQuery: `Cache failover autoplay: ${seed.title || "Unknown"}`,
            preferredQuery: `${seed.title || ""} ${seed.uploader || ""}`.trim(),
            allowRandom: true,
          });

          if (enqueued && this.autoplaySeedId === seedKey) {
            console.log(`[AUTOPLAY:${this.guildId}] Cache failover track found: "${truncate(enqueued.title, 80)}"`);
            this.queue.push(enqueued);
            this.shuffleActive = false;
            void this.publishNowPlaying("queue-update");
            console.log(`[AUTOPLAY:${this.guildId}] Calling maybeResumePlayback after cache failover`);
            this.maybeResumePlayback("autoplay-failover-ready");
            return;
          } else {
            console.log(`[AUTOPLAY:${this.guildId}] Cache failover: no track found or seedId changed`);
          }
        }

        console.warn(
          `[AUTOPLAY:${this.guildId}] autoplay prepare failed:`,
          error.message,
        );
      } finally {
        if (this.autoplaySeedId === seedKey || this.autoplaySeedId === null) {
          console.log(`[AUTOPLAY:${this.guildId}] Cleaning up autoplayPreparePromise | seedIdMatch=${this.autoplaySeedId === seedKey} | seedIdIsNull=${this.autoplaySeedId === null}`);
          this.autoplayPreparePromise = null;
        } else {
          console.log(`[AUTOPLAY:${this.guildId}] NOT cleaning up promise - seedId changed | current=${this.autoplaySeedId} | expected=${seedKey}`);
        }
      }
    })();

    console.log(`[AUTOPLAY:${this.guildId}] Waiting for autoplayPreparePromise to complete...`);
    await this.autoplayPreparePromise;
    console.log(`[AUTOPLAY:${this.guildId}] autoplayPreparePromise completed | queue=${this.queue.length}`);
  }

  async queuePlayNext(reason = "manual") {
    console.log(`[QUEUE_NEXT:${this.guildId}] queuePlayNext called | reason=${reason} | hasExistingPromise=${Boolean(this.playNextPromise)} | queue=${this.queue.length} | current=${Boolean(this.current)} | stopRequested=${this.stopRequested}`);

    const previous = this.playNextPromise || Promise.resolve();
    const nextRun = previous
      .catch((err) => {
        console.error(`[QUEUE_NEXT:${this.guildId}] previous playNext failed:`, err?.message || err);
      })
      .then(() => this.playNext(reason))
      .catch((err) => {
        console.error(`[QUEUE_NEXT:${this.guildId}] playNext failed:`, err?.message || err);
      });
    this.playNextPromise = nextRun.finally(() => {
      if (this.playNextPromise === nextRun) {
        console.log(`[QUEUE_NEXT:${this.guildId}] playNextPromise cleared after completion (reason=${reason})`);
        this.playNextPromise = null;
      }
    });
    return this.playNextPromise;
  }

  async playNext(reason = "manual") {
    console.log(`[PLAYNEXT:${this.guildId}] playNext called | reason=${reason} | queue=${this.queue.length} | current=${this.current ? truncate(this.current.title, 80) : 'null'} | autoplay=${this.autoplay} | sleepUntil=${this.sleepUntil ? new Date(this.sleepUntil).toISOString() : 'null'} | stopRequested=${this.stopRequested} | consecutiveErrors=${this.consecutiveErrors}`);

    clearTimeout(this.idleTimeout);

    if (this.sleepUntil && Date.now() >= this.sleepUntil) {
      console.log(`[PLAYNEXT:${this.guildId}] Sleep timer expired, stopping`);
      await this.stop({ disconnect: true });
      return;
    }

    if (this.queue.length === 0 && this.autoplay) {
      console.log(`[PLAYNEXT:${this.guildId}] Queue empty with autoplay=true | autoplayPreparePromise=${Boolean(this.autoplayPreparePromise)} | autoplaySeedId=${this.autoplaySeedId || 'null'}`);
      // Jika masih ada background autoplay preparation dari toggleAutoplay(), tunggu dulu
      if (this.autoplayPreparePromise) {
        console.log(`[PLAYNEXT:${this.guildId}] Waiting for existing autoplayPreparePromise...`);
        await this.autoplayPreparePromise;
        console.log(`[PLAYNEXT:${this.guildId}] autoplayPreparePromise resolved | queue after=${this.queue.length}`);
      }
      // Jika background task gagal menambahkan track, coba prepare dari sini
      if (this.queue.length === 0) {
        console.log(`[PLAYNEXT:${this.guildId}] Queue still empty after waiting, calling prepareAutoplayTrack directly`);
        this.autoplaySeedId = null;
        await this.prepareAutoplayTrack();
        console.log(`[PLAYNEXT:${this.guildId}] prepareAutoplayTrack finished | queue=${this.queue.length}`);
      } else {
        console.log(`[PLAYNEXT:${this.guildId}] Queue has ${this.queue.length} tracks after waiting for autoplay promise`);
      }
    } else {
      console.log(`[PLAYNEXT:${this.guildId}] No autoplay needed: queueEmpty=${this.queue.length === 0} autoplay=${this.autoplay}`);
    }

    const next = this.queue.shift();
    this.current = next || null;
    console.log(`[PLAYNEXT:${this.guildId}] Next track: ${next ? truncate(next.title, 80) : 'null'} | queueAfterShift=${this.queue.length}`);

    if (!next) {
      console.log(`[PLAYNEXT:${this.guildId}] No next track, publishing idle message`);
      this.setNormalMode("queue-finished");
      this.skipTransitionActive = false;
      await this.publishIdleMessage();
      this.resetIdleTimer();
      return;
    }

    this.playNonce += 1;
    const nonce = this.playNonce;
    console.log(`[PLAYNEXT:${this.guildId}] Start processing track | nonce=${nonce} | title="${truncate(next.title, 80)}" | localPath=${Boolean(next.localPath)} | streamUrl=${Boolean(next.streamUrl)} | metadataPending=${next.metadataPending} | seekSeconds=${next.seekSeconds} | requester=${next.requester?.name || 'unknown'}`);

    const metrics = {
      requestStartedAt: next.requestStartedAt || next.addedAt || Date.now(),
      playNextStartedAt: Date.now(),
      hydrateMs: 0,
      pipelineMs: 0,
      logged: false,
    };

    try {
      // Jika track ini sedang di-preload oleh preloadUpcomingTracks(),
      // tunggu preload selesai dulu (maks 30 detik) supaya tidak terjadi
      // dua panggilan yt-dlp bersamaan untuk track yang sama.
      if (next.id && this.preloadInFlight.has(next.id)) {
        console.log(`[PLAYNEXT:${this.guildId}] Track is being preloaded, waiting for preload to finish...`);
        const waitStart = Date.now();
        while (this.preloadInFlight.has(next.id)) {
          if (Date.now() - waitStart > 30_000) {
            console.warn(
              `[PLAYNEXT:${this.guildId}] preload for "${truncate(next.title, 80)}" taking too long, proceeding anyway`,
            );
            break;
          }
          await new Promise((resolve) => setTimeout(resolve, 150));
        }
        console.log(`[PLAYNEXT:${this.guildId}] Preload wait finished | waited=${Date.now() - waitStart}ms`);
      }

      const hydrateStartedAt = Date.now();
      console.log(`[PLAYNEXT:${this.guildId}] Calling prepareTrackForPlayback | trigger=${reason}`);
      await withTimeout(
        this.prepareTrackForPlayback(next, {
          trigger: reason,
          allowBackgroundDownload: false,
        }),
        TRACK_PREPARE_TIMEOUT_MS,
        "persiapan track",
      );
      metrics.hydrateMs = Date.now() - hydrateStartedAt;
      console.log(`[PLAYNEXT:${this.guildId}] prepareTrackForPlayback done | hydrateMs=${metrics.hydrateMs}ms | localPath=${Boolean(next.localPath)} | streamUrl=${Boolean(next.streamUrl)} | cacheStatus=${next.cacheStatus || 'none'}`);

      const pipelineStartedAt = Date.now();
      const useFadeIn = Boolean(this.finishedTrack) && reason === "idle";
      console.log(`[PLAYNEXT:${this.guildId}] Creating audio pipeline | useFadeIn=${useFadeIn} | finishedTrack=${Boolean(this.finishedTrack)} | reason=${reason}`);
      // Lepas referensi finishedTrack sebelum buat pipeline agar tidak
      // terjadi referensi silang dengan proses sebelumnya.
      this.finishedTrack = null;
      const prepared = await withTimeout(
        this.createAudioPipeline(next, useFadeIn),
        PIPELINE_CREATE_TIMEOUT_MS,
        "pembuatan audio pipeline",
      );
      metrics.pipelineMs = Date.now() - pipelineStartedAt;
      console.log(`[PLAYNEXT:${this.guildId}] Pipeline created | pipelineMs=${metrics.pipelineMs}ms`);

      if (nonce !== this.playNonce) {
        console.log(`[PLAYNEXT:${this.guildId}] Nonce mismatch (expected=${nonce}, actual=${this.playNonce}), killing pipeline`);
        this.killProcessPair(prepared.process, prepared.sourceProcess);
        return;
      }

      this.killCurrentProcesses("playnext");

      this.clearLyricMessages();
      this.currentProcess = prepared.process;
      this.currentSourceProcess = prepared.sourceProcess || null;
      this.currentMetrics = metrics;
      console.log(`[PLAYNEXT:${this.guildId}] Calling player.play() with resource for "${truncate(next.title, 80)}"`);
      this.player.play(prepared.resource);
      await this.publishNowPlaying(reason, { fresh: true });
      void this.preloadUpcomingTracks();
      if (this.autoplay && this.queue.length === 0) {
        console.log(`[PLAYNEXT:${this.guildId}] Autoplay on and queue empty after play, triggering prepareAutoplayTrack`);
        void this.prepareAutoplayTrack();
      } else {
        console.log(`[PLAYNEXT:${this.guildId}] No autoplay needed: autoplay=${this.autoplay} queue=${this.queue.length}`);
      }
    } catch (error) {
      console.error(`[PLAYNEXT:${this.guildId}] playNext failed for "${truncate(next?.title || 'unknown', 80)}":`, error.message);
      const youtubeErrorKind = getYoutubeErrorKind(error);
      const isTrackUnavailable = isYoutubeTrackUnavailableError(error);
      const isServiceError =
        isYoutubeServiceUnavailableError(error) ||
        isTransientNetworkError(error);
      console.log(`[PLAYNEXT:${this.guildId}] Error details | consecutiveErrors=${this.consecutiveErrors} | youtubeErrorKind=${youtubeErrorKind} | isNetworkError=${isTransientNetworkError(error)}`);

      if (isTrackUnavailable) {
        this.setYoutubeHealthy();
        this.consecutiveErrors = 0;
        this.current = null;
        await this.sendStatusMessage(
          `Lagu "${next.title}" tidak tersedia, dihapus, atau dibatasi oleh YouTube. Melewati lagu ini...`,
        );
        void this.queuePlayNext("track-unavailable");
        return;
      }

      if (isServiceError) {
        const isNetwork = isTransientNetworkError(error);
        if (isNetwork) {
          await this.sendStatusMessage(
            "⚠️ Gangguan jaringan terdeteksi saat menyiapkan lagu. Mencoba beralih ke cache...",
          );
        }

        this.setYoutubeUnavailable(error);
        const fallbackTrack = await this.buildCacheFallbackTrack({
          requester: next.requester || {
            id: "autoplay",
            name: "Cache Failover",
          },
          originalQuery: `Cache failover untuk: ${next.title}`,
          preferredQuery:
            `${next.title || ""} ${next.uploader || ""} ${next.originalQuery || ""}`.trim(),
          allowRandom: next.requester?.id === "autoplay",
        });

        if (fallbackTrack) {
          if (!isNetwork) {
            await this.sendStatusMessage(
              "YouTube sedang error. Bot beralih memutar lagu dari cache lokal yang tersedia.",
            );
          }
          this.current = null;
          this.queue.unshift(fallbackTrack);
          void this.queuePlayNext("youtube-failover");
          return;
        }
      }
      this.consecutiveErrors++;

      if (this.consecutiveErrors < 3) {
        const isNetwork = isTransientNetworkError(error);
        await this.sendStatusMessage(
          isNetwork
            ? "⚠️ Gagal memutar karena gangguan jaringan. Mencoba lagu berikutnya..."
            : `Gagal memutar "${next.title}": ${error.message}. Melewati...`,
        );
        // Tunggu sebentar sebelum skip otomatis untuk menghindari spam API gila-gilaan
        await new Promise((r) => setTimeout(r, 2000));
        void this.queuePlayNext("fallback");
        return;
      } else {
        await this.sendStatusMessage(
          `❌ Terjadi kesalahan berulang (${this.consecutiveErrors}x). Menghentikan playback.`,
        );
        await this.stop();
      }
    }
  }

  buildHttpHeaders(track) {
    const headers = { ...(track.httpHeaders || {}) };

    if (track.webpageUrl && /^https?:\/\//.test(track.webpageUrl)) {
      headers.Referer ??= track.webpageUrl;
    }

    headers.Origin ??= "https://www.youtube.com";
    headers["User-Agent"] ??=
      "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36";

    return Object.entries(headers)
      .filter(
        ([, value]) =>
          value !== null && value !== undefined && String(value).length > 0,
      )
      .map(([key, value]) => `${key}: ${value}\r\n`)
      .join("");
  }

  killProcessPair(ffmpegProcess, sourceProcess) {
    if (sourceProcess) {
      try {
        if (sourceProcess.stdout && !sourceProcess.stdout.destroyed) {
          sourceProcess.stdout.unpipe();
          sourceProcess.stdout.destroy();
        }
      } catch {}
      try {
        if (sourceProcess.stderr && !sourceProcess.stderr.destroyed) {
          sourceProcess.stderr.destroy();
        }
      } catch {}
      try {
        if (sourceProcess.stdin && !sourceProcess.stdin.destroyed) {
          sourceProcess.stdin.destroy();
        }
      } catch {}
      try {
        if (!sourceProcess.killed) {
          sourceProcess.kill("SIGKILL");
        }
      } catch {}
    }

    if (ffmpegProcess) {
      try {
        if (ffmpegProcess.stdin && !ffmpegProcess.stdin.destroyed) {
          ffmpegProcess.stdin.destroy();
        }
      } catch {}
      try {
        if (ffmpegProcess.stdout && !ffmpegProcess.stdout.destroyed) {
          ffmpegProcess.stdout.destroy();
        }
      } catch {}
      try {
        if (ffmpegProcess.stderr && !ffmpegProcess.stderr.destroyed) {
          ffmpegProcess.stderr.destroy();
        }
      } catch {}
      try {
        if (!ffmpegProcess.killed) {
          ffmpegProcess.kill("SIGKILL");
        }
      } catch {}
    }
  }

  killCurrentProcesses(context = "unknown") {
    if (this.currentProcess || this.currentSourceProcess) {
      console.log(
        `[PROCESS_CLEANUP:${this.guildId}] Cleaning current processes | context=${context} | ffmpegPid=${this.currentProcess?.pid || "null"} | sourcePid=${this.currentSourceProcess?.pid || "null"}`,
      );
      this.killProcessPair(this.currentProcess, this.currentSourceProcess);
      this.currentProcess = null;
      this.currentSourceProcess = null;
    }
  }

  buildFfmpegArgsForInput(track, profile = "opus", inputMode = "url") {
    const headers = inputMode === "url" ? this.buildHttpHeaders(track) : "";
    const args = ["-nostdin", "-hide_banner", "-loglevel", "error", "-threads", "2"];

    if (inputMode === "local") {
      args.push(
        "-fflags",
        "+genpts",
        "-probesize",
        "4M",
        "-analyzeduration",
        "2M",
      );
    } else {
      args.push(
        "-fflags",
        "+discardcorrupt+genpts",
        "-probesize",
        "32M",
        "-analyzeduration",
        "15M",
      );
    }

    if (
      inputMode === "url" ||
      inputMode === "local" ||
      inputMode === "stdin"
    ) {
      args.push(
        ...(track.seekSeconds > 0 ? ["-ss", String(track.seekSeconds)] : []),
      );

      if (inputMode === "url") {
        args.push(
          "-reconnect",
          "1",
          "-reconnect_streamed",
          "1",
          "-reconnect_on_network_error",
          "1",
          "-reconnect_on_http_error",
          "4xx,5xx",
          "-reconnect_delay_max",
          "5",
        );
      }

      if (headers) {
        args.push("-headers", headers);
      }
    }

    args.push(
      "-i",
      inputMode === "stdin"
        ? "pipe:0"
        : inputMode === "local"
          ? track.localPath
          : track.streamUrl,
      "-vn",
      "-sn",
      "-dn",
      "-map",
      "a?",
      "-af",
      "aresample=async=1:min_hard_comp=0.100:first_pts=0",
    );

    if (profile === "pcm") {
      args.push("-f", "s16le", "-ar", "48000", "-ac", "2", "pipe:1");
      return args;
    }

    args.push(
      "-c:a",
      "libopus",
      "-application",
      "audio",
      "-frame_duration",
      "20",
      "-compression_level",
      "10",
      "-b:a",
      "128k",
      "-ar",
      "48000",
      "-ac",
      "2",
      "-f",
      "ogg",
      "pipe:1",
    );
    return args;
  }

  buildYtDlpPipeArgs(track, youtubeArgsOverride = config.ytDlpYoutubeArgs) {
    const target =
      track.webpageUrl || track.url || track.searchQuery || track.title;
    const args = [
      "--default-search",
      config.defaultSearchPlatform,
      "--no-warnings",
      "--no-progress",
      "--no-playlist",
      "-f",
      "bestaudio/best",
      "--socket-timeout",
      "15",
      "-o",
      "-",
      target,
    ];

    if (youtubeArgsOverride) {
      args.push("--extractor-args", youtubeArgsOverride);
    }

    if (config.ytDlpPotProviderArgs) {
      args.push("--extractor-args", config.ytDlpPotProviderArgs);
    }

    if (config.ytDlpCookiesFile) {
      args.push("--cookies", config.ytDlpCookiesFile);
    }
    return args;
  }

  spawnAudioProcess(
    track,
    profile = "opus",
    inputMode = "url",
    sourceProcess = null,
    fadeIn = false,
  ) {
    const args = this.buildFfmpegArgsForInput(track, profile, inputMode);

    // Add fade-in for natural transitions (soft start)
    if (fadeIn) {
      const fadeFilter = `afade=t=in:ss=0:d=${CROSSFADE_FADE_IN_DURATION_SECONDS}`;
      const afIdx = args.indexOf("-af");
      if (afIdx >= 0) {
        args[afIdx + 1] += `,${fadeFilter}`;
      } else {
        args.push("-af", fadeFilter);
      }
    }
    const process = spawn(config.ffmpegPath, args, {
      stdio: [inputMode === "stdin" ? "pipe" : "ignore", "pipe", "pipe"],
    });

    let stderr = "";
    let sourceStderr = "";
    let probeReady = false;
    process.stderr.on("data", (chunk) => {
      stderr += chunk.toString();
    });

    if (sourceProcess?.stdout && inputMode === "stdin") {
      sourceProcess.stdout.pipe(process.stdin);
      sourceProcess.stdout.on("error", () => null);
      process.stdin.on("error", () => null);
    }
    sourceProcess?.stderr?.on("data", (chunk) => {
      sourceStderr += chunk.toString();
    });

    // Clean up pair when either finishes
    process.once("close", () => {
      this.killProcessPair(null, sourceProcess);
    });
    sourceProcess?.once("close", (code) => {
      if (!probeReady && code !== 0) {
        this.killProcessPair(process, null);
      }
    });
    sourceProcess?.on("error", (err) => {
      console.error(
        `[STREAM_PIPE_ERROR:${this.guildId}] Source process error:`,
        err?.message || err,
      );
      this.killProcessPair(process, sourceProcess);
    });

    const startupFailure = new Promise((_, reject) => {
      process.once("error", (error) => {
        reject(new Error(`ffmpeg spawn failed: ${error.message}`));
      });
      process.once("close", (code) => {
        if (probeReady) {
          return;
        }
        const combinedStderr = [sourceStderr.trim(), stderr.trim()]
          .filter(Boolean)
          .join(" | ");
        reject(
          new Error(
            code && combinedStderr
              ? `audio pipeline exited with code ${code}: ${truncate(combinedStderr, 700)}`
              : "ffmpeg berhenti sebelum stream audio siap",
          ),
        );
      });
    });

    const sourceFailure = sourceProcess
      ? new Promise((_, reject) => {
          sourceProcess.once("error", (error) => {
            reject(new Error(`stream pipe spawn failed: ${error.message}`));
          });
          sourceProcess.once("close", (code) => {
            if (!probeReady && code !== 0) {
              reject(
                new Error(
                  `stream pipe exited with code ${code}${sourceStderr.trim() ? `: ${truncate(sourceStderr.trim(), 700)}` : ""}`,
                ),
              );
            }
          });
        })
      : null;

    const probe = Promise.race(
      [demuxProbe(process.stdout), startupFailure, sourceFailure].filter(Boolean),
    );

    return {
      process,
      sourceProcess,
      probe,
      markProbeReady: () => {
        probeReady = true;
      },
      stderr: () => stderr,
    };
  }

  spawnPipelineAttempt(track, profile, isLocal, youtubeArgs, fadeIn) {
    const sourceProcess = isLocal
      ? null
      : spawn(config.ytDlpPath, this.buildYtDlpPipeArgs(track, youtubeArgs), {
          stdio: ["ignore", "pipe", "pipe"],
          env: {
            ...process.env,
            PYTHONPATH: process.env.PYTHONPATH || "/root/yt-dlp-plugins",
          },
        });

    return this.spawnAudioProcess(
      track,
      profile,
      isLocal ? "local" : "stdin",
      sourceProcess,
      fadeIn,
    );
  }

  async createAudioPipeline(track, fadeIn = false) {
    if (!track.localPath && !track.streamUrl && !track.webpageUrl && !track.url && !track.title) {
      throw new Error(
        `Gagal mendapatkan sumber audio untuk "${truncate(track.title, 50)}". Coba ulangi /play atau gunakan judul lagu.`,
      );
    }

    const isLocal = Boolean(track.localPath);
    const clientCandidates = isLocal ? [null] : buildYoutubeClientCandidates();
    let processState = null;
    let probed = null;

    for (let i = 0; i < clientCandidates.length; i += 1) {
      const youtubeArgs = clientCandidates[i];
      const hasNextCandidate = !isLocal && i < clientCandidates.length - 1;
      processState = this.spawnPipelineAttempt(track, "opus", isLocal, youtubeArgs, fadeIn);

      try {
        probed = await processState.probe;
        break;
      } catch (error) {
        this.killProcessPair(processState.process, processState.sourceProcess);
        const message = String(error?.message || "");
        const canRetryWithPcm =
          /libopus|encoder|codec|output format|s16le|ogg/i.test(message) ||
          /Unknown encoder|Invalid argument|could not write header/i.test(
            message,
          );

        if (canRetryWithPcm) {
          console.log(`[PIPELINE:${this.guildId}] Retrying pipeline with PCM fallback`);
          processState = this.spawnPipelineAttempt(track, "pcm", isLocal, youtubeArgs, fadeIn);
          try {
            probed = await processState.probe;
            break;
          } catch (retryError) {
            this.killProcessPair(processState.process, processState.sourceProcess);
            if (hasNextCandidate && isRetryableYoutubeClientError(retryError)) {
              console.warn(
                `[PIPELINE:${this.guildId}] Client "${youtubeArgs || "default"}" failed (${truncate(retryError.message, 140)}), trying fallback...`,
              );
              continue;
            }
            throw retryError;
          }
        }

        if (hasNextCandidate && isRetryableYoutubeClientError(error)) {
          console.warn(
            `[PIPELINE:${this.guildId}] Client "${youtubeArgs || "default"}" failed (${truncate(error.message, 140)}), trying fallback...`,
          );
          continue;
        }

        throw error;
      }
    }

    processState.markProbeReady();
    console.log(`[PIPELINE:${this.guildId}] Pipeline created successfully | inputType=${probed.type} | pid=${processState.process.pid}`);
    const resource = createAudioResource(probed.stream, {
      inputType: probed.type,
      metadata: track,
    });

    const finalStderr = processState.stderr().trim();
    processState.process.once("close", (code) => {
      console.log(`[PIPELINE:${this.guildId}] ffmpeg process closed | pid=${processState.process.pid} | code=${code} | stderr=${finalStderr ? truncate(finalStderr, 200) : 'none'}`);
      if (this.currentProcess === processState.process) {
        this.currentProcess = null;
      }
      if (this.currentSourceProcess === processState.sourceProcess) {
        this.currentSourceProcess = null;
      }
      if (code && code !== 0 && finalStderr) {
        console.warn(
          `[player:${this.guildId}] ffmpeg exited with code ${code}: ${truncate(finalStderr, 500)}`,
        );
      }
    });

    return {
      resource,
      process: processState.process,
      sourceProcess: processState.sourceProcess,
    };
  }

  clearNowPlayingProgressTimer() {
    if (this.nowPlayingProgressTimer) {
      clearInterval(this.nowPlayingProgressTimer);
      this.nowPlayingProgressTimer = null;
    }
    this.nowPlayingProgressInFlight = false;
  }

  startNowPlayingProgressTimer() {
    this.clearNowPlayingProgressTimer();
    this.nowPlayingProgressTimer = setInterval(() => {
      if (
        this.nowPlayingProgressInFlight ||
        !this.current ||
        !this.currentMessage ||
        this.player?.state?.status !== AudioPlayerStatus.Playing
      ) {
        return;
      }
      this.nowPlayingProgressInFlight = true;
      void this.publishNowPlaying("progress").finally(() => {
        this.nowPlayingProgressInFlight = false;
      });
    }, NOW_PLAYING_PROGRESS_INTERVAL_MS);
    this.nowPlayingProgressTimer.unref?.();
  }

  async publishNowPlaying(reason, { fresh = false } = {}) {
    const isProgressTick = reason === "progress";
    if (!isProgressTick) {
      console.log(`[PUBLISH:${this.guildId}] publishNowPlaying | reason=${reason || 'update'} | fresh=${fresh} | current=${this.current ? truncate(this.current.title, 80) : 'null'} | hasMessage=${Boolean(this.currentMessage)}`);
    }
    const runUpdate = async () => {
      if (!this.current || !this.lastTextChannelId) {
        if (!isProgressTick) {
          console.log(`[PUBLISH:${this.guildId}] Skipping: current=${Boolean(this.current)} channelId=${Boolean(this.lastTextChannelId)}`);
        }
        return;
      }
      if (
        isProgressTick &&
        (!this.currentMessage || this.player?.state?.status !== AudioPlayerStatus.Playing)
      ) {
        return;
      }
      const channel = await this.client.channels
        .fetch(this.lastTextChannelId)
        .catch(() => null);
      if (!channel?.isTextBased()) return;

      const embed = this.buildNowPlayingEmbed({ withProgress: true });
      const components = this.buildControlRows();

      // Saat lagu baru mulai, pindahkan panel ke paling bawah jika sudah
      // tertimbun pesan lain, supaya kontrol selalu mudah dijangkau.
      if (fresh && this.currentMessage) {
        const latest = await channel.messages
          .fetch({ limit: 1 })
          .then((messages) => messages.first())
          .catch(() => null);
        if (latest && latest.id !== this.currentMessage.id) {
          await this.currentMessage.delete().catch(() => null);
          this.currentMessage = null;
        }
      }

      if (this.currentMessage) {
        try {
          this.currentMessage = await this.currentMessage.edit({
            embeds: [embed],
            components,
          });
          return;
        } catch {
          this.currentMessage = null;
        }
      }

      this.currentMessage = await channel.send({ embeds: [embed], components });
    };

    this.nowPlayingUpdatePromise = this.nowPlayingUpdatePromise
      .then(runUpdate, runUpdate)
      .catch(() => null);

    await this.nowPlayingUpdatePromise;
  }

  buildNowPlayingEmbed({ withProgress = false } = {}) {
    const status = this.status();
    const track = this.current;
    const requester = track.requester?.name || "Unknown";
    const paused = this.player?.state?.status === AudioPlayerStatus.Paused;
    const loopLabel = { off: "Off", track: "Lagu", queue: "Antrean" }[status.loopMode] || status.loopMode;
    const next = this.queue[0];

    const lines = [
      `👤 **Uploader:** ${truncate(track.uploader || "Unknown", 50)}`,
      `⏱️ **Duration:** \`${formatDuration(track.duration)}\``,
    ];
    if (withProgress) {
      lines.push(progressBar(this.getElapsedSeconds(), track.duration));
    }
    lines.push(
      `⚙️ **Settings:** Loop \`${loopLabel}\` | Autoplay \`${status.autoplay ? "On" : "Off"}\` | Queue \`${this.queue.length}\``,
    );
    if (next) {
      lines.push(`⏭️ **Berikutnya:** ${truncate(displayTitle(next.title), 70)}`);
    }

    const embed = new EmbedBuilder()
      .setColor(paused ? 0xf1c40f : track.localPath ? 0x1abc9c : 0x5865f2)
      .setAuthor({
        name: paused
          ? "⏸️ Dijeda"
          : status.offlineMode
            ? "💾 Now Playing • Offline"
            : track.localPath
              ? "💾 Now Playing • Cache"
              : "🎶 Now Playing",
      })
      .setTitle(truncate(displayTitle(track.title), 256) || "Unknown")
      .setDescription(lines.join("\n"))
      .setFooter({
        text: `Powered by Kubiku Technology • Requested by ${requester}`,
      });

    if (track.webpageUrl) embed.setURL(track.webpageUrl);
    if (track.thumbnail) embed.setThumbnail(track.thumbnail);

    return embed;
  }

  buildControlRows() {
    const isPaused = this.player.state.status === AudioPlayerStatus.Paused;

    return [
      new ActionRowBuilder().addComponents(
        new ButtonBuilder()
          .setCustomId("player:toggle")
          .setEmoji(isPaused ? "▶️" : "⏸️")
          .setStyle(isPaused ? ButtonStyle.Success : ButtonStyle.Primary),
        new ButtonBuilder()
          .setCustomId("player:skip")
          .setEmoji("⏭️")
          .setStyle(ButtonStyle.Secondary),
        new ButtonBuilder()
          .setCustomId("player:stop")
          .setEmoji("⏹️")
          .setStyle(ButtonStyle.Danger),
        new ButtonBuilder()
          .setCustomId("player:shuffle")
          .setEmoji("🔀")
          .setStyle(
            this.shuffleActive ? ButtonStyle.Success : ButtonStyle.Secondary,
          ),
      ),
      new ActionRowBuilder().addComponents(
        new ButtonBuilder()
          .setCustomId("player:autoplay")
          .setEmoji("✨")
          .setStyle(
            this.autoplay ? ButtonStyle.Success : ButtonStyle.Secondary,
          ),
        new ButtonBuilder()
          .setCustomId("player:loop")
          .setEmoji(this.loopMode === "track" ? "🔂" : "🔁")
          .setStyle(
            this.loopMode !== "off"
              ? ButtonStyle.Success
              : ButtonStyle.Secondary,
          ),
        new ButtonBuilder()
          .setCustomId("player:queue")
          .setEmoji("📋")
          .setStyle(ButtonStyle.Secondary),
        new ButtonBuilder()
          .setCustomId("player:lyrics")
          .setEmoji("🎤")
          .setStyle(ButtonStyle.Secondary),
      ),
    ];
  }

  async sendStatusMessage(content) {
    if (!this.lastTextChannelId) return;
    const channel = await this.client.channels
      .fetch(this.lastTextChannelId)
      .catch(() => null);
    if (channel?.isTextBased()) {
      await channel
        .send({ content: truncate(content, 1900) })
        .catch(() => null);
    }
  }

  async notifyNetworkRestored() {
    if (!this.lastTextChannelId || (!this.current && this.queue.length === 0)) {
      return;
    }

    await this.sendStatusMessage(
      "⚠️ **Koneksi internet terganggu.** Barusan terjadi gangguan jaringan (*network outage*) yang menyebabkan playback/pencarian terganggu. Sekarang koneksi sudah kembali normal.",
    );

    // Jika player idle tetapi ada antrean, coba lanjut
    if (
      this.player.state.status === AudioPlayerStatus.Idle &&
      this.queue.length > 0 &&
      !this.stopRequested
    ) {
      void this.queuePlayNext("network-recovery");
    }
  }

  setSkipTransitionActive(active) {
    this.skipTransitionActive = active;
    clearTimeout(this.skipTransitionTimeout);
    this.skipTransitionTimeout = null;
    if (active) {
      this.skipTransitionTimeout = setTimeout(() => {
        if (this.skipTransitionActive) {
          console.warn(
            `[SKIP:${this.guildId}] skipTransitionActive safety timeout expired (8s), resetting flag`,
          );
          this.skipTransitionActive = false;
        }
      }, 8_000);
    }
  }

  async skip() {
    console.log(`[SKIP:${this.guildId}] skip() called | current=${this.current ? truncate(this.current.title, 80) : 'null'} | queue=${this.queue.length} | skipTransitionActive=${this.skipTransitionActive} | skipRequested=${this.skipRequested} | playerStatus=${this.player.state.status} | playNextPromise=${Boolean(this.playNextPromise)}`);

    if (!this.current && !this.playNextPromise) {
      console.log(`[SKIP:${this.guildId}] No current track and no playNextPromise, throwing error`);
      throw new Error("Tidak ada lagu yang sedang diputar");
    }

    if (this.skipTransitionActive) {
      console.log(`[SKIP:${this.guildId}] skipTransitionActive already true, returning false (skip in progress)`);
      return false;
    }

    this.consecutiveErrors = 0; // Reset counter jika skip manual
    this.skipRequested = true;
    this.setSkipTransitionActive(true);
    this.playNonce += 1;
    console.log(`[SKIP:${this.guildId}] State set | skipRequested=true | skipTransitionActive=true | playNonce=${this.playNonce}`);

    if (this.player.state.status === AudioPlayerStatus.Idle) {
      console.log(`[SKIP:${this.guildId}] Player is idle, handling skip manually`);
      if (this.current) {
        const finished = this.current;
        finished.seekSeconds = 0;
        this.history.push(finished);
        if (this.history.length > 25) {
          this.history = this.history.slice(-25);
        }
        console.log(`[SKIP:${this.guildId}] Pushed idle current to history | history=${this.history.length}`);
      }
      this.current = null;
      this.skipRequested = false;
      console.log(`[SKIP:${this.guildId}] Calling queuePlayNext("skip")`);
      void this.queuePlayNext("skip");
      return true;
    }

    // Crossfade skip: prepare combined pipeline with current + next track
    const nonce = this.playNonce;
    const currentTrack = this.current;
    const nextTrack = this.queue[0];

    const canCrossfade = Boolean(currentTrack?.localPath && nextTrack?.localPath);
    if (!canCrossfade) {
      console.log(`[SKIP:${this.guildId}] Crossfade not applicable (not both local files), falling back to regular skip`);
      this.setSkipTransitionActive(false);
      this.skipRequested = true;
      this.player.stop(true);
      return true;
    }

    const currentPosition = this.getElapsedSeconds();
    const remainingSeconds = currentTrack.duration
      ? (currentTrack.duration || 0) - currentPosition
      : CROSSFADE_DURATION_SECONDS + 1; // durasi tidak diketahui, asumsikan cukup

    console.log(`[SKIP:${this.guildId}] Crossfade check | currentPosition=${currentPosition}s | remainingSeconds=${remainingSeconds}s | trackDuration=${currentTrack.duration}s`);

    // Crossfade hanya jika remaining time cukup
    if (remainingSeconds < 1) {
      console.log(`[SKIP:${this.guildId}] Remaining time < 1s, falling back to hard stop`);
      this.setSkipTransitionActive(false);
      this.player.stop(true);
      return true;
    }

    try {
      // Prepare next track for crossfade
      console.log(`[SKIP:${this.guildId}] Preparing next track for crossfade...`);
      const hydrateStartedAt = Date.now();
      await withTimeout(
        this.prepareTrackForPlayback(nextTrack, {
          trigger: "skip-crossfade",
          allowBackgroundDownload: false,
        }),
        TRACK_PREPARE_TIMEOUT_MS,
        "persiapan track skip crossfade",
      );
      console.log(`[SKIP:${this.guildId}] Next track prepared for crossfade | hydrateMs=${Date.now() - hydrateStartedAt}ms`);

      if (nonce !== this.playNonce) {
        console.log(`[SKIP:${this.guildId}] Nonce changed after hydration, aborting`);
        return true;
      }

      console.log(`[SKIP:${this.guildId}] Spawning crossfade ffmpeg process...`);
      const crossfade = await this.createCrossfadePipeline(currentTrack, nextTrack, currentPosition);
      const { process } = crossfade;

      console.log(`[SKIP:${this.guildId}] Probing crossfade stream...`);
      let probed;
      try {
        probed = await crossfade.probe;
      } catch (error) {
        this.killProcessPair(process, null);
        throw error;
      }

      if (nonce !== this.playNonce) {
        console.log(`[SKIP:${this.guildId}] Nonce changed after probe, killing process`);
        this.killProcessPair(process, null);
        return true;
      }

      crossfade.markProbeReady();
      console.log(`[SKIP:${this.guildId}] Crossfade stream probed successfully | inputType=${probed.type}`);

      const resource = createAudioResource(probed.stream, {
        inputType: probed.type,
        metadata: nextTrack,
      });

      this.killCurrentProcesses("skip");
      this.clearLyricMessages();
      this.currentProcess = process;
      this.currentSourceProcess = null;

      // Remove next track from queue (it's now being played in the crossfade)
      this.queue.shift();

      // Move current track to history
      currentTrack.seekSeconds = 0;
      this.history.push(currentTrack);
      if (this.history.length > 25) {
        this.history = this.history.slice(-25);
      }

      console.log(`[SKIP:${this.guildId}] Crossfade state | queueAfterShift=${this.queue.length} | history=${this.history.length}`);

      this.current = nextTrack;
      this.currentMetrics = {
        requestStartedAt: nextTrack.requestStartedAt || nextTrack.addedAt || Date.now(),
        playNextStartedAt: Date.now(),
        hydrateMs: Date.now() - hydrateStartedAt,
        pipelineMs: 0,
        logged: false,
      };

      console.log(`[SKIP:${this.guildId}] Playing crossfade resource for "${truncate(nextTrack.title, 80)}"`);
      this.player.play(resource);
      void this.publishNowPlaying("skip-crossfade", { fresh: true });
      void this.preloadUpcomingTracks();
      if (this.autoplay && this.queue.length === 0) {
        console.log(`[SKIP:${this.guildId}] Queue empty after crossfade, preparing autoplay`);
        void this.prepareAutoplayTrack();
      }
    } catch (error) {
      console.warn(
        `[SKIP:${this.guildId}] crossfade skip failed, falling back: ${error.message}`,
      );
      // Fallback: regular skip
      this.playNonce = nonce;
      this.current = currentTrack;
      this.queue.unshift(nextTrack);
      this.setSkipTransitionActive(false);
      console.log(`[SKIP:${this.guildId}] Fallback: calling player.stop(true)`);
      this.player.stop(true);
    }

    return true;
  }

  async stop({ disconnect = false, resetPlaybackMode = true } = {}) {
    console.log(`[STOP:${this.guildId}] stop() called | disconnect=${disconnect} | current=${this.current ? truncate(this.current.title, 80) : 'null'} | queue=${this.queue.length} | autoplay=${this.autoplay} | stopRequested=${this.stopRequested}`);

    this.queue = [];
    this.current = null;
    this.finishedTrack = null;
    this.currentMetrics = null;
    this.playbackStartedAt = null;
    this.loopMode = "off";
    this.autoplay = false;
    this.shuffleActive = false;
    this.consecutiveErrors = 0;
    this.playNonce += 1;
    this.stopRequested = true;
    this.setSkipTransitionActive(false);
    this.clearVoiceStateWatchdog();
    clearTimeout(this.voiceReconnectTimer);
    this.voiceReconnectTimer = null;
    this.voiceReconnectAttempts = 0;
    this.voiceDisconnectNotified = false;
    this.pausedForVoiceReconnect = false;
    if (resetPlaybackMode) {
      this.setNormalMode(disconnect ? "disconnect" : "stop");
    }
    this.clearEmptyChannelTimeout();
    this.clearNowPlayingProgressTimer?.();
    clearTimeout(this.sleepTimeout);
    this.sleepUntil = null;
    this.player.stop(true);

    this.killCurrentProcesses("stop");
    this.clearLyricMessages();
    this.preloadInFlight.clear();
    if (this.currentMessage) {
      await this.currentMessage.delete().catch(() => null);
      this.currentMessage = null;
    }

    if (disconnect) {
      const connection = getVoiceConnection(this.guildId);
      console.log(`[STOP:${this.guildId}] Destroying voice connection`);
      connection?.destroy();
    }

    console.log(`[STOP:${this.guildId}] Stop complete`);
  }

  togglePause() {
    if (!this.current) throw new Error("Tidak ada lagu yang sedang diputar");
    if (this.player.state.status === AudioPlayerStatus.Paused) {
      this.player.unpause();
      void this.publishNowPlaying("update");
      return false;
    }
    this.player.pause();
    void this.publishNowPlaying("update");
    return true;
  }

  pause() {
    if (!this.current) throw new Error("Tidak ada lagu yang sedang diputar");
    if (this.player.state.status === AudioPlayerStatus.Paused) {
      return false;
    }
    this.player.pause();
    void this.publishNowPlaying("update");
    return true;
  }

  resume() {
    if (!this.current) throw new Error("Tidak ada lagu yang sedang diputar");
    if (this.player.state.status !== AudioPlayerStatus.Paused) {
      return false;
    }
    this.player.unpause();
    void this.publishNowPlaying("update");
    return true;
  }

  async seek(seconds) {
    console.log(`[SEEK:${this.guildId}] seek(${seconds}) | current=${this.current ? truncate(this.current.title, 80) : 'null'}`);
    if (!this.current) throw new Error("Tidak ada lagu yang sedang diputar");
    this.current.seekSeconds = Math.max(0, seconds);
    console.log(`[SEEK:${this.guildId}] Setting seekSeconds=${this.current.seekSeconds}, unshifting to queue, stopping player`);
    this.queue.unshift(this.current);
    this.current = null;
    this.playNonce += 1;
    this.player.stop(true);
    console.log(`[SEEK:${this.guildId}] seek done | queue=${this.queue.length}`);
  }

  async replay() {
    if (!this.current) throw new Error("Tidak ada lagu yang sedang diputar");
    const track = this.current;
    await this.seek(0);
    return track;
  }

  async skipto(position) {
    if (position < 1 || position > this.queue.length) {
      throw new Error("Posisi queue tidak valid");
    }
    if (position > 1) {
      this.queue.splice(0, position - 1);
    }
    const targetTrack = this.queue[0];
    if (this.current) {
      const skipped = await this.skip();
      if (!skipped) {
        throw new Error("Transisi skip sebelumnya masih diproses");
      }
    } else {
      void this.queuePlayNext("skipto");
    }
    return targetTrack;
  }

  async previous() {
    if (this.history.length === 0) {
      throw new Error("Tidak ada riwayat lagu sebelumnya");
    }
    const prevTrack = this.history.pop();
    prevTrack.seekSeconds = 0;
    if (this.current) {
      this.current.seekSeconds = 0;
      this.queue.unshift(this.current);
      this.current = null;
    }
    this.queue.unshift(prevTrack);
    this.playNonce = (this.playNonce || 0) + 1;
    if (this.player.state.status === AudioPlayerStatus.Idle) {
      void this.queuePlayNext("previous");
    } else {
      this.player.stop(true);
    }
    return prevTrack;
  }

  shuffle() {
    for (let i = this.queue.length - 1; i > 0; i -= 1) {
      const j = Math.floor(Math.random() * (i + 1));
      [this.queue[i], this.queue[j]] = [this.queue[j], this.queue[i]];
    }
    this.shuffleActive = this.queue.length > 1;
    void this.preloadUpcomingTracks();
    void this.publishNowPlaying("queue-update");
    return this.queue.length;
  }

  move(from, to) {
    this.shuffleActive = false;
    if (
      from < 1 ||
      from > this.queue.length ||
      to < 1 ||
      to > this.queue.length
    ) {
      throw new Error("Posisi queue tidak valid");
    }

    const [track] = this.queue.splice(from - 1, 1);
    this.queue.splice(to - 1, 0, track);
    void this.preloadUpcomingTracks();
    void this.publishNowPlaying("queue-update");
  }

  remove(position) {
    this.shuffleActive = false;
    if (position < 1 || position > this.queue.length) {
      throw new Error("Posisi queue tidak valid");
    }
    const [track] = this.queue.splice(position - 1, 1);
    void this.preloadUpcomingTracks();
    void this.publishNowPlaying("queue-update");
    return track;
  }

  clearQueue() {
    const count = this.queue.length;
    this.queue = [];
    this.shuffleActive = false;
    void this.publishNowPlaying("queue-update");
    return count;
  }

  setLoopMode(mode) {
    this.loopMode = mode;
    void this.publishNowPlaying("update");
  }

  nextLoopMode() {
    this.loopMode =
      this.loopMode === "off"
        ? "track"
        : this.loopMode === "track"
          ? "queue"
          : "off";
    void this.publishNowPlaying("update");
    return this.loopMode;
  }

  toggleAutoplay() {
    this.autoplay = !this.autoplay;
    console.log(`[AUTOPLAY_TOGGLE:${this.guildId}] Autoplay toggled to ${this.autoplay} | queue=${this.queue.length} | autoplayPreparePromise=${Boolean(this.autoplayPreparePromise)} | current=${this.current ? truncate(this.current.title, 80) : 'null'}`);

    if (
      this.autoplay &&
      this.queue.length === 0 &&
      !this.autoplayPreparePromise
    ) {
      console.log(`[AUTOPLAY_TOGGLE:${this.guildId}] Queue empty, triggering prepareAutoplayTrack`);
      void this.prepareAutoplayTrack();
    } else {
      console.log(`[AUTOPLAY_TOGGLE:${this.guildId}] Skipping autoplay prep: queueNotEmpty=${this.queue.length > 0} hasPromise=${Boolean(this.autoplayPreparePromise)}`);
    }
    void this.publishNowPlaying("update");
    return this.autoplay;
  }

  setSleep(minutes) {
    clearTimeout(this.sleepTimeout);
    const ms = minutes * 60 * 1000;
    this.sleepUntil = Date.now() + ms;
    this.sleepTimeout = setTimeout(() => {
      void this.stop({ disconnect: true });
    }, ms);
    return this.sleepUntil;
  }

  async reconnect(member) {
    const voiceChannel = member.voice.channel;
    if (!voiceChannel)
      throw new Error("Kamu harus berada di voice channel terlebih dahulu");
    const connection = getVoiceConnection(this.guildId);
    connection?.destroy();
    await this.ensureVoice(voiceChannel);
  }

  async lyricsForCurrent() {
    if (!this.current) throw new Error("Tidak ada lagu yang sedang diputar");
    return this.lyrics.search(this.current.title, this.current.uploader);
  }

  queueLines(limit = 10) {
    const lines = [];
    if (this.current) {
      lines.push(`Sedang diputar: **${this.current.title}**`);
    }
    if (this.queue.length === 0) {
      lines.push("Queue kosong.");
      return lines;
    }
    this.queue.slice(0, limit).forEach((track, index) => {
      lines.push(`${index + 1}. ${track.title}`);
    });
    if (this.queue.length > limit) {
      lines.push(`...dan ${this.queue.length - limit} lagu lain.`);
    }
    return lines;
  }

  historyLines(limit = 10) {
    if (this.history.length === 0) {
      return ["Belum ada riwayat lagu yang diputar."];
    }
    return this.history
      .slice(-limit)
      .reverse()
      .map(
        (track, index) =>
          `${index + 1}. ${track.title} (\`${formatDuration(track.duration)}\`)`,
      );
  }
}
