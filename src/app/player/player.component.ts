import {
  AfterViewInit,
  Component,
  ElementRef,
  HostListener,
  NgZone,
  OnDestroy,
  ViewChild,
} from "@angular/core";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { UnlistenFn, listen } from "@tauri-apps/api/event";
import { Subscription } from "rxjs";
import { TranslateService } from "@ngx-translate/core";
import { NgbModal } from "@ng-bootstrap/ng-bootstrap";
import { MemoryService } from "../memory.service";
import { Channel } from "../models/channel";
import { MediaType } from "../models/mediaType";
import { ErrorService } from "../error.service";
import { errorText } from "../error-text";
import { NowPlaying, NowPlayingService, programmeProgress } from "../now-playing.service";
import { splitCountryPrefix } from "../country-prefix";
import { WatchProgressService } from "../watch-progress.service";
import { PlaybackService } from "../playback.service";
import { RECONNECTS_BEFORE_FALLBACK, RECONNECT_LIMIT_MS, Reconnect } from "./reconnect";
import { SleepTimer } from "./sleep-timer";

/// Keys the backend forwards while mpv (not the WebView) has keyboard focus,
/// see the `player-key` event. The digits (top row and numpad) come as
/// `digit-0` … `digit-9`, for the channel number entry. "info" shows the
/// channel banner again, "restart" starts a movie over, "commit" (Enter)
/// takes a typed channel number at once, "sleep" steps the sleep timer.
export type PlayerKey =
  "next" | "prev" | "back" | "last" | "info" | "restart" | "commit" | "sleep" | `digit-${number}`;

/// What mpv is doing with the stream (`player-status`): opening it, waiting
/// for data in the middle of it, or showing pictures.
export type PlayerStatus = "connecting" | "buffering" | "playing";

/// mpv's error texts (mpv_error_string: the `file_error` of a failed file or
/// the error of a rejected loadfile) and the explanation shown instead. The
/// raw English text is only shown for errors not listed here.
const PLAYBACK_ERRORS: [RegExp, string][] = [
  [/^loading failed$|could not play/i, "PLAYER.ERR_LOADING"],
  [/unrecognized file format/i, "PLAYER.ERR_FORMAT"],
  [/no audio or video data played|nothing to play/i, "PLAYER.ERR_NO_DATA"],
  [/audio output initiali[sz]ation failed/i, "PLAYER.ERR_AUDIO_OUTPUT"],
  [/video output initiali[sz]ation failed/i, "PLAYER.ERR_VIDEO_OUTPUT"],
  [/not supported|unsupported|not implemented/i, "PLAYER.ERR_UNSUPPORTED"],
  [
    /network|connection|timed? ?out|refused|unreachable|http|\b(?:4\d\d|5\d\d)\b/i,
    "PLAYER.ERR_NETWORK",
  ],
];

/** The translation key explaining an mpv playback error, if it is a known one. */
export function playbackErrorKey(message: string): string | undefined {
  const text = message.trim();
  return PLAYBACK_ERRORS.find(([pattern]) => pattern.test(text))?.[1];
}

/// Whether `a` and `b` are the same thing to play. Pseudo channels (catch-up,
/// recordings) all have a negative id: for them the URL tells them apart.
export function sameChannel(a?: Channel, b?: Channel): boolean {
  if (!a || !b || a.id !== b.id) return false;
  return a.id === undefined || a.id < 0 ? a.url === b.url : true;
}

/// The channel banner mpv draws over the video (`player_osd_banner`).
interface OsdBanner {
  number?: string;
  title: string;
  /// Below the title, e.g. "20:00–20:15 · Tagesschau".
  line?: string;
  /// Dimmed after the line, e.g. "7 min left".
  detail?: string;
  /// Progress bar under the line, 0..1.
  progress?: number;
  /// Last, smaller line.
  footer?: string;
}

/// "1:32:05" / "42:10" for a position in a movie.
function formatDuration(seconds: number): string {
  const total = Math.max(0, Math.floor(seconds));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const pad = (n: number) => n.toString().padStart(2, "0");
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${m}:${pad(s)}`;
}

/// What mpv reports about the running stream (`player-stream-info`).
interface StreamInfo {
  width?: number | null;
  height?: number | null;
  video_codec?: string | null;
  audio_codec?: string | null;
  /** Bits per second. */
  bitrate?: number | null;
  fps?: number | null;
}

/// One entry of the stream info in the player bar. `extra` ones are the first
/// to go when the bar gets narrow.
interface StreamBadge {
  text: string;
  extra: boolean;
}

/// Common names of mpv's (ffmpeg's) video codec ids; others are upper-cased.
const VIDEO_CODEC_NAMES: Record<string, string> = {
  h264: "H.264",
  hevc: "HEVC",
  h265: "HEVC",
  mpeg2video: "MPEG-2",
  mpeg1video: "MPEG-1",
  mpeg4: "MPEG-4",
};

/// The channel number from the playlist/provider, when it has one.
function channelNumber(channel: Channel): number | undefined {
  const number = (channel as { number?: number | null }).number;
  return typeof number === "number" ? number : undefined;
}

function resolutionLabel(height: number): string {
  if (height >= 2160) return "4K";
  if (height >= 1080) return "1080p";
  if (height >= 720) return "720p";
  return `${height}p`;
}

/// Keys that move within the live buffer, see `player_command`.
const LIVE_KEYS: Record<string, "live_back" | "live_forward" | "live_edge"> = {
  ArrowLeft: "live_back",
  ArrowRight: "live_forward",
  End: "live_edge",
};

/// Class on <body> while the player is shown (the toasts are styled with it).
const BODY_CLASS = "player-open";
/// Class on <body> while the mini player is shown: the floating elements of
/// the page (scroll-to-top, download manager) move out of its corner.
const MINI_BODY_CLASS = "player-mini";

/// Everything behind the overlay. Marked inert while the player is shown, so
/// Tab cannot walk the hidden home page and the tile that started playback
/// loses focus (its Enter handler would otherwise restart that channel).
const BACKGROUND_SELECTOR = "main, app-download-manager";

function setBackgroundInert(inert: boolean) {
  document
    .querySelectorAll(BACKGROUND_SELECTOR)
    .forEach((el) => el.toggleAttribute("inert", inert));
}

/**
 * In-app video surface for the embedded, persistent mpv player.
 *
 * mpv renders into a native child window that the Rust side keeps aligned with
 * the {@link videoHost} rectangle (see `player.rs`). Because that native window
 * always composites above the WebView, NO DOM may be painted over the video —
 * all controls live beside/below it (the bar and the channel list). Switching a
 * channel just sends `player_play` over IPC; mpv never restarts.
 */
@Component({
  selector: "app-player",
  standalone: false,
  templateUrl: "./player.component.html",
  styleUrls: ["./player.component.css", "./player-extras.css"],
})
export class PlayerComponent implements AfterViewInit, OnDestroy {
  /// Minimum gap between two playback-failure toasts (while a dialog hides
  /// the video; over the video the error stays up until it is resolved).
  private static readonly ERROR_TOAST_INTERVAL_MS = 5000;
  /// How often the now/next line and its progress bar are refreshed.
  private static readonly EPG_REFRESH_MS = 30 * 1000;
  /// Pause after the last typed digit before the channel number is taken.
  private static readonly ZAP_TIMEOUT_MS = 1500;
  /// A number this long is taken right away (no provider numbers beyond it).
  private static readonly ZAP_MAX_DIGITS = 5;
  /// How long opening a stream may take before "Connecting…" shows over the
  /// video, and how long a stall in a running one before "Buffering…". Most
  /// streams start (or recover) sooner; a status flashing up for those would
  /// only be noise.
  static readonly CONNECTING_STATUS_MS = 1500;
  static readonly BUFFERING_STATUS_MS = 700;
  /// An error that arrived before mpv started the new stream may still be
  /// the previous stream's. It counts for the new one only when no new file
  /// start follows within this time after the play went out (a rejected
  /// loadfile starts nothing).
  static readonly STALE_ERROR_GRACE_MS = 1500;
  /// Zapping (next/previous, a typed number) moves the highlight and the
  /// banner at once, but the stream is only opened once the keys rest this
  /// long: zapping through five channels opens one stream, not five.
  static readonly ZAP_DEBOUNCE_MS = 300;
  /// A channel zapped to counts as watched (history) once it played this long.
  static readonly HISTORY_DELAY_MS = 5000;
  /// A crashed player is rebuilt by itself, but not twice within this time.
  static readonly CRASH_WINDOW_MS = 60 * 1000;
  /// A filter loads further pages of the list until it left this many
  /// channels, at most so many pages per change of its text.
  static readonly FILTER_MIN_MATCHES = 20;
  static readonly FILTER_MAX_PAGES = 15;
  active = false;
  /// Playing on in the small corner window while the rest of the app is used.
  mini = false;
  current?: Channel;
  /// The channel played before {@link current}, for the "last channel" key.
  previous?: Channel;
  fullscreen = false;
  /// Text of the filter input above the side list.
  filterText = "";
  nowPlaying?: NowPlaying;
  nowProgress = 0;
  /// Digits of the channel number being typed (empty when none).
  zapDigits = "";
  /// Stream info badges of the running stream, see `player-stream-info`.
  streamBadges: StreamBadge[] = [];
  /// The same as one line, for the tooltip.
  streamInfoText = "";
  /// Seconds the live stream was rewound with the page's keys.
  liveBehind = 0;
  readonly sleep = new SleepTimer(
    () => this.osd(this.translate.instant("PLAYER.SLEEP_SOON")),
    () => {
      if (this.active) this.back();
    },
  );
  private zapTimer?: ReturnType<typeof setTimeout>;
  /// A zap whose play waits for the keys to rest, see {@link zapTo}.
  /// `origin` is the channel on screen when the zapping began (and the one
  /// before it), so steps that never played do not become "last channel".
  private pendingZap?: {
    channel: Channel;
    seq: number;
    generation: number;
    timer: ReturnType<typeof setTimeout>;
    origin?: Channel;
    originPrevious?: Channel;
    originFailed: boolean;
    originProven: boolean;
    badges: StreamBadge[];
    badgesText: string;
  };
  /// The channel switched to from the player, written to the history once it
  /// played {@link HISTORY_DELAY_MS} (timer armed by the first picture).
  private historyFor?: { seq: number; channel: Channel; timer?: ReturnType<typeof setTimeout> };
  /// The switch whose stream last reported pictures ("playing").
  private playingSeq?: number;
  /// The side list of the last live channel: catch-up and recordings bring an
  /// empty one, a live channel played after them gets this one back.
  private lastLiveList?: Channel[];
  /// What loads its further pages, see MemoryService.PlayerListLoadMore.
  private lastLiveLoadMore?: () => Promise<boolean>;
  /// The channel of the side list the user is at, and its place there. The
  /// one playing may not be listed (the fallback's feed, a typed number):
  /// next/previous and the highlight go on from here.
  private anchor?: Channel;
  private anchorPlace?: number;
  /// The page of the side list being loaded, shared by all who want one.
  private pageLoad?: Promise<boolean>;
  /// The list was complete with this loader at this length.
  private listEnd?: { load: () => Promise<boolean>; list: Channel[]; length: number };
  /// "Next" waits for a page; further presses are not queued up.
  private nextPending = false;
  /// Counts the filter's changes: a newer one stops loading for the older.
  private filterRun = 0;
  /// Channel numbers of the side list, see {@link numberText}.
  private numberCache?: {
    list: Channel[];
    length: number;
    numbered: boolean;
    positions: Map<number | undefined, number>;
  };
  /// A live channel that broke off and is being reconnected.
  private reconnect?: Reconnect;
  /// switchSeq of the latest switch whose stream showed pictures: only such
  /// a channel is reconnected, one that never played is not.
  private provenSeq?: number;
  /// A recording took the connection of this source: reconnecting a channel
  /// of it would take it back and cut the recording off.
  private yieldSource?: number;
  private lastCrashAt?: number;
  /// False from a channel switch until its play went out: mpv's info about the
  /// previous stream that is still on its way must not show for the new one.
  private streamInfoReady = false;
  /// Channel ids the automatic fallback already played (or started from)
  /// since the user last picked a channel. Never played twice, so it can't loop.
  private fallbackTried = new Set<number>();
  /// No untried alternative was left: report further errors as usual.
  private fallbackExhausted = false;
  /// switchSeq of the fallback lookup in flight: a failed stream can report
  /// more than one error, the next must not start a second one.
  private fallbackSeq?: number;
  private initialized = false;
  /// Shared by concurrent opens so player_init runs only once.
  private initPromise?: Promise<void>;
  /// Incremented by every open() and back(): an open that awaited while a
  /// newer open/back happened must not start (or keep) playback.
  private openGeneration = 0;
  /// Value of openGeneration set by the latest back().
  private closedGeneration = 0;
  /// Incremented per channel switch, so late results of an older switch are
  /// ignored.
  private switchSeq = 0;
  /// The last attempt to play {@link current} failed: selecting it again
  /// must retry instead of being ignored as "already playing".
  private currentFailed = false;
  /// switchSeq of the latest switch whose player_play went out.
  private playedSeq = 0;
  /// switchSeq for which mpv reported starting a file after its play went
  /// out: from then on its errors are the current stream's.
  private startedSeq = 0;
  /// An error that may belong to the previous stream, see onPlayerError.
  private deferredError?: {
    seq: number;
    message: string;
    timer?: ReturnType<typeof setTimeout>;
  };
  /// "Connecting…" / "Buffering…" is waiting to show, or shown, over the video.
  private statusTimer?: ReturnType<typeof setTimeout>;
  private statusShown = false;
  /// The playback error shown in the status over the video until the stream
  /// plays or another one is picked; Enter retries the channel meanwhile.
  private errorText?: string;
  private embeddedUnavailable = false;
  private resizeObserver?: ResizeObserver;
  private subscriptions: Subscription[] = [];
  private unlistens: UnlistenFn[] = [];
  private lastErrorAt = 0;
  private epgTimer?: ReturnType<typeof setInterval>;
  private filterCache?: { source: Channel[]; length: number; text: string; result: Channel[] };
  /// Country codes of the names shown as a badge, see {@link countryCode}.
  private countryCodes = new Map<string, string | undefined>();
  @ViewChild("videoHost") videoHost?: ElementRef<HTMLDivElement>;
  playerList?: ElementRef<HTMLElement>;
  @ViewChild("playerList") set playerListRef(ref: ElementRef<HTMLElement> | undefined) {
    if (ref?.nativeElement === this.playerList?.nativeElement) return;
    this.playerList?.nativeElement.removeEventListener("scroll", this.onListScroll);
    this.playerList = ref;
    if (!ref) return;
    // Outside Angular: scrolling a long list must not check it all the time.
    this.ngZone.runOutsideAngular(() =>
      ref.nativeElement.addEventListener("scroll", this.onListScroll, { passive: true }),
    );
    // A first page shorter than the list is high never scrolls.
    if (this.canLoadMore) setTimeout(() => this.extendList(), 0);
  }

  constructor(
    public memory: MemoryService,
    private ngZone: NgZone,
    private error: ErrorService,
    private translate: TranslateService,
    private nowPlayingService: NowPlayingService,
    private modal: NgbModal,
    private host: ElementRef<HTMLElement>,
    private watchProgress: WatchProgressService,
    private playback: PlaybackService,
  ) {}

  ngAfterViewInit(): void {
    this.subscriptions.push(this.memory.PlayerOpen.subscribe((ch) => this.open(ch)));
    // Settings that only apply when mpv spawns changed and the player was torn
    // down: the next open has to build a new one.
    // The mini player's video is gone with it: close the mini player.
    this.subscriptions.push(
      this.memory.PlayerReset.subscribe(() => {
        this.initialized = false;
        this.cancelReconnect();
        if (this.active) this.currentFailed = true;
        if (this.active && this.mini) this.back();
      }),
    );
    // The mini player's own window frame: its close button ends playback,
    // a double-click on its caption brings the video back into the app.
    listen("player-popout-close", () => {
      if (this.active && this.mini) this.ngZone.run(() => this.back());
    }).then((unlisten) => this.unlistens.push(unlisten));
    listen("player-popout-dock", () => {
      if (this.active && this.mini) this.ngZone.run(() => this.expand());
    }).then((unlisten) => this.unlistens.push(unlisten));
    // mpv reports a double-click / `f` key (rebound to a script-message) here;
    // toggle app-level fullscreen since mpv can't fullscreen an embedded child.
    // The mini player grows back to the full player instead.
    listen("player-toggle-fullscreen", () => {
      if (!this.active) return;
      this.ngZone.run(() => (this.mini ? this.expand() : this.toggleFullscreen()));
    }).then((unlisten) => this.unlistens.push(unlisten));
    // Channel keys pressed while mpv has keyboard focus (the WebView gets no
    // key events then): PgDn/PgUp/Esc/Backspace and the digits.
    listen<string>("player-key", (event) => {
      if (!this.active) return;
      this.ngZone.run(() => this.handlePlayerKey(event.payload as PlayerKey));
    }).then((unlisten) => this.unlistens.push(unlisten));
    // mpv went on to the next queued episode by itself.
    listen<Channel>("player-episode", (event) => {
      this.ngZone.run(() => this.onEpisode(event.payload));
    }).then((unlisten) => this.unlistens.push(unlisten));
    // Moved within the live buffer, with the page's keys or mpv's own.
    listen<number>("player-live-behind", (event) => {
      if (this.current?.media_type !== MediaType.livestream) return;
      this.ngZone.run(() => (this.liveBehind = event.payload));
    }).then((unlisten) => this.unlistens.push(unlisten));
    // Resolution, codecs, bitrate and frame rate for the player bar.
    listen<StreamInfo>("player-stream-info", (event) => {
      if (!this.active || !this.streamInfoReady) return;
      this.ngZone.run(() => this.setStreamInfo(event.payload));
    }).then((unlisten) => this.unlistens.push(unlisten));
    // mpv failed to open or read the stream. Without this the video area would
    // just stay black: mpv's output is not captured anywhere else.
    listen<string>("player-error", (event) => {
      this.ngZone.run(() => this.onPlayerError(event.payload));
    }).then((unlisten) => this.unlistens.push(unlisten));
    // Opening the stream / waiting for data / playing, for the status text.
    listen<string>("player-status", (event) => {
      this.ngZone.run(() => this.onPlayerStatus(event.payload as PlayerStatus));
    }).then((unlisten) => this.unlistens.push(unlisten));
    // mpv died or its IPC pipe broke and the backend tore the player down; the
    // next play has to build a new one.
    listen("player-crashed", () => {
      this.ngZone.run(() => this.onPlayerCrashed());
    }).then((unlisten) => this.unlistens.push(unlisten));
    // A scheduled recording started on the source this player streams from,
    // and the source has no stream left: the provider may cut this one off.
    listen<{ title: string }>("recording-source-busy", (event) => {
      if (!this.active) return;
      this.yieldSource = this.current?.source_id;
      this.ngZone.run(() =>
        this.osd(
          this.translate.instant("PLAYER.RECORDING_SOURCE_BUSY", {
            title: event.payload?.title ?? "",
          }),
        ),
      );
    }).then((unlisten) => this.unlistens.push(unlisten));
  }

  get channels(): Channel[] {
    return this.memory.PlayerChannelList;
  }

  /// The side list after applying the filter input (cached per list + text).
  get visibleChannels(): Channel[] {
    const source = this.memory.PlayerChannelList;
    const text = this.filterText.trim().toLowerCase();
    if (!text) return source;
    const cache = this.filterCache;
    if (cache && cache.source === source && cache.length === source.length && cache.text === text) {
      return cache.result;
    }
    // Digits also find the channel numbers ("1" lists 1, 10, 11 …).
    const digits = /^[0-9]+$/.test(text);
    const result = source.filter(
      (c) =>
        c.name?.toLowerCase().includes(text) || (digits && !!this.numberText(c)?.startsWith(text)),
    );
    this.filterCache = { source, length: source.length, text, result };
    return result;
  }

  trackById(index: number, channel: Channel) {
    return channel.id ?? index;
  }

  /// The country code shown as a pill in "badge" mode. Cached per name: the
  /// side list asks for every item on each change detection.
  countryCode(name: string | undefined): string | undefined {
    if (this.memory.CountryPrefixMode !== "badge" || !name) return undefined;
    if (!this.countryCodes.has(name)) {
      if (this.countryCodes.size > 5000) this.countryCodes.clear();
      this.countryCodes.set(name, splitCountryPrefix(name).code);
    }
    return this.countryCodes.get(name);
  }

  async open(channel: Channel) {
    // The channel already playing in the mini player: just grow back, a new
    // player_play would restart the stream.
    if (this.active && this.mini && this.isPlaying(channel)) {
      this.expand();
      return;
    }
    const generation = ++this.openGeneration;
    if (this.embeddedUnavailable) {
      await this.fallback(channel);
      return;
    }
    // A spawn setting changed while the mini player played: the player is
    // rebuilt now, before the next channel, instead of cutting that one off.
    await this.rebuildIfPending();
    if (this.isStale(generation)) return;
    try {
      await this.ensureInitialized();
    } catch (e) {
      if (this.isStale(generation)) return;
      // Embedded player unavailable (e.g. not on Windows): permanently fall
      // back to the classic external mpv window.
      console.error(e);
      this.embeddedUnavailable = true;
      await this.fallback(channel);
      return;
    }
    if (this.isStale(generation)) {
      await this.undoIfClosed();
      return;
    }
    // A channel started from the app while the mini player floats plays in
    // the full player again: the video goes back into the app first.
    if (this.mini) {
      await this.setPopout(false);
      this.mini = false;
      if (this.isStale(generation)) return;
    }
    this.cancelPendingZap();
    this.cancelHistory();
    this.cancelReconnect();
    this.yieldSource = undefined;
    this.anchor = undefined;
    this.anchorPlace = undefined;
    this.setCurrent(channel);
    this.currentFailed = false;
    this.nowPlaying = undefined;
    this.clearStreamInfo();
    this.cancelZap();
    this.resetFallback();
    this.clearStatus();
    this.active = true;
    this.applyMode();
    const switchSeq = ++this.switchSeq;
    let resumed: number | null = null;
    try {
      await invoke("player_set_visible", { visible: true });
      if (this.isStale(generation)) {
        await this.undoIfClosed();
        return;
      }
      resumed = await this.playChannel(channel);
      if (this.isStale(generation)) {
        await this.undoIfClosed();
        return;
      }
      if (switchSeq === this.switchSeq) {
        this.streamInfoReady = true;
        this.playSent(switchSeq);
      }
    } catch (e) {
      if (this.isStale(generation)) return;
      if (switchSeq === this.switchSeq) this.currentFailed = true;
      this.error.handleError(e);
    }
    // Wait for *ngIf to render the host element, then align the native window.
    setTimeout(() => {
      this.startBoundsSync();
      // Focus lands in the list, so the keyboard keeps working in the player.
      this.scrollActiveIntoView(true);
    }, 0);
    this.startEpgTimer();
    if (switchSeq === this.switchSeq) this.announce(channel, true, resumed);
  }

  /** Runs player_init at most once at a time; concurrent callers share it. */
  private ensureInitialized(): Promise<void> {
    if (this.initialized) return Promise.resolve();
    if (!this.initPromise) {
      this.initPromise = invoke("player_init")
        .then(() => {
          this.initialized = true;
        })
        .finally(() => {
          this.initPromise = undefined;
        });
    }
    return this.initPromise;
  }

  /**
   * Applies the page-level state of the current mode. The full player covers
   * the page: it owns the keyboard, the page behind it is inert and does not
   * scroll. While the mini player floats the app stays fully usable; only a
   * small bar with the way back stays in the app.
   */
  private applyMode() {
    const full = this.active && !this.mini;
    const mini = this.active && this.mini;
    this.memory.PlayerVisible = full;
    this.memory.PlayerMini = mini;
    document.body.classList.toggle(BODY_CLASS, full);
    document.body.classList.toggle(MINI_BODY_CLASS, mini);
    setBackgroundInert(full);
    // Stop the home page behind the overlay from scrolling, so its scrollbar
    // doesn't show at the window edge alongside the channel list's own.
    this.lockBackgroundScroll(full);
  }

  /**
   * Moves the video into its own always-on-top window, or back into the app.
   * The backend re-parents mpv's host window, so playback goes on; the user
   * drags and resizes the floating window, and it stays up when the app is
   * minimized. With `popout` it also (re)sets the window title.
   */
  private async setPopout(popout: boolean) {
    try {
      await invoke("player_set_popout", {
        popout,
        title: popout ? (this.current?.name ?? "") : null,
      });
    } catch (e) {
      console.error(e);
    }
  }

  /** Continues playback in a small floating window; the app stays usable. */
  async minimize() {
    if (!this.active || this.mini || this.fullscreen) return;
    this.mini = true;
    this.applyMode();
    await this.setPopout(true);
    // Keep the focus in the app's mini bar (Escape there closes it).
    setTimeout(() => {
      this.host.nativeElement.querySelector<HTMLElement>(".mini-expand")?.focus();
    }, 0);
  }

  /** Back from the mini player to the full player. */
  async expand() {
    if (!this.active || !this.mini) return;
    await this.setPopout(false);
    // Closed or taken over by open() meanwhile.
    if (!this.active || !this.mini) return;
    this.mini = false;
    this.applyMode();
    setTimeout(() => {
      this.syncBounds();
      // Focus lands in the list, so the keyboard keeps working in the player.
      this.scrollActiveIntoView(true);
    }, 0);
  }

  private isStale(generation: number): boolean {
    return generation !== this.openGeneration;
  }

  /**
   * An open()/switch() that finished after the user already closed the player
   * may have shown the native window or started playback again: undo that.
   * When it was superseded by a newer open() instead, that one takes over.
   */
  private async undoIfClosed() {
    if (this.active || this.openGeneration !== this.closedGeneration) return;
    try {
      await invoke("player_set_visible", { visible: false });
      await invoke("player_stop");
    } catch {
      // best effort
    }
  }

  /**
   * Reports a playback failure, explained where mpv's text is a known one.
   * While the video is shown a toast is useless: the native video window
   * composites above the WebView, so anything the DOM paints over the video
   * area is invisible. mpv's own OSD is drawn inside that window and is the
   * only surface the user can actually see there. The error stays there (in
   * the status) with the keys that help, instead of a short message that
   * leaves a black picture behind. Only while a dialog hides the video does a
   * toast tell as well.
   */
  private reportPlaybackError(message: string) {
    const key = playbackErrorKey(message);
    const reason = key ? this.translate.instant(key) : message;
    const text = `${this.translate.instant("TOAST.PLAYER_ERROR")}: ${reason}`;
    // One failure can be reported twice: an error already up stays as it is.
    if (text !== this.errorText) this.showError(text);
    const videoShown = this.active && (this.mini || !this.modal.hasOpenModals());
    if (videoShown) {
      console.error(message);
      return;
    }
    // At most one toast per interval instead of a toast storm.
    const now = Date.now();
    if (now - this.lastErrorAt < PlayerComponent.ERROR_TOAST_INTERVAL_MS) return;
    this.lastErrorAt = now;
    this.error.handleError(message, text);
  }

  /**
   * The error over the video with the keys that work on it: Enter retries
   * (see {@link retry}), Backspace goes back to the previous channel when
   * there is one. It stays until the stream plays or a channel is picked.
   */
  private showError(text: string) {
    if (!this.active) return;
    this.cancelStatusTimer();
    const hints = [this.translate.instant("PLAYER.ERROR_RETRY_HINT")];
    if (this.previous) hints.push(this.translate.instant("PLAYER.ERROR_LAST_HINT"));
    this.errorText = text;
    this.statusShown = true;
    invoke("player_status", { text: `${text}\n${hints.join(" · ")}` }).catch(() => undefined);
  }

  /**
   * Enter while the failed stream's error is shown, or while it is being
   * reconnected: plays the channel again at once.
   * False when there is nothing to retry.
   */
  retry(): boolean {
    if (!this.active || !this.current || !this.currentFailed) return false;
    // Not wait for the next reconnect.
    if (this.reconnect) {
      this.attemptReconnect(this.reconnect);
      return true;
    }
    if (!this.errorText) return false;
    this.switch(this.current);
    return true;
  }

  /**
   * A `player-error`. The event does not say which stream failed, so the
   * order of mpv's events decides: an error after mpv started a file for the
   * current switch is the current stream's. One before that may still come
   * from the stream being replaced; it is held back and dropped as soon as a
   * new file starts. Without such a start (a rejected loadfile) it counts
   * once {@link STALE_ERROR_GRACE_MS} passed after the play went out.
   * Counting an old stream's error would make the next pick of the working
   * channel restart it (currentFailed). mpv does not try a failed stream
   * again by itself (loop-playlist only reopens one that ended): what
   * happens next is decided here, see {@link onPlaybackError}.
   */
  onPlayerError(message: string) {
    if (!this.active) return;
    // The stream still on screen while the user zaps: only going back to it
    // has to open it again.
    if (this.pendingZap) {
      this.pendingZap.originFailed = true;
      return;
    }
    const seq = this.switchSeq;
    if (this.startedSeq === seq) {
      this.dropDeferredError();
      this.acceptPlaybackError(message);
      return;
    }
    this.dropDeferredError();
    this.deferredError = { seq, message };
    if (this.playedSeq === seq) this.armDeferredError();
  }

  /** The error is the current stream's: retry on the next pick, report it. */
  private acceptPlaybackError(message: string) {
    // Selecting the failed channel again must retry it.
    this.currentFailed = true;
    this.cancelHistory();
    // A pending "Connecting…" never shows; one that is up stays until the
    // error (or the fallback's switch) replaces it, without a gap between.
    this.cancelStatusTimer();
    this.onPlaybackError(message);
  }

  private armDeferredError() {
    const deferred = this.deferredError;
    if (!deferred || deferred.timer !== undefined) return;
    deferred.timer = setTimeout(() => {
      if (this.deferredError !== deferred) return;
      this.deferredError = undefined;
      if (deferred.seq === this.switchSeq && this.active) {
        this.acceptPlaybackError(deferred.message);
      }
    }, PlayerComponent.STALE_ERROR_GRACE_MS);
  }

  private dropDeferredError() {
    if (this.deferredError?.timer !== undefined) clearTimeout(this.deferredError.timer);
    this.deferredError = undefined;
  }

  /** The play of switch `seq` went out to mpv. */
  private playSent(seq: number) {
    this.playedSeq = seq;
    // The pictures may have come before the play command returned.
    if (this.playingSeq === seq) this.streamPlays();
    if (this.deferredError?.seq === seq) this.armDeferredError();
  }

  /**
   * A `player-status`. "Connecting…" / "Buffering…" show over the video only
   * when opening or refilling takes a while, and go once pictures come.
   * A file start also tells onPlayerError that a held-back error belonged to
   * a file that is over.
   */
  onPlayerStatus(status: PlayerStatus) {
    if (!this.active) return;
    if (status === "playing") {
      // While the user zaps this is still the stream being left.
      if (!this.pendingZap) this.playingSeq = this.switchSeq;
      if (this.playedSeq === this.switchSeq) this.streamPlays();
      this.clearStatus();
      this.armHistory();
      return;
    }
    this.reconnect?.interrupted();
    if (status === "connecting") {
      this.playingSeq = undefined;
      this.dropDeferredError();
      if (this.playedSeq === this.switchSeq) this.startedSeq = this.switchSeq;
    } else if (status !== "buffering") {
      return;
    }
    // A failed stream's error stays up until something plays or is picked,
    // "Reconnecting…" until the channel is back.
    if (this.errorText !== undefined || this.isReconnecting) return;
    const key = status === "connecting" ? "PLAYER.CONNECTING" : "PLAYER.BUFFERING";
    this.cancelStatusTimer();
    // Already up: only the text changes.
    if (this.statusShown) {
      this.showStatus(key);
      return;
    }
    const delay =
      status === "connecting"
        ? PlayerComponent.CONNECTING_STATUS_MS
        : PlayerComponent.BUFFERING_STATUS_MS;
    this.statusTimer = setTimeout(() => {
      this.statusTimer = undefined;
      this.showStatus(key);
    }, delay);
  }

  /** The current stream shows pictures. */
  private streamPlays() {
    this.provenSeq = this.switchSeq;
    this.currentFailed = false;
    // Also when mpv got it going itself before the next reconnect.
    this.reconnect?.playing(() => {
      this.cancelReconnect();
      // Its next failure is a new one: every feed may be tried again.
      this.resetFallback();
    });
  }

  private showStatus(key: string) {
    if (!this.active) return;
    this.statusShown = true;
    invoke("player_status", { text: this.translate.instant(key) }).catch(() => undefined);
  }

  /** Cancels a pending status and removes the one shown. */
  private clearStatus() {
    const shown = this.statusShown;
    this.resetStatus();
    if (shown) invoke("player_status", { text: null }).catch(() => undefined);
  }

  /** Forgets the status without telling mpv (player_stop removes it there). */
  private resetStatus() {
    this.cancelStatusTimer();
    this.statusShown = false;
    this.errorText = undefined;
  }

  private cancelStatusTimer() {
    if (this.statusTimer !== undefined) clearTimeout(this.statusTimer);
    this.statusTimer = undefined;
  }

  /**
   * Rebuilds mpv when a spawn setting changed while the mini player played
   * (the settings page only marks it then, see PlayerRebuildPending).
   */
  private async rebuildIfPending() {
    if (!this.memory.PlayerRebuildPending) return;
    this.memory.PlayerRebuildPending = false;
    try {
      await invoke("player_destroy");
    } catch (e) {
      console.error(e);
    }
    this.initialized = false;
  }

  /**
   * A `player-error`: a live channel that had been playing is reconnected
   * (see {@link recover}). One that never played falls back to another feed
   * of the same channel (SD/HD/backup) when the setting allows it; the error
   * is reported only when none is left.
   */
  private async onPlaybackError(message: string) {
    const failed = this.current;
    if (
      this.active &&
      failed?.media_type === MediaType.livestream &&
      (this.yieldSource === undefined || failed.source_id !== this.yieldSource) &&
      (this.reconnect || this.provenSeq === this.switchSeq)
    ) {
      this.reconnect ??= new Reconnect(failed, this.previous);
      await this.recover(this.reconnect, failed, message);
      return;
    }
    this.cancelReconnect();
    if (
      this.active &&
      failed &&
      this.memory.AutoFallback &&
      failed.media_type === MediaType.livestream &&
      !this.fallbackExhausted
    ) {
      // Another error of the same failure: the lookup for it already runs.
      if (this.fallbackSeq === this.switchSeq) return;
      const outcome = await this.fallBackFrom(failed);
      if (outcome !== "none") return;
    }
    this.reportPlaybackError(message);
  }

  /**
   * Gets a live channel that broke off back: the same channel first, with
   * growing pauses; then its other feeds, when the fallback is on; when those
   * fail too, the channel itself again until {@link RECONNECT_LIMIT_MS} is
   * over. `failed` is what plays now: the channel, or a feed of it.
   */
  private async recover(reconnect: Reconnect, failed: Channel, message: string) {
    reconnect.interrupted();
    reconnect.played = false;
    // Another error of the same failure: what follows is already on its way.
    if (reconnect.waiting || this.fallbackSeq === this.switchSeq) return;
    const original = sameChannel(failed, reconnect.channel);
    if (original) this.showStatus("PLAYER.RECONNECTING");
    const quickDone = !original || reconnect.attempts >= RECONNECTS_BEFORE_FALLBACK;
    if (quickDone && this.memory.AutoFallback && !this.fallbackExhausted) {
      if ((await this.fallBackFrom(failed)) !== "none") return;
    }
    if (quickDone) reconnect.giveUpAt ??= Date.now() + RECONNECT_LIMIT_MS;
    if (reconnect.giveUpAt !== undefined && Date.now() >= reconnect.giveUpAt) {
      this.cancelReconnect();
      this.reportPlaybackError(message);
      return;
    }
    if (original) reconnect.schedule(() => this.attemptReconnect(reconnect));
    else await this.attemptReconnect(reconnect);
  }

  /** Opens the reconnected channel again, now. */
  private async attemptReconnect(reconnect: Reconnect) {
    if (!this.active || this.reconnect !== reconnect) return;
    const { channel, previous } = reconnect;
    reconnect.stop();
    reconnect.attempts++;
    reconnect.played = false;
    this.cancelHistory();
    this.dropDeferredError();
    this.clearStreamInfo();
    if (!sameChannel(channel, this.current)) {
      // Back from a feed that failed as well.
      this.setCurrent(channel);
      this.previous = previous;
      this.nowPlaying = undefined;
      this.loadNowPlaying(channel, false);
      this.scrollActiveIntoView(this.isFocusInList());
    }
    // Until it plays: picking the channel again must not be ignored.
    this.currentFailed = true;
    this.showStatus("PLAYER.RECONNECTING");
    await this.sendSwitch(channel, ++this.switchSeq, this.openGeneration, false, true);
  }

  /** The channel being reconnected is the current one and not back yet. */
  private get isReconnecting(): boolean {
    const reconnect = this.reconnect;
    return !!reconnect && !reconnect.played && sameChannel(reconnect.channel, this.current);
  }

  private cancelReconnect() {
    this.reconnect?.stop();
    this.reconnect = undefined;
  }

  /** The network is back: no need to wait for the next reconnect. */
  @HostListener("window:online")
  onOnline() {
    if (this.reconnect?.waiting) this.attemptReconnect(this.reconnect);
  }

  /**
   * mpv is gone. What played is resumed in a new one; when that dies soon
   * after as well, the user is told and decides.
   */
  private onPlayerCrashed() {
    const now = Date.now();
    const again =
      this.lastCrashAt !== undefined && now - this.lastCrashAt < PlayerComponent.CRASH_WINDOW_MS;
    this.lastCrashAt = now;
    this.initialized = false;
    this.dropDeferredError();
    this.resetStatus();
    if (this.active && this.pendingZap) {
      // Its play, due in a moment, builds the new player.
      this.pendingZap.originFailed = true;
      return;
    }
    const playing = this.active && (!this.currentFailed || !!this.reconnect);
    if (playing && this.current && !again) this.resumeAfterCrash(this.current);
    else this.reportCrash();
  }

  private reportCrash() {
    this.cancelReconnect();
    this.cancelHistory();
    this.currentFailed = true;
    this.error.info(this.translate.instant("TOAST.PLAYER_CRASHED"));
    // Nothing left to show in the corner. The full player stays open, so
    // the next channel picked from its list rebuilds mpv.
    if (this.active && this.mini) this.back();
  }

  private async resumeAfterCrash(channel: Channel) {
    const generation = this.openGeneration;
    const proven = !!this.reconnect || this.provenSeq === this.switchSeq;
    const seq = ++this.switchSeq;
    if (proven) this.provenSeq = seq;
    this.reconnect?.stop();
    this.cancelHistory();
    this.clearStreamInfo();
    this.currentFailed = true;
    try {
      await this.ensureInitialized();
      if (this.isStale(generation)) {
        await this.undoIfClosed();
        return;
      }
      if (seq !== this.switchSeq) return;
      if (this.mini) await this.setPopout(true);
      // A dialog hides the video and shows it again when it closes.
      if (this.mini || !this.modal.hasOpenModals()) {
        await invoke("player_set_visible", { visible: true });
      }
    } catch (e) {
      console.error(e);
      if (!this.isStale(generation) && seq === this.switchSeq) this.reportCrash();
      return;
    }
    this.syncBounds();
    if (this.isStale(generation) || seq !== this.switchSeq) return;
    await this.sendSwitch(channel, seq, generation, false, true);
  }

  /**
   * mpv plays the next queued episode: only what the app shows and keeps
   * (title, highlight, history, watch progress) follows, nothing is played.
   */
  private onEpisode(episode: Channel) {
    // The user moved on meanwhile: this is about the series left behind.
    if (!this.active || !episode || this.pendingZap || this.playedSeq !== this.switchSeq) return;
    if (!this.current || this.current.media_type === MediaType.livestream) return;
    if (sameChannel(episode, this.current)) return;
    const focusInList = this.isFocusInList();
    // "Last channel" keeps leading to what was picked before the series.
    const previous = this.previous;
    this.setCurrent(episode);
    this.previous = previous;
    this.currentFailed = false;
    this.cancelHistory();
    if (episode.id !== undefined && episode.id >= 0) {
      this.historyFor = { seq: this.switchSeq, channel: episode };
      if (this.playingSeq === this.switchSeq) this.armHistory();
    }
    this.scrollActiveIntoView(focusInList);
    this.banner(this.movieBanner(episode));
  }

  /**
   * Switches to the best alternative of `failed` not tried since the user's
   * last pick. "stale" when the user moved on meanwhile (the error belonged
   * to a channel that is gone), "none" when nothing is left to try.
   */
  private async fallBackFrom(failed: Channel): Promise<"switched" | "none" | "stale"> {
    const seq = this.switchSeq;
    const generation = this.openGeneration;
    this.fallbackSeq = seq;
    if (failed.id !== undefined) this.fallbackTried.add(failed.id);
    let alternatives: Channel[] = [];
    try {
      alternatives = await invoke<Channel[]>("get_alternative_streams", {
        channel: failed,
        showLocked: this.memory.ShowLocked,
      });
    } catch (e) {
      console.error(e);
    } finally {
      if (this.fallbackSeq === seq) this.fallbackSeq = undefined;
    }
    if (!this.active || this.isStale(generation) || seq !== this.switchSeq) return "stale";
    const next = alternatives.find((c) => c.id !== undefined && !this.fallbackTried.has(c.id));
    if (!next) {
      this.fallbackExhausted = true;
      return "none";
    }
    this.fallbackTried.add(next.id!);
    let name = next.name ?? "";
    // The same channel from another source: say which.
    if (next.source_id !== undefined && next.source_id !== failed.source_id) {
      const source = this.memory.Sources.get(next.source_id)?.name;
      if (source) name = `${name} (${source})`;
    }
    this.osd(this.translate.instant("PLAYER.FALLBACK_SWITCHING", { name }));
    this.switch(next, true);
    return "switched";
  }

  /** A channel the user picked: the fallback may try every feed again. */
  private resetFallback() {
    this.fallbackTried.clear();
    this.fallbackExhausted = false;
    this.fallbackSeq = undefined;
  }

  private async fallback(channel: Channel) {
    try {
      await invoke("play", { channel, record: false, recordPath: null });
    } catch (e) {
      this.error.handleError(e);
    }
  }

  /**
   * Plays another channel in the open player at once (a pick from the side
   * list, the last channel, a retry, the fallback). `fallback`: started by
   * the automatic fallback, not by the user, so the feeds it already tried
   * stay tried and its own OSD message stays up instead of the channel name.
   */
  async switch(channel: Channel, fallback = false) {
    if (!this.active) return;
    const pending = this.pendingZap;
    // The channel zapped to, picked before its play went out: play it now.
    if (pending && !fallback && sameChannel(channel, pending.channel)) {
      await this.flushZap();
      return;
    }
    if (!pending && this.isPlaying(channel)) {
      this.scrollActiveIntoView(false);
      return;
    }
    if (!fallback && this.reconnectNow(channel)) return;
    const generation = this.openGeneration;
    const seq = this.beginSwitch(channel, fallback);
    await this.sendSwitch(channel, seq, generation, !fallback, false);
  }

  /** Whether picking `channel` changes nothing: it plays (or is opening). */
  private isPlaying(channel: Channel): boolean {
    return sameChannel(channel, this.current) && !this.currentFailed && !this.deferredError;
  }

  /** A pick of the very channel being reconnected: right now, then. */
  private reconnectNow(channel: Channel): boolean {
    const reconnect = this.reconnect;
    if (!reconnect || !this.currentFailed || !sameChannel(channel, this.current)) return false;
    if (!sameChannel(channel, reconnect.channel)) return false;
    this.attemptReconnect(reconnect);
    return true;
  }

  /**
   * A zapping step (next/previous, a typed number, from the WebView or from
   * mpv): the highlight and the banner move at once, the stream opens only
   * once the keys rest for {@link ZAP_DEBOUNCE_MS}.
   */
  private zapTo(channel: Channel) {
    if (!this.active) return;
    const pending = this.pendingZap;
    if (pending && sameChannel(channel, pending.channel)) return;
    if (!pending && this.isPlaying(channel)) {
      this.scrollActiveIntoView(false);
      return;
    }
    if (!pending && this.reconnectNow(channel)) return;
    const origin = pending
      ? pending
      : {
          origin: this.current,
          originPrevious: this.previous,
          originFailed: this.currentFailed || !!this.deferredError,
          originProven: this.provenSeq === this.switchSeq,
          badges: this.streamBadges,
          badgesText: this.streamInfoText,
        };
    const generation = this.openGeneration;
    const seq = this.beginSwitch(channel, false);
    this.announce(channel, true);
    if (origin.origin && sameChannel(channel, origin.origin) && !origin.originFailed) {
      // Back on the channel still on screen before its replacement went out:
      // nothing to open, its stream (and what mpv reports of it) goes on.
      this.playedSeq = this.startedSeq = seq;
      if (origin.originProven) this.provenSeq = seq;
      this.streamInfoReady = true;
      this.streamBadges = origin.badges;
      this.streamInfoText = origin.badgesText;
      return;
    }
    this.pendingZap = {
      origin: origin.origin,
      originPrevious: origin.originPrevious,
      originFailed: origin.originFailed,
      originProven: origin.originProven,
      badges: origin.badges,
      badgesText: origin.badgesText,
      channel,
      seq,
      generation,
      timer: setTimeout(() => this.flushZap(), PlayerComponent.ZAP_DEBOUNCE_MS),
    };
  }

  /** Sends the play of the zap waiting for the keys to rest. */
  private async flushZap() {
    const pending = this.pendingZap;
    if (!pending) return;
    clearTimeout(pending.timer);
    this.pendingZap = undefined;
    if (!this.active || pending.seq !== this.switchSeq) return;
    await this.sendSwitch(pending.channel, pending.seq, pending.generation, true, true);
  }

  private cancelPendingZap() {
    if (this.pendingZap) clearTimeout(this.pendingZap.timer);
    this.pendingZap = undefined;
  }

  /**
   * The part of a channel switch that happens at once: the new current
   * channel (highlight, "last channel"), the old stream's state dropped.
   * Returns the switch's sequence number.
   */
  private beginSwitch(channel: Channel, fallback: boolean): number {
    const pending = this.pendingZap;
    this.cancelPendingZap();
    this.cancelHistory();
    const focusInList = this.isFocusInList();
    if (!fallback) {
      this.resetFallback();
      this.cancelReconnect();
      this.yieldSource = undefined;
    }
    if (pending) {
      // Zapping steps that never played are no "last channel".
      this.current = pending.origin;
      this.previous = pending.originPrevious;
    }
    this.setCurrent(channel);
    this.currentFailed = false;
    this.nowPlaying = undefined;
    this.clearStreamInfo();
    this.clearStatus();
    this.scrollActiveIntoView(focusInList);
    return ++this.switchSeq;
  }

  /**
   * Sends switch `seq` to mpv. `announce`: show the channel banner (unless
   * `announced` already did when the zap began; a movie picked up where it
   * was left still says so). A real channel goes into the history once it
   * played a while (see {@link armHistory}).
   */
  private async sendSwitch(
    channel: Channel,
    seq: number,
    generation: number,
    announce: boolean,
    announced: boolean,
  ) {
    try {
      const resumed = await this.playChannel(channel);
      if (this.isStale(generation)) {
        await this.undoIfClosed();
        return;
      }
      if (seq !== this.switchSeq) return;
      this.streamInfoReady = true;
      this.playSent(seq);
      // Pseudo channels (catch-up, recordings) stay out of the history.
      if (channel.id !== undefined && channel.id >= 0) {
        this.historyFor = { seq, channel };
        // The pictures may have come before the play command returned.
        if (this.playingSeq === seq) this.armHistory();
      }
      if (!announced) {
        this.announce(channel, announce, resumed);
      } else if (channel.media_type !== MediaType.livestream && resumed) {
        this.banner(this.movieBanner(channel, resumed));
      }
    } catch (e) {
      if (this.isStale(generation)) return;
      if (seq === this.switchSeq && this.reconnect) {
        // Just another failed attempt, not worth a message of its own.
        console.error(e);
        this.acceptPlaybackError(errorText(e, this.translate));
        return;
      }
      if (seq === this.switchSeq) this.currentFailed = true;
      this.error.handleError(e);
    }
  }

  /** The stream of the latest switch shows pictures: count it as watched soon. */
  private armHistory() {
    const entry = this.historyFor;
    if (!entry || entry.timer !== undefined) return;
    if (entry.seq !== this.switchSeq || this.playedSeq !== entry.seq) return;
    entry.timer = setTimeout(() => {
      if (this.historyFor !== entry) return;
      this.historyFor = undefined;
      if (!this.active || entry.seq !== this.switchSeq) return;
      this.playback.addToHistory(entry.channel).catch(() => undefined);
    }, PlayerComponent.HISTORY_DELAY_MS);
  }

  private cancelHistory() {
    if (this.historyFor?.timer !== undefined) clearTimeout(this.historyFor.timer);
    this.historyFor = undefined;
  }

  /**
   * Next channel of the (filtered) side list. At its end the next page is
   * loaded; only a complete list wraps around.
   */
  next() {
    const list = this.navigationList();
    if (list.length === 0) return;
    const index = this.placeBefore(list);
    if (index === list.length - 1 && this.memory.PlayerListLoadMore) {
      void this.nextFromNextPage();
      return;
    }
    this.zapTo(list[(index + 1) % list.length]);
  }

  /** Previous channel of the (filtered) side list, wrapping around. */
  prev() {
    const list = this.navigationList();
    if (list.length === 0) return;
    const index = this.placeIn(list) ?? this.vacatedPlace(list) ?? 0;
    this.zapTo(list[(index - 1 + list.length) % list.length]);
  }

  /**
   * The side list entry to highlight: the current channel, or the one the
   * user is at while something not listed plays (see {@link anchor}).
   */
  get highlightId(): number | undefined {
    const current = this.current?.id;
    return this.listNumbers().positions.has(current) ? current : this.anchor?.id;
  }

  private placeIn(list: Channel[]): number | undefined {
    const id = this.highlightId;
    if (id === undefined) return undefined;
    const index = list.findIndex((c) => c.id === id);
    return index < 0 ? undefined : index;
  }

  /** Where the anchor was, when it left the list; its follower is there now. */
  private vacatedPlace(list: Channel[]): number | undefined {
    if (list !== this.channels || this.anchorPlace === undefined) return undefined;
    return Math.min(this.anchorPlace, list.length);
  }

  /** The place whose follower is the next channel (-1: that is the first). */
  private placeBefore(list: Channel[]): number {
    return this.placeIn(list) ?? (this.vacatedPlace(list) ?? 0) - 1;
  }

  private async nextFromNextPage() {
    if (this.nextPending) return;
    this.nextPending = true;
    const { openGeneration, switchSeq } = this;
    try {
      // More than one page only while a filter leaves none of the new ones.
      for (let page = 0; page < PlayerComponent.FILTER_MAX_PAGES; page++) {
        const grew = await this.loadMore(true);
        if (!this.active || this.isStale(openGeneration) || switchSeq !== this.switchSeq) return;
        const list = this.navigationList();
        const next = list[this.placeBefore(list) + 1];
        if (next) {
          this.zapTo(next);
          return;
        }
        if (grew) continue;
        // It could not be loaded: stay, the next press tries again.
        if (this.canLoadMore) return;
        break;
      }
      const first = this.navigationList()[0];
      if (first) this.zapTo(first);
    } finally {
      this.nextPending = false;
    }
  }

  /** The side list has further pages (as far as known). */
  private get canLoadMore(): boolean {
    const load = this.memory.PlayerListLoadMore;
    const list = this.channels;
    if (!load || list.length === 0) return false;
    const end = this.listEnd;
    return end?.load !== load || end.list !== list || end.length !== list.length;
  }

  /**
   * Loads the side list's next page; false when it did not grow. `ask`: also
   * when it seemed complete, a failed load looks the same.
   */
  private loadMore(ask = false): Promise<boolean> {
    if (this.pageLoad) return this.pageLoad;
    const load = this.memory.PlayerListLoadMore;
    if (!load || (!ask && !this.canLoadMore)) return Promise.resolve(false);
    const list = this.channels;
    const { length } = list;
    this.pageLoad = load()
      .then((more) => {
        const grew = more && this.channels.length > length;
        if (!grew) this.listEnd = { load, list: this.channels, length: this.channels.length };
        else if (this.lastLiveList === list) this.lastLiveList = this.channels;
        return grew;
      })
      .catch((e) => {
        // Not the end: the next try may work.
        console.error(e);
        return false;
      })
      .finally(() => {
        this.pageLoad = undefined;
      });
    return this.pageLoad;
  }

  private onListScroll = () => {
    if (this.pageLoad || !this.canLoadMore || !this.isNearListEnd()) return;
    this.ngZone.run(() => void this.extendList());
  };

  /** Less than one more height of the list is left below what is shown. */
  private isNearListEnd(): boolean {
    const el = this.playerList?.nativeElement;
    return !!el && el.scrollHeight - el.scrollTop - el.clientHeight < el.clientHeight;
  }

  private async extendList() {
    if (!this.active || !this.canLoadMore || !this.isNearListEnd()) return;
    const grew = await this.loadMore();
    // Until the list is filled; what a filter leaves may never fill it.
    if (grew && !this.filterText.trim()) setTimeout(() => this.extendList(), 0);
  }

  /** The filter finds channels of pages not loaded yet, too (within limits). */
  async onFilterChange() {
    const run = ++this.filterRun;
    for (let page = 0; page < PlayerComponent.FILTER_MAX_PAGES; page++) {
      if (!this.active || !this.filterText.trim()) return;
      if (this.visibleChannels.length >= PlayerComponent.FILTER_MIN_MATCHES) return;
      const grew = await this.loadMore();
      if (!grew || run !== this.filterRun) return;
    }
  }

  /** Back to the previously played channel. */
  last() {
    if (this.previous) this.switch(this.previous);
  }

  /** Escape / back: leave app fullscreen first, otherwise close the player. */
  async escape() {
    if (this.fullscreen) await this.setFullscreen(false);
    else await this.back();
  }

  private navigationList(): Channel[] {
    const visible = this.visibleChannels;
    return visible.length > 0 ? visible : this.channels;
  }

  handlePlayerKey(key: PlayerKey) {
    if (key.startsWith("digit-")) {
      this.typeDigit(key.slice("digit-".length));
      return;
    }
    switch (key) {
      case "next":
        this.next();
        break;
      case "prev":
        this.prev();
        break;
      case "back":
        // The mini player has no fullscreen to leave: close it.
        if (this.mini) this.back();
        else this.escape();
        break;
      case "last":
        this.last();
        break;
      case "info":
        this.showInfo();
        break;
      case "restart":
        this.restart();
        break;
      case "commit":
        // Enter takes a typed channel number, or retries a failed stream.
        if (this.zapDigits) this.commitZap();
        else this.retry();
        break;
      case "sleep":
        this.pressSleep();
        break;
    }
  }

  /** The sleep timer's next step (`t`, the button in the bar). */
  pressSleep() {
    if (!this.active) return;
    this.sleep.press();
    const { minutes } = this.sleep;
    this.osd(
      minutes === undefined
        ? this.translate.instant("PLAYER.SLEEP_OFF")
        : this.translate.instant("PLAYER.SLEEP_SET", { minutes }),
    );
  }

  /** Moves within the live buffer: a step back or forward, or back to live. */
  seekLive(to: "live_back" | "live_forward" | "live_edge") {
    if (this.current?.media_type !== MediaType.livestream) return;
    this.command(to);
  }

  /** The channel banner again (the `i` key): name, now and next. */
  showInfo() {
    const channel = this.current;
    if (!this.active || !channel) return;
    if (channel.media_type !== MediaType.livestream) {
      this.banner({ title: channel.name ?? "" });
    } else if (this.nowPlaying) {
      this.banner(this.liveBanner(channel, this.nowPlaying));
    } else {
      this.banner({ number: this.numberText(channel), title: channel.name ?? "" });
    }
  }

  /** Starts the movie or episode over (the Home key) and forgets where it was left. */
  async restart() {
    const channel = this.current;
    if (!this.active || !channel || channel.media_type === MediaType.livestream) return;
    try {
      await invoke("player_restart");
      this.osd(this.translate.instant("PLAYER.RESTARTED"));
      if (channel.id !== undefined && channel.id >= 0) {
        await this.watchProgress.clear(channel);
      } else if (channel.source_id === undefined && channel.url) {
        // A recording (a local file): its progress is kept under source 0.
        await this.watchProgress.clear({ ...channel, source_id: 0 });
      }
      // Catch-up keeps no progress to forget.
    } catch (e) {
      console.error(e);
    }
  }

  /**
   * Player keys while the WebView has focus (side list, filter, player bar).
   * Registered on the document before the home page's listener, so
   * stopImmediatePropagation keeps the home page from also reacting.
   * Beside the mini player the keys belong to the page, except Escape while
   * the focus is in the mini player, which closes it.
   */
  @HostListener("document:keydown", ["$event"])
  onKeyDown(event: KeyboardEvent) {
    if (!this.active || event.defaultPrevented || this.modal.hasOpenModals()) return;
    if (this.mini) {
      if (event.key !== "Escape" || !this.host.nativeElement.contains(document.activeElement)) {
        return;
      }
      this.back();
      event.preventDefault();
      event.stopImmediatePropagation();
      return;
    }
    const target = event.target as HTMLElement | null;
    const inTextInput =
      target instanceof HTMLInputElement ||
      target instanceof HTMLTextAreaElement ||
      target instanceof HTMLSelectElement;
    const onButton = target instanceof HTMLButtonElement;
    // Channel number entry (top row and numpad give the same `key`).
    if (!inTextInput && !event.ctrlKey && !event.altKey && !event.metaKey) {
      if (/^[0-9]$/.test(event.key)) {
        if (!event.repeat) this.typeDigit(event.key);
        event.preventDefault();
        event.stopImmediatePropagation();
        return;
      }
      if (event.key === "Enter" && this.zapDigits) {
        this.commitZap();
        event.preventDefault();
        event.stopImmediatePropagation();
        return;
      }
      // After a failure Enter retries, like inside mpv. A focused button
      // keeps its own Enter (the failed channel's list entry retries too).
      if (event.key === "Enter" && !onButton && this.retry()) {
        event.preventDefault();
        event.stopImmediatePropagation();
        return;
      }
      if (event.key === "i" || event.key === "I") {
        this.showInfo();
        event.preventDefault();
        event.stopImmediatePropagation();
        return;
      }
      if (event.key === "Home" && this.current?.media_type !== MediaType.livestream) {
        this.restart();
        event.preventDefault();
        event.stopImmediatePropagation();
        return;
      }
      // Sleep timer and, on live TV, the live buffer: as inside mpv. Not
      // repeated while held, that would run through all steps.
      const seek = LIVE_KEYS[event.key];
      const sleep = event.key === "t" || event.key === "T";
      if (sleep || (seek && this.current?.media_type === MediaType.livestream)) {
        if (!event.repeat) {
          if (sleep) this.pressSleep();
          else this.seekLive(seek);
        }
        event.preventDefault();
        event.stopImmediatePropagation();
        return;
      }
      // Volume like inside mpv (top row and numpad); held, it keeps going.
      if (event.key === "+" || event.key === "-") {
        this.command(event.key === "+" ? "volume_up" : "volume_down");
        event.preventDefault();
        event.stopImmediatePropagation();
        return;
      }
      // The same key as inside mpv (`f`, rebound to the app's fullscreen).
      if (event.key === "f" || event.key === "F") {
        this.toggleFullscreen();
        event.preventDefault();
        event.stopImmediatePropagation();
        return;
      }
      // Pause and mute like inside mpv. Space on a focused button (the bar,
      // the side list's entries) stays that button's own.
      if ((event.key === " " && !onButton) || event.key === "m" || event.key === "M") {
        this.command(event.key === " " ? "toggle_pause" : "toggle_mute");
        event.preventDefault();
        event.stopImmediatePropagation();
        return;
      }
    }
    const inFilter = target === this.filterInput();
    // A held key zaps once: mpv's own channel keys do not repeat either.
    const zap = !event.repeat;
    // Up/Down seek a minute in a movie, an episode or a recording, as in mpv.
    const vod = !!this.current && this.current.media_type !== MediaType.livestream;
    switch (event.key) {
      case "F11":
        if (!event.repeat) this.toggleFullscreen();
        break;
      case "Escape":
      case "BrowserBack":
        if (inTextInput && this.filterText) {
          this.filterText = "";
          this.onFilterChange();
        } else this.escape();
        break;
      case "PageDown":
        if (zap) this.next();
        break;
      case "ArrowDown":
        // From the filter field into its results, like a search box; zapping
        // from there would play whatever happens to be next.
        if (inFilter) this.focusFirstResult();
        else if (vod) this.command("seek_back");
        else if (zap) this.next();
        break;
      case "PageUp":
        if (zap) this.prev();
        break;
      case "ArrowUp":
        // The caret's own key in the field: nothing to zap.
        if (inFilter) return;
        if (vod) this.command("seek_forward");
        else if (zap) this.prev();
        break;
      case "Backspace":
        if (inTextInput) return;
        if (zap) this.last();
        break;
      default:
        return;
    }
    event.preventDefault();
    event.stopImmediatePropagation();
  }

  /** A player_command for mpv (pause, mute, volume, seek). */
  private command(command: string) {
    invoke("player_command", { command }).catch(() => undefined);
  }

  /**
   * One digit of a channel number. The typed number shows in mpv's OSD (the
   * only surface over the video) and in the player bar; it is taken after a
   * pause, on Enter or once it is as long as a number gets.
   */
  private typeDigit(digit: string) {
    if (!this.active || !/^[0-9]$/.test(digit)) return;
    if (this.zapTimer !== undefined) clearTimeout(this.zapTimer);
    this.zapTimer = undefined;
    this.zapDigits += digit;
    if (this.zapDigits.length >= PlayerComponent.ZAP_MAX_DIGITS) {
      this.commitZap();
      return;
    }
    this.osd(`${this.zapDigits}_`);
    this.zapTimer = setTimeout(() => this.commitZap(), PlayerComponent.ZAP_TIMEOUT_MS);
  }

  private cancelZap() {
    if (this.zapTimer !== undefined) clearTimeout(this.zapTimer);
    this.zapTimer = undefined;
    this.zapDigits = "";
  }

  /** Switches to the channel with the typed number, if there is one. */
  private async commitZap() {
    const digits = this.zapDigits;
    this.cancelZap();
    if (!digits || !this.active) return;
    const number = parseInt(digits, 10);
    const generation = this.openGeneration;
    const seq = this.switchSeq;
    const channel = this.channelByNumber(number) ?? (await this.lookUpNumber(number));
    // The user moved on (or closed the player) while the backend answered.
    if (this.isStale(generation) || seq !== this.switchSeq || !this.active) return;
    if (!channel) {
      this.osd(this.translate.instant("PLAYER.ZAP_UNKNOWN", { number }));
      return;
    }
    if (this.isPlaying(channel)) {
      // Already on it: replace the typed number with the banner.
      this.showInfo();
      this.scrollActiveIntoView(false);
      return;
    }
    this.zapTo(channel);
  }

  /**
   * The numbered channel from the backend, for a number beyond the channels
   * the page has loaded so far (it loads them page by page). Only when the
   * list is numbered: otherwise the number is a position in it.
   */
  private async lookUpNumber(number: number): Promise<Channel | undefined> {
    if (!this.listNumbers().numbered) return undefined;
    const all = Array.from(this.memory.Sources.keys());
    // The current channel's source first: several sources number alike.
    const own = this.current?.source_id;
    const tries = own !== undefined && all.includes(own) && all.length > 1 ? [[own], all] : [all];
    try {
      for (const sourceIds of tries) {
        const channel = await invoke<Channel | null>("get_channel_by_number", {
          sourceIds,
          number,
          showLocked: this.memory.ShowLocked,
        });
        if (channel) return channel;
      }
    } catch (e) {
      console.error(e);
    }
    return undefined;
  }

  /**
   * The channel of the player's list with that number. A list without any
   * numbers (most M3U playlists) is numbered by its order, starting at 1.
   * Several sources may use the same numbers: the current channel's wins.
   */
  private channelByNumber(number: number): Channel | undefined {
    const list = this.channels;
    if (this.listNumbers().numbered) {
      const matches = list.filter((c) => channelNumber(c) === number);
      const own = this.current?.source_id;
      return matches.find((c) => c.source_id === own) ?? matches[0];
    }
    return number >= 1 ? list[number - 1] : undefined;
  }

  /** Drops the stream info until mpv reports the new stream. */
  private clearStreamInfo() {
    this.streamInfoReady = false;
    this.streamBadges = [];
    this.streamInfoText = "";
    this.liveBehind = 0;
  }

  private setStreamInfo(info: StreamInfo) {
    const badges: StreamBadge[] = [];
    if (info.height) badges.push({ text: resolutionLabel(info.height), extra: false });
    if (info.video_codec)
      badges.push({ text: this.videoCodecName(info.video_codec), extra: false });
    if (info.audio_codec) badges.push({ text: info.audio_codec.toUpperCase(), extra: false });
    if (info.bitrate) {
      const value = this.formatNumber(info.bitrate / 1_000_000, 1, 1);
      badges.push({ text: this.translate.instant("PLAYER.BITRATE_MBITS", { value }), extra: true });
    }
    if (info.fps) {
      const value = this.formatNumber(info.fps, 0, 2);
      badges.push({ text: this.translate.instant("PLAYER.FPS_VALUE", { value }), extra: true });
    }
    this.streamBadges = badges;
    this.streamInfoText = badges.map((b) => b.text).join(" · ");
  }

  private videoCodecName(codec: string): string {
    return VIDEO_CODEC_NAMES[codec.toLowerCase()] ?? codec.toUpperCase();
  }

  private formatNumber(value: number, minDigits: number, maxDigits: number): string {
    const options = { minimumFractionDigits: minDigits, maximumFractionDigits: maxDigits };
    try {
      return value.toLocaleString(this.translate.getCurrentLang() || "en", options);
    } catch {
      return value.toLocaleString(undefined, options);
    }
  }

  private setCurrent(channel: Channel) {
    if (this.current && !sameChannel(this.current, channel)) this.previous = this.current;
    this.current = channel;
    this.keepLiveList(channel);
    const place = this.listNumbers().positions.get(channel.id);
    if (place !== undefined) {
      this.anchor = channel;
      this.anchorPlace = place - 1;
    }
    // mpv keys switch channels in the floating window too: keep its title.
    if (this.active && this.mini) this.setPopout(true);
  }

  /**
   * Catch-up and recordings play with an empty side list (nothing to zap
   * to). A live channel played after them (e.g. the "last channel" key) gets
   * the list of the live channel before back.
   */
  private keepLiveList(channel: Channel) {
    if (channel.media_type !== MediaType.livestream || channel.id === undefined || channel.id < 0) {
      return;
    }
    const list = this.memory.PlayerChannelList;
    if (list.length > 0) {
      this.lastLiveList = list;
      this.lastLiveLoadMore = this.memory.PlayerListLoadMore;
    } else if (this.lastLiveList) {
      this.memory.PlayerChannelList = this.lastLiveList;
      this.memory.PlayerListLoadMore = this.lastLiveLoadMore;
    }
  }

  private filterInput(): HTMLInputElement | null {
    return (
      this.playerList?.nativeElement.querySelector<HTMLInputElement>(".player-list-search") ?? null
    );
  }

  /** ArrowDown in the filter field: on to the first channel it left. */
  private focusFirstResult() {
    this.playerList?.nativeElement
      .querySelector<HTMLElement>(".player-list-item")
      ?.focus({ preventScroll: false });
  }

  private isFocusInList(): boolean {
    const active = document.activeElement as HTMLElement | null;
    return !!active?.classList.contains("player-list-item");
  }

  /** Keeps the active side-list item visible (and focused if asked). */
  private scrollActiveIntoView(focus: boolean) {
    setTimeout(() => {
      const item = this.playerList?.nativeElement.querySelector<HTMLElement>(
        ".player-list-item.active",
      );
      if (!item) return;
      item.scrollIntoView({ block: "nearest" });
      if (focus) item.focus({ preventScroll: true });
    }, 0);
  }

  /**
   * Shows the channel banner (number, name, now/next when the guide has it)
   * over the video; mpv draws it, the only surface visible there. Without
   * `showName` a message already up (the fallback's) stays until now/next
   * arrives. A movie picked up where it was left says so.
   */
  private announce(channel: Channel, showName = true, resumed?: number | null) {
    if (channel.media_type !== MediaType.livestream) {
      this.banner(this.movieBanner(channel, resumed ?? undefined));
      return;
    }
    if (showName) this.banner({ number: this.numberText(channel), title: channel.name ?? "" });
    this.loadNowPlaying(channel, true);
  }

  private movieBanner(channel: Channel, resumed?: number): OsdBanner {
    const banner: OsdBanner = { title: channel.name ?? "" };
    if (resumed !== undefined && resumed > 0) {
      banner.line = this.translate.instant("PLAYER.RESUMED_AT", { time: formatDuration(resumed) });
      const duration = channel.watch_duration;
      if (duration && duration > 0) {
        banner.detail = `/ ${formatDuration(duration)}`;
        banner.progress = Math.min(1, resumed / duration);
      }
      banner.footer = this.translate.instant("PLAYER.RESTART_HINT");
    }
    return banner;
  }

  private liveBanner(channel: Channel, nowPlaying: NowPlaying): OsdBanner {
    const minutes = Math.max(0, Math.ceil((nowPlaying.end_timestamp - Date.now() / 1000) / 60));
    const banner: OsdBanner = {
      number: this.numberText(channel),
      title: channel.name ?? "",
      line: `${this.formatTime(nowPlaying.start_timestamp)}–${this.formatTime(nowPlaying.end_timestamp)} · ${nowPlaying.title}`,
      detail: this.translate.instant("PLAYER.MIN_LEFT", { minutes }),
      progress: programmeProgress(nowPlaying) / 100,
    };
    if (nowPlaying.next) {
      banner.footer = `${this.translate.instant("PLAYER.NEXT")}  ${this.formatTime(nowPlaying.next.start_timestamp)} · ${nowPlaying.next.title}`;
    }
    return banner;
  }

  /**
   * The channel's number for the banner and the side list: the provider's,
   * or its place in an unnumbered list.
   */
  numberText(channel: Channel): string | undefined {
    const number = channelNumber(channel);
    if (number !== undefined) return number.toString();
    const { numbered, positions } = this.listNumbers();
    if (numbered) return undefined;
    return positions.get(channel.id)?.toString();
  }

  /**
   * Whether the side list has provider numbers, and the places of its
   * channels (from 1). Cached per list: the side list asks for every item on each
   * change detection.
   */
  private listNumbers(): { numbered: boolean; positions: Map<number | undefined, number> } {
    const list = this.channels;
    const cache = this.numberCache;
    if (cache && cache.list === list && cache.length === list.length) return cache;
    const numbered = list.some((c) => channelNumber(c) !== undefined);
    const positions = new Map<number | undefined, number>();
    list.forEach((c, i) => {
      if (!positions.has(c.id)) positions.set(c.id, i + 1);
    });
    this.numberCache = { list, length: list.length, numbered, positions };
    return this.numberCache;
  }

  private banner(banner: OsdBanner) {
    if (!this.active || !banner.title) return;
    invoke("player_osd_banner", { banner }).catch(() => undefined);
  }

  private osd(message: string) {
    if (!this.active || !message) return;
    invoke("player_osd", { message }).catch(() => undefined);
  }

  private loadNowPlaying(channel: Channel, announce: boolean) {
    this.nowPlayingService
      .getNowPlaying(channel)
      .then((nowPlaying) => {
        if (!this.active || this.current !== channel) return;
        this.nowPlaying = nowPlaying;
        this.updateProgress();
        if (announce && nowPlaying) this.banner(this.liveBanner(channel, nowPlaying));
      })
      .catch((e) => console.error(e));
  }

  formatTime(timestamp: number): string {
    const lang = this.translate.getCurrentLang() || "en";
    try {
      return new Date(timestamp * 1000).toLocaleTimeString(lang, {
        hour: "2-digit",
        minute: "2-digit",
      });
    } catch {
      return new Date(timestamp * 1000).toLocaleTimeString();
    }
  }

  private updateProgress() {
    const np = this.nowPlaying;
    if (!np) {
      this.nowProgress = 0;
      return;
    }
    const duration = np.end_timestamp - np.start_timestamp;
    const elapsed = Date.now() / 1000 - np.start_timestamp;
    this.nowProgress = duration > 0 ? Math.min(100, Math.max(0, (elapsed / duration) * 100)) : 0;
  }

  private startEpgTimer() {
    if (this.epgTimer !== undefined) return;
    this.epgTimer = setInterval(() => {
      if (!this.active || !this.current) return;
      if (this.nowPlaying && this.nowPlaying.end_timestamp <= Date.now() / 1000) {
        // The programme ended: fetch the one that is on now.
        this.loadNowPlaying(this.current, false);
      } else {
        this.updateProgress();
      }
    }, PlayerComponent.EPG_REFRESH_MS);
  }

  private stopEpgTimer() {
    if (this.epgTimer !== undefined) clearInterval(this.epgTimer);
    this.epgTimer = undefined;
  }

  /**
   * Sends the channel to mpv, rebuilding the player once if it has died. The
   * backend rejects a play on a dead player (and tears its remains down), so
   * without the retry the first click after a crash would be swallowed.
   */
  private async playChannel(channel: Channel): Promise<number | null> {
    try {
      // Where a movie was picked up again, if it was.
      return await invoke<number | null>("player_play", { channel });
    } catch (e) {
      console.error(e);
    }
    this.initialized = false;
    await this.ensureInitialized();
    // The new video window starts inside the app.
    if (this.mini) await this.setPopout(true);
    await invoke("player_set_visible", { visible: true });
    const resumed = await invoke<number | null>("player_play", { channel });
    this.syncBounds();
    return resumed;
  }

  async back() {
    // Invalidates any open()/switch() still awaiting the backend.
    this.closedGeneration = ++this.openGeneration;
    this.switchSeq++;
    if (this.fullscreen) await this.setFullscreen(false);
    // Closing the mini player removes the focused button with it: hand the
    // focus to the page instead of dropping it on <body>.
    const focusToPage = this.mini && this.host.nativeElement.contains(document.activeElement);
    this.active = false;
    this.mini = false;
    this.applyMode();
    if (focusToPage) {
      const main = document.querySelector<HTMLElement>("main");
      if (main) {
        if (!main.hasAttribute("tabindex")) main.setAttribute("tabindex", "-1");
        main.focus({ preventScroll: true });
      }
    }
    this.filterText = "";
    this.nowPlaying = undefined;
    this.clearStreamInfo();
    this.cancelZap();
    this.cancelPendingZap();
    this.cancelHistory();
    this.cancelReconnect();
    this.yieldSource = undefined;
    this.sleep.cancel();
    this.resetFallback();
    this.dropDeferredError();
    this.resetStatus();
    this.stopBoundsSync();
    this.stopEpgTimer();
    try {
      // Back into the app first (a no-op when it is there), so the next open
      // finds the video where the page expects it.
      await invoke("player_set_popout", { popout: false, title: null });
      await invoke("player_set_visible", { visible: false });
      await invoke("player_stop");
    } catch {
      // best effort
    }
    // Playback ended: now a spawn setting changed meanwhile can apply.
    await this.rebuildIfPending();
  }

  async toggleFullscreen() {
    await this.setFullscreen(!this.fullscreen);
  }

  private async setFullscreen(value: boolean) {
    try {
      await getCurrentWindow().setFullscreen(value);
      this.fullscreen = value;
      // Nothing in the picture says how to get out again.
      if (value) this.osd(this.translate.instant("PLAYER.FULLSCREEN_HINT"));
    } catch (e) {
      // Keep the previous state if the OS window couldn't switch, so the layout
      // doesn't pretend to be fullscreen when it isn't.
      this.error.handleError(e);
    }
    // Re-align the native video window after the layout/OS resize settles.
    setTimeout(() => this.syncBounds(), 60);
    setTimeout(() => this.syncBounds(), 250);
    if (!this.fullscreen) setTimeout(() => this.scrollActiveIntoView(false), 60);
  }

  private startBoundsSync() {
    this.syncBounds();
    if (!this.resizeObserver && this.videoHost) {
      this.resizeObserver = new ResizeObserver(() => this.ngZone.run(() => this.syncBounds()));
      this.resizeObserver.observe(this.videoHost.nativeElement);
    }
  }

  private stopBoundsSync() {
    this.resizeObserver?.disconnect();
    this.resizeObserver = undefined;
  }

  @HostListener("window:resize")
  onResize() {
    if (this.active) this.syncBounds();
  }

  /** Locks/unlocks scrolling of the page behind the fixed player overlay. */
  private lockBackgroundScroll(lock: boolean) {
    const value = lock ? "hidden" : "";
    document.documentElement.style.overflow = value;
    document.body.style.overflow = value;
  }

  /** Sends the video host rectangle (physical pixels) to the native window. */
  private syncBounds() {
    const el = this.videoHost?.nativeElement;
    if (!el || !this.active) return;
    const rect = el.getBoundingClientRect();
    // devicePixelRatio (not just OS scale) so the rect stays aligned when the
    // app is zoomed via webview setZoom.
    const dpr = window.devicePixelRatio || 1;
    const w = Math.round(rect.width * dpr);
    const h = Math.round(rect.height * dpr);
    if (w <= 0 || h <= 0) return;
    invoke("player_set_bounds", {
      x: Math.round(rect.left * dpr),
      y: Math.round(rect.top * dpr),
      w,
      h,
    }).catch(() => undefined);
  }

  ngOnDestroy(): void {
    this.subscriptions.forEach((s) => s.unsubscribe());
    this.cancelZap();
    this.cancelPendingZap();
    this.cancelHistory();
    this.cancelReconnect();
    this.sleep.cancel();
    this.dropDeferredError();
    this.resetStatus();
    this.stopBoundsSync();
    this.stopEpgTimer();
    this.unlistens.forEach((unlisten) => unlisten());
    this.lockBackgroundScroll(false);
    document.body.classList.remove(BODY_CLASS, MINI_BODY_CLASS);
    setBackgroundInert(false);
    this.memory.PlayerVisible = false;
    this.memory.PlayerMini = false;
  }
}
