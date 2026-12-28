import {
  AfterViewInit,
  Component,
  ElementRef,
  EventEmitter,
  Input,
  NgZone,
  OnDestroy,
  OnInit,
  Output,
  QueryList,
  ViewChild,
  ViewChildren,
} from "@angular/core";
import { MatMenuTrigger, MatMenuModule } from "@angular/material/menu";
import { invoke } from "@tauri-apps/api/core";
import { TranslateService, TranslatePipe } from "@ngx-translate/core";
import { Subject, Subscription, firstValueFrom } from "rxjs";
import { MemoryService } from "../memory.service";
import { ErrorService } from "../error.service";
import { PlaybackService } from "../playback.service";
import { Channel } from "../models/channel";
import { EPG } from "../models/epg";
import { EPGNotify } from "../models/epgNotify";
import { Filters } from "../models/filters";
import { MediaType } from "../models/mediaType";
import { ViewMode } from "../models/viewMode";
import { ScheduledRecording } from "../models/scheduledRecording";
import { ProgrammeHit } from "../models/epgExtras";
import { EpgAlert, EpgAlertAction, findEpgAlert } from "../models/epgAlert";
import { splitCountryPrefix } from "../country-prefix";
import { uiLocale } from "../utils";
import { GuideEpgCache } from "./guide-epg-cache";
import {
  GuideScope,
  listScope,
  scopeListId,
  storeGuideScope,
  storedGuideScope,
} from "./guide-scope";
import { FavoriteList, FavoriteListsService } from "../favorite-lists/favorite-lists.service";
import { NowPlayingService } from "../now-playing.service";
import { ConfirmService } from "../confirm.service";
import { catchUpChannel, confirmRecordingConflicts } from "../epg-modal/programme-actions";
import { CommonModule } from "@angular/common";
import { FormsModule } from "@angular/forms";
import { CountryNamePipe } from "../pipes/country-name.pipe";

type ProgrammeState = "past" | "now" | "future";

/// What the programme actions need: a guide block's EPG or a search hit.
type Programme = Pick<EPG, "epg_id" | "title" | "start_timestamp" | "end_timestamp">;

export interface GuideBlock {
  epg: EPG;
  /// Offset from the start of the time window and width, in px.
  offset: number;
  width: number;
  state: ProgrammeState;
  /// "Channel: Title, 20:15 – 21:00", the start of the screen reader label
  /// (see blockLabel) and the title of the programme's menu.
  label: string;
  /// Title, time and description for the tooltip.
  tooltip: string;
}

export interface GuideRow {
  channel: Channel;
  /// idle: not requested yet; queued: waiting for a free request slot.
  state: "idle" | "queued" | "loading" | "done" | "error";
  blocks: GuideBlock[];
  /// Programmes the channel has in all (also outside the time window): an
  /// empty row then says "nothing in this time" instead of "no EPG".
  epgCount?: number;
  /// All loaded programmes, laid out again when the window moves.
  epg?: EPG[];
  /// Near the viewport.
  visible?: boolean;
  /// The programmes shown are being fetched again (they got too old).
  refreshing?: boolean;
}

export interface GuideSlot {
  timestamp: number;
  label: string;
}

export interface GuideSearchHit {
  hit: ProgrammeHit;
  state: ProgrammeState;
  /// "20:15 – 21:45".
  time: string;
  /// How much of a running programme has aired, 0..100.
  progress: number;
}

export interface GuideSearchDay {
  /// Local date, "2026-9-29".
  key: string;
  /// "Today", "Tomorrow" or weekday and date.
  label: string;
  hits: GuideSearchHit[];
}

/**
 * TV guide: live channels as rows, time (the whole selected day, 00:00 to
 * 24:00 plus {@link SPILL_SECONDS} for programmes running past midnight, in
 * 30 minute slots) as columns, scrolled to now. EPG data is fetched lazily
 * for the rows near the viewport, at most {@link MAX_IN_FLIGHT} at a time,
 * and cached per channel (GuideEpgCache). A channel's EPG holds all its
 * programmes, so going a day back or ahead only lays the loaded programmes
 * out again.
 */
@Component({
  imports: [CommonModule, FormsModule, TranslatePipe, MatMenuModule, CountryNamePipe],
  selector: "app-tv-guide",
  templateUrl: "./tv-guide.component.html",
  styleUrls: [
    "./tv-guide.component.css",
    "./tv-guide-search.css",
    "./tv-guide-alerts.css",
    "./tv-guide-extras.css",
  ],
})
export class TvGuideComponent implements OnInit, AfterViewInit, OnDestroy {
  static readonly PAGE_SIZE = 36;
  static readonly MAX_IN_FLIGHT = 4;
  static readonly SLOT_SECONDS = 30 * 60;
  /// Rows PageUp / PageDown move the focus by.
  static readonly PAGE_ROWS = 10;
  /// Width of one 30 minute slot in px (keep in sync with --guide-slot-width).
  static readonly SLOT_WIDTH = 120;
  static readonly PX_PER_SECOND = TvGuideComponent.SLOT_WIDTH / TvGuideComponent.SLOT_SECONDS;
  static readonly SEARCH_DEBOUNCE_MS = 300;
  /// The backend answers shorter queries with nothing.
  static readonly SEARCH_MIN_LENGTH = 2;
  static readonly DAY_SECONDS = 24 * 3600;
  /// How many days the window goes back or ahead (catch-up archives and
  /// provider EPG rarely reach further).
  static readonly MAX_DAY_OFFSET = 7;
  /// The earliest start and latest end among the loaded rows' programmes:
  /// how far day navigation leads (canShiftDay).
  private epgFrom?: number;
  private epgUntil?: number;
  /// The window runs on past the day's midnight by this much, so the late
  /// programmes that cross it are shown whole.
  static readonly SPILL_SECONDS = 3 * 3600;
  /// The midnight today began with when the window was laid out; dayOffset
  /// counts from it.
  private today = 0;

  /// The group open in the library, offered in the channel picker.
  @Input() group?: { id: number; name: string };
  /// Which channels are listed. Undefined when opened without a context: the
  /// group if there is one, else what was picked last.
  @Input() scope?: GuideScope;
  @Output() scopeChange = new EventEmitter<GuideScope>();
  /// The favorites lists offered in the channel picker.
  lists: FavoriteList[] = [];
  readonly listScope = listScope;

  readonly slotWidth = TvGuideComponent.SLOT_WIDTH;
  rows: GuideRow[] = [];
  slots: GuideSlot[] = [];
  windowStart = 0;
  windowEnd = 0;
  /// Days the window is moved from today (0: around now).
  dayOffset = 0;
  /// "Today", "Tomorrow" or the date the window shows.
  dayTitle = "";
  timelineWidth = 0;
  nowOffset = 0;
  loading = false;
  loaded = false;
  reachedMax = false;
  loadFailed = false;
  /// Roving tabindex: the one cell reachable with Tab. Column 0 is the
  /// channel name, column i + 1 the i-th programme block of the row.
  activeRow = 0;
  activeCol = 0;
  /// Programme the "future" menu was opened for.
  menuRow?: GuideRow;
  menuBlock?: GuideBlock;
  menuPosition = { x: 0, y: 0 };
  /// "channelId:start" -> scheduled recording id.
  scheduled: Map<string, number> = new Map();
  scheduling = false;
  /// Programme search: while a query is active the results replace the grid
  /// (which is only hidden, so it comes back as it was).
  searchQuery = "";
  searchResults: ProgrammeHit[] = [];
  searchDays: GuideSearchDay[] = [];
  searching = false;
  /// An answer for the current query has arrived.
  searched = false;
  /// Saved searches ("always remind / record"), offered for the current query.
  alerts: EpgAlert[] = [];
  alertBusy = false;

  @ViewChild("scroller") scroller?: ElementRef<HTMLElement>;
  @ViewChild("sentinel") sentinel?: ElementRef<HTMLElement>;
  @ViewChildren("rowEl") rowEls?: QueryList<ElementRef<HTMLElement>>;
  @ViewChild(MatMenuTrigger) menuTrigger?: MatMenuTrigger;

  private page = 0;
  private loadSeq = 0;
  /// Bumped when the guide lists other channels.
  private scopeSeq = 0;
  private readonly loadDone = new Subject<void>();
  private queue: GuideRow[] = [];
  private inFlight = 0;
  private destroyed = false;
  private rowObserver?: IntersectionObserver;
  private sentinelObserver?: IntersectionObserver;
  private observed = new WeakSet<Element>();
  private timer?: ReturnType<typeof setInterval>;
  private subscriptions: Subscription[] = [];
  private timeFormat?: Intl.DateTimeFormat;
  private dayFormat?: Intl.DateTimeFormat;
  /// Bumped on every query change, so answers to older queries are dropped.
  private searchSeq = 0;
  /// The channel list this guide last gave the player, see playChannel.
  private playerList?: Channel[];
  private playerListMore?: Promise<boolean>;
  private searchTimer?: ReturnType<typeof setTimeout>;
  /// Country codes of the channel names, see {@link countryCode}.
  private countryCodes = new Map<string, string | undefined>();

  constructor(
    public memory: MemoryService,
    private error: ErrorService,
    private translate: TranslateService,
    private playback: PlaybackService,
    private cache: GuideEpgCache,
    private ngZone: NgZone,
    private host: ElementRef<HTMLElement>,
    private confirm: ConfirmService,
    private favoriteLists: FavoriteListsService,
    private nowPlaying: NowPlayingService,
  ) {}

  ngOnInit(): void {
    this.computeWindow();
    if (!this.scope || (this.scope === "group" && !this.group)) {
      this.scope = this.group ? "group" : storedGuideScope();
    }
    if (this.favoriteLists.lists.value === undefined) void this.favoriteLists.load();
    else if (this.scopeGone(this.favoriteLists.current())) this.scope = "favorites";
    this.load();
    this.subscriptions.push(
      this.favoriteLists.lists.subscribe((lists) => {
        if (!lists) return;
        this.lists = lists;
        if (this.scopeGone(lists)) this.setScope("favorites");
      }),
      // The guide data was refreshed: fetch what is on screen again.
      this.nowPlaying.changed.subscribe(() => this.refreshStale()),
    );
    this.loadScheduled();
    this.loadAlerts();
    this.memory.get_epg_ids().catch((e) => console.error(e));
    // The "now" line moves every minute; programme states follow it.
    this.timer = setInterval(() => this.tick(), 60 * 1000);
  }

  ngAfterViewInit(): void {
    const root = this.scroller?.nativeElement ?? null;
    if (typeof IntersectionObserver !== "undefined") {
      this.rowObserver = new IntersectionObserver(
        (entries) => this.ngZone.run(() => this.onRowsIntersect(entries)),
        { root, rootMargin: "200px 0px" },
      );
      this.sentinelObserver = new IntersectionObserver(
        (entries) => {
          if (entries.some((e) => e.isIntersecting)) this.ngZone.run(() => this.loadMore());
        },
        { root, rootMargin: "0px 0px 300px 0px" },
      );
      if (this.sentinel) this.sentinelObserver.observe(this.sentinel.nativeElement);
    }
    this.observeRows();
    // The menu's trigger is an invisible anchor: give the focus back to the
    // programme the menu was opened for.
    if (this.menuTrigger) {
      this.subscriptions.push(
        this.menuTrigger.menuClosed.subscribe(() => this.focusCell(this.activeRow, this.activeCol)),
      );
    }
    if (this.rowEls)
      this.subscriptions.push(this.rowEls.changes.subscribe(() => this.observeRows()));
    // The day is laid out from midnight: open it at the now line.
    this.scrollTimeline("now");
  }

  ngOnDestroy(): void {
    this.destroyed = true;
    this.rowObserver?.disconnect();
    this.sentinelObserver?.disconnect();
    if (this.timer !== undefined) clearInterval(this.timer);
    if (this.searchTimer !== undefined) clearTimeout(this.searchTimer);
    this.subscriptions.forEach((s) => s.unsubscribe());
    this.queue = [];
    this.loadDone.complete();
  }

  // ------------------------------------------------------------ time window

  /// Midnight (local time) of the day `offset` days from today, in seconds.
  /// Through Date: a day with a DST switch has 23 or 25 hours.
  private static dayStart(offset: number): number {
    const day = new Date();
    day.setHours(0, 0, 0, 0);
    day.setDate(day.getDate() + offset);
    return Math.floor(day.getTime() / 1000);
  }

  private computeWindow() {
    const now = Math.floor(Date.now() / 1000);
    const slot = TvGuideComponent.SLOT_SECONDS;
    this.today = TvGuideComponent.dayStart(0);
    this.windowStart = TvGuideComponent.dayStart(this.dayOffset);
    // The end of the selected day (its midnight), without the spill.
    const dayEnd = TvGuideComponent.dayStart(this.dayOffset + 1);
    const count = Math.ceil((dayEnd + TvGuideComponent.SPILL_SECONDS - this.windowStart) / slot);
    this.windowEnd = this.windowStart + count * slot;
    this.timelineWidth = count * TvGuideComponent.SLOT_WIDTH;
    this.slots = Array.from({ length: count }, (_, i) => {
      const timestamp = this.windowStart + i * slot;
      return { timestamp, label: this.formatTime(timestamp) };
    });
    this.dayTitle = this.dayLabel(new Date(this.windowStart * 1000));
    this.updateNow(now);
  }

  /**
   * Lays the window out again (after it moved to another day) and scrolls
   * it: "now" brings the now line in, "start" goes to the day's beginning.
   */
  private moveWindow(scroll: "now" | "start") {
    this.layoutWindow();
    this.scrollTimeline(scroll);
  }

  private layoutWindow() {
    this.computeWindow();
    for (const row of this.rows) {
      if (row.epg) this.applyEpg(row, row.epg);
    }
  }

  /**
   * Left open past midnight: "today" moves on to the next day, a window on
   * another day stays on its calendar day ("tomorrow" becomes "today").
   */
  private followCalendar() {
    const today = TvGuideComponent.dayStart(0);
    if (today === this.today) return;
    if (this.dayOffset !== 0) {
      // Rounded: a day with a DST switch has 23 or 25 hours.
      this.dayOffset -= Math.round((today - this.today) / TvGuideComponent.DAY_SECONDS);
      if (Math.abs(this.dayOffset) <= TvGuideComponent.MAX_DAY_OFFSET) {
        this.layoutWindow();
        return;
      }
      this.dayOffset = 0;
    }
    this.moveWindow("now");
  }

  private scrollTimeline(scroll: "now" | "start") {
    const el = this.scroller?.nativeElement;
    if (!el) return;
    // scrollLeft runs negative from the start edge in right-to-left layouts.
    const sign = getComputedStyle(this.host.nativeElement).direction === "rtl" ? -1 : 1;
    // One slot of what already ran stays in view before the now line.
    const offset =
      scroll === "now" && this.nowVisible()
        ? Math.max(0, this.nowOffset - TvGuideComponent.SLOT_WIDTH)
        : 0;
    el.scrollLeft = sign * offset;
  }

  /** "Now": back to today, with the now line in view. */
  goToNow() {
    this.dayOffset = 0;
    this.moveWindow("now");
  }

  /** A day back (-1) or ahead (+1): today opens at now, other days at 00:00. */
  shiftDay(days: number) {
    this.followCalendar();
    if (!this.canShiftDay(days)) return;
    this.dayOffset += days;
    this.moveWindow(this.dayOffset === 0 ? "now" : "start");
  }

  /**
   * Only to a day the loaded programmes reach: the backend keeps no past
   * programmes (except catch-up) and a limited number ahead, so most other
   * days would show empty rows. Today is always reachable.
   */
  canShiftDay(days: number): boolean {
    const target = this.dayOffset + days;
    if (Math.abs(target) > TvGuideComponent.MAX_DAY_OFFSET) return false;
    if (target === 0) return true;
    if (this.epgFrom === undefined || this.epgUntil === undefined) return false;
    const start = TvGuideComponent.dayStart(target);
    const end = TvGuideComponent.dayStart(target + 1);
    return this.epgFrom < end && this.epgUntil > start;
  }

  private updateNow(now: number) {
    this.nowOffset = (now - this.windowStart) * TvGuideComponent.PX_PER_SECOND;
  }

  nowVisible(): boolean {
    return this.nowOffset >= 0 && this.nowOffset <= this.timelineWidth;
  }

  private tick() {
    const now = Date.now() / 1000;
    this.followCalendar();
    this.updateNow(now);
    for (const row of this.rows) {
      for (const block of row.blocks) block.state = this.stateOf(block.epg, now);
    }
    if (this.searchResults.length > 0) this.groupResults(now);
    this.refreshStale();
  }

  private stateOf(programme: Programme, now = Date.now() / 1000): ProgrammeState {
    if (programme.end_timestamp <= now) return "past";
    if (programme.start_timestamp > now) return "future";
    return "now";
  }

  formatTime(timestamp: number): string {
    if (!this.timeFormat) {
      try {
        this.timeFormat = new Intl.DateTimeFormat(uiLocale(this.translate), { timeStyle: "short" });
      } catch {
        this.timeFormat = new Intl.DateTimeFormat(undefined, { timeStyle: "short" });
      }
    }
    return this.timeFormat.format(timestamp * 1000);
  }

  private timeRange(programme: Programme): string {
    return `${this.formatTime(programme.start_timestamp)} – ${this.formatTime(programme.end_timestamp)}`;
  }

  /// "Today", "Tomorrow", else weekday and date in the UI language.
  private dayLabel(date: Date): string {
    const today = new Date();
    today.setHours(0, 0, 0, 0);
    const day = new Date(date);
    day.setHours(0, 0, 0, 0);
    // Rounded: a day with a DST switch has 23 or 25 hours.
    const diff = Math.round((day.getTime() - today.getTime()) / (24 * 3600 * 1000));
    if (diff === 0) return this.translate.instant("GUIDE.TODAY");
    if (diff === 1) return this.translate.instant("GUIDE.TOMORROW");
    if (!this.dayFormat) {
      const options: Intl.DateTimeFormatOptions = {
        weekday: "long",
        day: "numeric",
        month: "long",
      };
      try {
        this.dayFormat = new Intl.DateTimeFormat(uiLocale(this.translate), options);
      } catch {
        this.dayFormat = new Intl.DateTimeFormat(undefined, options);
      }
    }
    return this.dayFormat.format(date);
  }

  // ------------------------------------------------------------------- rows

  /// The favorites list shown was deleted.
  private scopeGone(lists: FavoriteList[]): boolean {
    const id = scopeListId(this.scope);
    return id !== undefined && !lists.some((l) => l.id === id);
  }

  /** The channel picker: remembered for the next time the guide is opened. */
  pickScope(scope: GuideScope) {
    storeGuideScope(scope);
    this.setScope(scope);
  }

  private setScope(scope: GuideScope) {
    if (scope === this.scope) return;
    this.scope = scope;
    this.scopeChange.emit(scope);
    this.scopeSeq++;
    // Not mixed with the other channels when loading these fails.
    this.rows = [];
    this.queue = [];
    this.page = 0;
    this.reachedMax = false;
    this.activeRow = this.activeCol = 0;
    if (this.scroller) this.scroller.nativeElement.scrollTop = 0;
    void this.load();
  }

  private filters(page: number): Filters {
    const list = scopeListId(this.scope);
    const favorites = this.scope === "favorites" || list !== undefined;
    return {
      query: "",
      source_ids: Array.from(this.memory.Sources.keys()),
      media_types: [MediaType.livestream],
      view_type: favorites ? ViewMode.Favorites : ViewMode.All,
      favorite_list: list,
      page,
      group_id: this.scope === "group" ? this.group?.id : undefined,
      use_keywords: false,
      sort: this.memory.Sort.value[0],
      show_locked: this.memory.ShowLocked,
    };
  }

  async load(more = false) {
    if (this.loading && more) return;
    const seq = ++this.loadSeq;
    const page = more ? this.page + 1 : 1;
    this.loading = true;
    try {
      const channels = await invoke<Channel[]>("search", { filters: this.filters(page) });
      if (seq !== this.loadSeq || this.destroyed) return;
      this.page = page;
      const rows = channels.map((channel) => this.toRow(channel));
      if (!more) this.epgFrom = this.epgUntil = undefined;
      this.rows = more ? this.rows.concat(rows) : rows;
      this.reachedMax = channels.length < TvGuideComponent.PAGE_SIZE;
      this.loadFailed = false;
      // A player started from here gets the rows loaded since as well.
      if (this.playerList && this.memory.PlayerChannelList === this.playerList) {
        this.publishPlayerList();
      }
    } catch (e) {
      if (seq !== this.loadSeq) return;
      this.loadFailed = true;
      this.error.handleError(e);
    } finally {
      if (seq === this.loadSeq) {
        this.loading = false;
        this.loaded = true;
        this.loadDone.next();
      }
    }
  }

  loadMore(explicit = false) {
    if (this.loading || this.reachedMax || !this.loaded) return;
    if (this.loadFailed && !explicit) return;
    this.load(true);
  }

  private toRow(channel: Channel): GuideRow {
    const row: GuideRow = { channel, state: "idle", blocks: [] };
    const cached = this.cache.fresh(channel.id);
    if (cached) this.applyEpg(row, cached);
    return row;
  }

  private observeRows() {
    if (!this.rowObserver || !this.rowEls) return;
    for (const ref of this.rowEls) {
      const el = ref.nativeElement;
      if (this.observed.has(el)) continue;
      this.observed.add(el);
      this.rowObserver.observe(el);
    }
  }

  private onRowsIntersect(entries: IntersectionObserverEntry[]) {
    for (const entry of entries) {
      const index = Number((entry.target as HTMLElement).dataset["row"]);
      const row = this.rows[index];
      if (!row) continue;
      row.visible = entry.isIntersecting;
      if (row.visible) this.request(row);
      else if (this.queue.includes(row)) {
        // Scrolled past before its turn came: fetch it when it is back.
        this.queue = this.queue.filter((r) => r !== row);
        if (row.refreshing) row.refreshing = false;
        else row.state = "idle";
      }
    }
  }

  /** A row whose EPG request failed: try it again. */
  retry(row: GuideRow) {
    if (row.state !== "error") return;
    row.state = "idle";
    this.request(row);
  }

  /** Queues the EPG request of a row (no-op when loaded or already queued).
   *  Programmes that got too old stay on screen until the new ones are in. */
  request(row: GuideRow) {
    if (this.isStale(row)) row.refreshing = true;
    else if (row.state === "idle") row.state = "queued";
    else return;
    this.queue.push(row);
    this.pump();
  }

  private isStale(row: GuideRow): boolean {
    return (
      row.state === "done" &&
      !row.refreshing &&
      row.channel.id !== undefined &&
      !this.cache.fresh(row.channel.id)
    );
  }

  /// Fetches the rows on screen again whose guide data expired or was dropped;
  /// the others follow when they scroll in.
  private refreshStale() {
    for (const row of this.rows) {
      if (row.visible && this.isStale(row)) this.request(row);
    }
  }

  private pump() {
    while (!this.destroyed && this.inFlight < TvGuideComponent.MAX_IN_FLIGHT) {
      const row = this.queue.shift();
      if (!row) return;
      this.fetch(row);
    }
  }

  private async fetch(row: GuideRow) {
    this.inFlight++;
    if (!row.refreshing) row.state = "loading";
    try {
      const epg = await invoke<EPG[]>("get_epg", { channel: row.channel });
      if (row.channel.id !== undefined) this.cache.set(row.channel.id, epg);
      this.applyEpg(row, epg);
    } catch (e) {
      console.error(e);
      // Shown apart from "no EPG", with a retry: the channel may well have one.
      // Programmes already shown stay; the next minute tick tries again.
      if (!row.refreshing) row.state = "error";
    } finally {
      row.refreshing = false;
      this.inFlight--;
      this.pump();
    }
  }

  private applyEpg(row: GuideRow, epg: EPG[]) {
    for (const e of epg) {
      this.epgFrom = Math.min(this.epgFrom ?? e.start_timestamp, e.start_timestamp);
      this.epgUntil = Math.max(this.epgUntil ?? e.end_timestamp, e.end_timestamp);
    }
    const px = TvGuideComponent.PX_PER_SECOND;
    const now = Date.now() / 1000;
    const catchUp = this.translate.instant("GUIDE.CATCHUP_AVAILABLE");
    const recordNow = this.translate.instant("GUIDE.NOW_MENU_HINT");
    const channel = row.channel.name ?? "";
    row.epg = epg;
    row.epgCount = epg.length;
    row.blocks = epg
      .filter((e) => e.end_timestamp > this.windowStart && e.start_timestamp < this.windowEnd)
      .sort((a, b) => a.start_timestamp - b.start_timestamp)
      .map((e) => {
        const start = Math.max(e.start_timestamp, this.windowStart);
        const end = Math.min(e.end_timestamp, this.windowEnd);
        const time = this.timeRange(e);
        const state = this.stateOf(e, now);
        // How to reach what a click does not: the archive of a past
        // programme, the recording of a running one (context menu).
        const hint = e.timeshift_url ? catchUp : state === "now" ? recordNow : "";
        return {
          epg: e,
          offset: (start - this.windowStart) * px,
          width: Math.max(4, (end - start) * px),
          state,
          label: this.translate.instant("GUIDE.PROGRAMME_LABEL", {
            channel,
            title: e.title,
            time,
          }),
          tooltip: [e.title, time, e.description, hint].filter((x) => !!x).join("\n"),
        };
      });
    row.state = "done";
    // Keep the roving tab stop on an existing cell.
    if (this.rows[this.activeRow] === row && this.activeCol > row.blocks.length) {
      this.activeCol = row.blocks.length;
    }
  }

  trackRow(_: number, row: GuideRow) {
    return row.channel.id;
  }

  trackBlock(_: number, block: GuideBlock) {
    return block.epg.start_timestamp;
  }

  cellId(row: number, col: number): string {
    return `guide-cell-${row}-${col}`;
  }

  tabIndex(row: number, col: number): number {
    return row === this.activeRow && col === this.activeCol ? 0 : -1;
  }

  /**
   * The screen reader label of a programme: channel, title and time, then
   * what is special about it. The states change while the guide is open
   * (the clock, recordings and reminders), so they are not part of
   * block.label.
   */
  blockLabel(row: GuideRow, block: GuideBlock): string {
    const now = block.state === "now";
    const catchup = !!block.epg.timeshift_url;
    const scheduled = this.scheduledId(row, block) !== undefined;
    const reminder = this.reminderOn(block.epg);
    // Asked on every change detection for every block: translated only when
    // the block's state or the language changed.
    const key = `${this.translate.getCurrentLang()}|${block.label}|${+now}${+catchup}${+scheduled}${+reminder}`;
    const cached = this.blockLabels.get(block);
    if (cached?.key === key) return cached.label;
    const states: string[] = [];
    if (now) states.push(this.translate.instant("EPG.PLAYING_NOW"));
    if (catchup) states.push(this.translate.instant("GUIDE.CATCHUP_AVAILABLE"));
    if (scheduled) states.push(this.translate.instant("GUIDE.STATE_RECORDING_SCHEDULED"));
    if (reminder) states.push(this.translate.instant("GUIDE.STATE_REMINDER_SET"));
    const label = [block.label, ...states].join(". ");
    this.blockLabels.set(block, { key, label });
    return label;
  }

  /// Accessible labels per block (see blockLabel); dropped with the blocks.
  private blockLabels = new WeakMap<GuideBlock, { key: string; label: string }>();

  /// The country code shown as a pill in front of the name ("badge" mode).
  /// Cached per name: every row asks for it on each change detection.
  countryCode(name?: string): string | undefined {
    if (this.memory.CountryPrefixMode !== "badge" || !name) return undefined;
    if (!this.countryCodes.has(name)) {
      if (this.countryCodes.size > 5000) this.countryCodes.clear();
      this.countryCodes.set(name, splitCountryPrefix(name).code);
    }
    return this.countryCodes.get(name);
  }

  // ----------------------------------------------------------------- search

  searchActive(): boolean {
    return this.searchQuery.trim().length >= TvGuideComponent.SEARCH_MIN_LENGTH;
  }

  onSearchChange(query: string) {
    this.searchQuery = query;
    const seq = ++this.searchSeq;
    if (this.searchTimer !== undefined) clearTimeout(this.searchTimer);
    this.searchTimer = undefined;
    const term = query.trim();
    if (term.length < TvGuideComponent.SEARCH_MIN_LENGTH) {
      this.searching = false;
      this.searched = false;
      this.searchResults = [];
      this.searchDays = [];
      return;
    }
    this.searching = true;
    this.searchTimer = setTimeout(
      () => this.runSearch(term, seq),
      TvGuideComponent.SEARCH_DEBOUNCE_MS,
    );
  }

  /** Escape in the field or the results empties the field; only an empty
   *  field lets it navigate back. */
  onSearchKeyDown(event: KeyboardEvent) {
    if (event.key !== "Escape" || !this.searchQuery) return;
    event.preventDefault();
    event.stopPropagation();
    this.clearSearch();
    // The focus may have been on a result, which is gone now.
    this.focusById("guide-search");
  }

  clearSearch() {
    this.onSearchChange("");
  }

  private async runSearch(query: string, seq: number) {
    this.searchTimer = undefined;
    try {
      const hits = await invoke<ProgrammeHit[]>("search_programmes", {
        query,
        showLocked: this.memory.ShowLocked,
      });
      if (seq !== this.searchSeq || this.destroyed) return;
      this.searchResults = hits;
      this.groupResults();
    } catch (e) {
      if (seq !== this.searchSeq || this.destroyed) return;
      this.searchResults = [];
      this.searchDays = [];
      this.error.handleError(e);
    } finally {
      if (seq === this.searchSeq) {
        this.searching = false;
        this.searched = true;
      }
    }
  }

  /// Groups the hits (ordered by start) by local day; a programme that is
  /// already running counts as today even when it started yesterday.
  private groupResults(now = Date.now() / 1000) {
    const days = new Map<string, GuideSearchDay>();
    for (const hit of this.searchResults) {
      const date = new Date(Math.max(hit.start_timestamp, now) * 1000);
      const key = `${date.getFullYear()}-${date.getMonth() + 1}-${date.getDate()}`;
      let day = days.get(key);
      if (!day) {
        day = { key, label: this.dayLabel(date), hits: [] };
        days.set(key, day);
      }
      const duration = hit.end_timestamp - hit.start_timestamp;
      const aired = duration > 0 ? ((now - hit.start_timestamp) / duration) * 100 : 0;
      day.hits.push({
        hit,
        state: this.stateOf(hit, now),
        time: this.timeRange(hit),
        progress: Math.min(100, Math.max(0, aired)),
      });
    }
    this.searchDays = Array.from(days.values());
  }

  trackDay(_: number, day: GuideSearchDay) {
    return day.key;
  }

  /// One guide programme can be on several playlist channels.
  trackHit(_: number, item: GuideSearchHit) {
    return `${item.hit.channel.id}:${item.hit.epg_id}`;
  }

  // ---------------------------------------------------------------- actions

  async playChannel(channel: Channel) {
    try {
      await this.playback.play(channel, this.publishPlayerList());
      await this.playback.addToHistory(channel);
    } catch (e) {
      this.error.handleError(e);
    }
  }

  /**
   * The rows loaded so far, for the player's side list and channel keys.
   * The guide loads its channels page by page as it is scrolled (like the
   * library grid), so the list grows with it while the player still uses it;
   * loading every channel of a large playlist up front just for zapping
   * would cost more than it gives.
   */
  private publishPlayerList(): Channel[] {
    this.playerList = this.rows.map((r) => r.channel);
    this.memory.PlayerChannelList = this.playerList;
    this.memory.PlayerListLoadMore = this.loadMoreForPlayer;
    return this.playerList;
  }

  /// MemoryService.PlayerListLoadMore; calls meanwhile share one load.
  private readonly loadMoreForPlayer = (): Promise<boolean> => {
    this.playerListMore ??= this.extendPlayerList().finally(
      () => (this.playerListMore = undefined),
    );
    return this.playerListMore;
  };

  /// Loads the next page of rows for the player. False when there is none,
  /// it failed, or the player does not play from this guide (any more).
  private async extendPlayerList(): Promise<boolean> {
    const list = this.playerList;
    const scope = this.scopeSeq;
    const following = () =>
      !this.destroyed &&
      scope === this.scopeSeq &&
      this.memory.PlayerChannelList === this.playerList;
    if (!list || !following()) return false;
    if (this.loading) await firstValueFrom(this.loadDone, { defaultValue: undefined });
    else if (this.rows.length > list.length) this.publishPlayerList();
    else if (!this.reachedMax) await this.load(true);
    return following() && this.playerList!.length > list.length;
  }

  /** Enter / click on a programme block. */
  async activate(row: GuideRow, block: GuideBlock, event?: Event) {
    const state = this.stateOf(block.epg);
    if (state === "now") {
      await this.playChannel(row.channel);
    } else if (state === "past") {
      if (block.epg.timeshift_url) await this.timeshift(row, block.epg);
      else this.error.info(this.translate.instant("GUIDE.NO_CATCHUP"));
    } else {
      this.openFutureMenu(row, block, event);
    }
  }

  /**
   * Catch-up, played the way the EPG modal does: through the shared
   * playback path, so it opens in the embedded player instead of a second
   * mpv window (and a second provider connection). Nothing to zap to from
   * an archived programme.
   */
  private async timeshift(row: GuideRow, epg: EPG) {
    const channel = catchUpChannel(epg, row.channel, uiLocale(this.translate));
    try {
      await this.playback.play(channel, []);
    } catch (e) {
      this.error.handleError(e);
    }
  }

  /**
   * Context menu (right click, menu key) on a programme: the running one
   * can be recorded from now on there, its click plays the channel.
   */
  onBlockContextMenu(row: GuideRow, block: GuideBlock, event: MouseEvent) {
    event.preventDefault();
    if (this.stateOf(block.epg) === "past") return;
    this.openFutureMenu(row, block, event);
  }

  /** The menu is for the running programme (record from now, watch). */
  menuIsNow(): boolean {
    return !!this.menuBlock && this.stateOf(this.menuBlock.epg) === "now";
  }

  /** Plays the channel of the programme the menu was opened for. */
  async watchMenuChannel() {
    if (this.menuRow) await this.playChannel(this.menuRow.channel);
  }

  private openFutureMenu(row: GuideRow, block: GuideBlock, event?: Event) {
    this.menuRow = row;
    this.menuBlock = block;
    const target = (event?.currentTarget ?? event?.target) as HTMLElement | null;
    const rect = target?.getBoundingClientRect();
    const mouse = event instanceof MouseEvent && event.detail > 0 ? event : undefined;
    this.menuPosition = mouse
      ? { x: mouse.clientX, y: mouse.clientY }
      : { x: rect ? rect.left + 8 : 0, y: rect ? rect.bottom : 0 };
    // Let the hidden trigger move to the new position before the menu opens
    // (unless the guide was left meanwhile: the menu's injector is gone).
    setTimeout(() => {
      if (!this.destroyed) this.menuTrigger?.openMenu();
    }, 0);
  }

  private scheduleKey(channelId: number | undefined, start: number) {
    return `${channelId}:${start}`;
  }

  scheduledId(row?: GuideRow, block?: GuideBlock): number | undefined {
    if (!row || !block) return undefined;
    return this.scheduledFor(row.channel, block.epg);
  }

  scheduledFor(channel: Channel, programme: Programme): number | undefined {
    return this.scheduled.get(this.scheduleKey(channel.id, programme.start_timestamp));
  }

  async loadScheduled() {
    try {
      const recordings = await invoke<ScheduledRecording[]>("get_scheduled_recordings");
      this.scheduled = new Map(
        recordings.map((r) => [this.scheduleKey(r.channel_id, r.start_timestamp), r.id]),
      );
    } catch (e) {
      console.error(e);
    }
  }

  /** Recording of the programme the menu was opened for. */
  async toggleRecording() {
    if (!this.menuRow || !this.menuBlock) return;
    await this.toggleSchedule(this.menuRow.channel, this.menuBlock.epg);
  }

  /** Schedules or cancels a recording (guide menu and search results). */
  async toggleSchedule(channel: Channel, programme: Programme) {
    if (this.scheduling || channel.id === undefined) return;
    this.scheduling = true;
    const id = this.scheduledFor(channel, programme);
    try {
      if (id === undefined) {
        // More recordings than the source has streams for: ask first.
        const go = await confirmRecordingConflicts(
          this.confirm,
          channel.id,
          programme.start_timestamp,
          programme.end_timestamp,
          this.sourceName(channel),
          uiLocale(this.translate),
        );
        if (!go) return;
        await invoke("schedule_recording", {
          channelId: channel.id,
          title: programme.title,
          startTimestamp: programme.start_timestamp,
          endTimestamp: programme.end_timestamp,
        });
        this.error.success(this.translate.instant("TOAST.RECORDING_SCHEDULED"));
      } else {
        await invoke("cancel_scheduled_recording", { id });
        this.error.success(this.translate.instant("TOAST.RECORDING_CANCELLED"));
      }
    } catch (e) {
      this.error.handleError(e);
    } finally {
      this.scheduling = false;
    }
    await this.loadScheduled();
  }

  private sourceName(channel: Channel): string {
    return channel.source_id === undefined
      ? ""
      : (this.memory.Sources.get(channel.source_id)?.name ?? "");
  }

  notificationOn(block?: GuideBlock): boolean {
    return !!block && this.reminderOn(block.epg);
  }

  reminderOn(programme: Programme): boolean {
    return this.memory.Watched_epgs.has(programme.epg_id);
  }

  /** Reminder for the programme the menu was opened for. */
  async toggleNotification() {
    if (!this.menuRow || !this.menuBlock) return;
    await this.toggleReminder(this.menuRow.channel, this.menuBlock.epg);
  }

  /** Reminder, the same commands as the EPG modal's bell (guide menu and
   *  search results). */
  async toggleReminder(channel: Channel, programme: Programme) {
    if (this.memory.LoadingNotification || !this.memory.trayEnabled) return;
    this.memory.LoadingNotification = true;
    try {
      if (!this.reminderOn(programme)) {
        const epg: EPGNotify = {
          channel_name: channel.name ?? "",
          epg_id: programme.epg_id,
          start_timestamp: programme.start_timestamp,
          title: programme.title,
        };
        await invoke("add_epg", { epg });
        this.error.success(this.translate.instant("TOAST.NOTIFICATION_ADDED"));
      } else {
        await invoke("remove_epg", { epgId: programme.epg_id });
        this.error.success(this.translate.instant("TOAST.NOTIFICATION_REMOVED"));
      }
      await this.memory.get_epg_ids();
    } catch (e) {
      this.error.handleError(e);
    } finally {
      this.memory.LoadingNotification = false;
    }
  }

  // ----------------------------------------------------------------- alerts

  async loadAlerts() {
    try {
      this.alerts = (await invoke<EpgAlert[]>("get_epg_alerts")) ?? [];
    } catch (e) {
      console.error(e);
    }
  }

  /// The saved search for the current query and action, shown as active.
  alertFor(action: EpgAlertAction): EpgAlert | undefined {
    return findEpgAlert(this.alerts, this.searchQuery, action);
  }

  /// Offered with XMLTV data only (nothing to match without it), but an
  /// existing alert stays visible so it can be removed.
  alertsOffered(): boolean {
    return (
      this.searchActive() &&
      (this.memory.HasXmltv || !!this.alertFor("remind") || !!this.alertFor("record"))
    );
  }

  /** Saves the current query as an alert; the backend applies it at once. */
  async addAlert(action: EpgAlertAction) {
    const query = this.searchQuery.trim();
    if (this.alertBusy || !this.searchActive() || this.alertFor(action)) return;
    if (action === "remind" && !this.memory.trayEnabled) return;
    this.alertBusy = true;
    try {
      await invoke<number>("add_epg_alert", { query, action });
      this.error.success(
        this.translate.instant(
          action === "remind" ? "GUIDE.ALERT_REMIND_ADDED" : "GUIDE.ALERT_RECORD_ADDED",
          { query },
        ),
      );
    } catch (e) {
      this.error.handleError(e);
    } finally {
      this.alertBusy = false;
    }
    // The result rows show the reminders and recordings it just created.
    await Promise.all([
      this.loadAlerts(),
      this.loadScheduled(),
      this.memory.get_epg_ids().catch((e) => console.error(e)),
    ]);
    // The button turned into the "active" chip: keep the focus on it.
    this.focusById(`guide-alert-${action}-remove`);
  }

  /** Stops future matches; reminders and recordings made so far stay. */
  async removeAlert(alert: EpgAlert) {
    if (this.alertBusy) return;
    this.alertBusy = true;
    try {
      await invoke("delete_epg_alert", { id: alert.id });
      this.error.success(this.translate.instant("GUIDE.ALERT_REMOVED", { query: alert.query }));
    } catch (e) {
      this.error.handleError(e);
    } finally {
      this.alertBusy = false;
    }
    await this.loadAlerts();
    this.focusById(`guide-alert-${alert.action}-add`);
  }

  private focusById(id: string) {
    setTimeout(() => document.getElementById(id)?.focus(), 0);
  }

  // --------------------------------------------------------------- keyboard

  onFocusCell(row: number, col: number) {
    this.activeRow = row;
    this.activeCol = col;
  }

  onKeyDown(event: KeyboardEvent) {
    const keys = ["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "Home", "End"];
    if (!keys.includes(event.key) && event.key !== "PageUp" && event.key !== "PageDown") return;
    if (this.rows.length === 0) return;
    // The home page's own arrow key navigation must not run as well.
    event.preventDefault();
    event.stopPropagation();
    const rtl = getComputedStyle(this.host.nativeElement).direction === "rtl";
    let row = Math.min(this.activeRow, this.rows.length - 1);
    let col = this.activeCol;
    const current = this.rows[row];
    col = Math.min(col, current.blocks.length);
    switch (event.key) {
      case "ArrowLeft":
      case "ArrowRight": {
        const forward = (event.key === "ArrowRight") !== rtl;
        col = Math.min(current.blocks.length, Math.max(0, col + (forward ? 1 : -1)));
        break;
      }
      case "Home":
        col = 0;
        break;
      case "End":
        col = current.blocks.length;
        break;
      case "ArrowUp":
      case "ArrowDown": {
        const target = row + (event.key === "ArrowDown" ? 1 : -1);
        if (target < 0) return;
        if (target >= this.rows.length) {
          this.loadMore();
          return;
        }
        col = this.matchingCol(current, col, this.rows[target]);
        row = target;
        break;
      }
      case "PageUp":
      case "PageDown": {
        const step = TvGuideComponent.PAGE_ROWS * (event.key === "PageDown" ? 1 : -1);
        let target = row + step;
        if (target >= this.rows.length) {
          // Up to the last row loaded so far; the next page comes meanwhile
          // (and with it the bottom of the guide, as when scrolling there).
          this.loadMore();
          target = this.rows.length - 1;
        }
        target = Math.max(0, target);
        if (target === row) return;
        col = this.matchingCol(current, col, this.rows[target]);
        row = target;
        break;
      }
    }
    this.focusCell(row, col);
  }

  /// The column in `target` whose programme overlaps the one focused in
  /// `from` (the channel name stays the channel name).
  private matchingCol(from: GuideRow, col: number, target: GuideRow): number {
    if (col === 0 || target.blocks.length === 0) return 0;
    const block = from.blocks[col - 1];
    if (!block) return 0;
    const mid = block.offset + block.width / 2;
    let best = 0;
    let bestDistance = Number.POSITIVE_INFINITY;
    target.blocks.forEach((b, i) => {
      const distance =
        mid < b.offset ? b.offset - mid : mid > b.offset + b.width ? mid - b.offset - b.width : 0;
      if (distance < bestDistance) {
        bestDistance = distance;
        best = i + 1;
      }
    });
    return best;
  }

  private focusCell(row: number, col: number) {
    this.activeRow = row;
    this.activeCol = col;
    // Wait for the tabindex change to render.
    setTimeout(() => {
      const el = document.getElementById(this.cellId(row, col));
      el?.focus({ preventScroll: true });
      el?.scrollIntoView({ block: "nearest", inline: "nearest" });
    }, 0);
  }
}
