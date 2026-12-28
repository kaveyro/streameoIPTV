import { ComponentFixture, TestBed } from "@angular/core/testing";

import { TvGuideComponent } from "./tv-guide.component";
import { GUIDE_EPG_TTL_MS, GuideEpgCache } from "./guide-epg-cache";
import { GUIDE_SCOPE, GuideScope } from "./guide-scope";
import { NowPlayingService } from "../now-playing.service";
import { ViewMode } from "../models/viewMode";
import { SortType } from "../models/sortType";
import { MemoryService } from "../memory.service";
import { PlaybackService } from "../playback.service";
import { ConfirmService } from "../confirm.service";
import { Channel } from "../models/channel";
import { EPG } from "../models/epg";
import { Filters } from "../models/filters";
import { MediaType } from "../models/mediaType";
import { ProgrammeHit } from "../models/epgExtras";
import { EpgAlert } from "../models/epgAlert";
import { TranslateService } from "@ngx-translate/core";
import { firstValueFrom } from "rxjs";
import { emit } from "@tauri-apps/api/event";
import {
  IpcCall,
  TEST_IMPORTS,
  TEST_PROVIDERS,
  callsOf,
  mockTauri,
  resetTauri,
  settle,
} from "../../testing/test-helpers";

describe("TvGuideComponent", () => {
  let component: TvGuideComponent;
  let fixture: ComponentFixture<TvGuideComponent>;
  let element: HTMLElement;
  let calls: IpcCall[];

  const now = Math.floor(Date.now() / 1000);
  const channels: Channel[] = [
    { id: 1, name: "One", media_type: MediaType.livestream, favorite: false, source_id: 1 },
    { id: 2, name: "Two", media_type: MediaType.livestream, favorite: false, source_id: 1 },
  ];
  const programme = (title: string, start: number, end: number, archive = false): EPG => ({
    epg_id: title,
    title,
    description: `About ${title}`,
    start_time: "",
    start_timestamp: start,
    end_time: "",
    end_timestamp: end,
    has_archive: archive,
    now_playing: start <= now && now < end,
    timeshift_url: archive ? `http://example.test/${title}.ts` : undefined,
  });
  const epg: EPG[] = [
    programme("Past", now - 3000, now - 600, true),
    programme("Now", now - 600, now + 1200),
    programme("Later", now + 1200, now + 4800),
    programme("Far future", now + 3 * 24 * 3600, now + 3 * 24 * 3600 + 60),
  ];

  async function create(
    handlers: Record<string, unknown> = {},
    group?: { id: number; name: string },
    scope?: GuideScope,
  ) {
    calls = mockTauri({
      search: channels,
      get_epg: (args: Record<string, unknown>) =>
        (args["channel"] as Channel).id === 1 ? epg : [],
      ...handlers,
    });
    await TestBed.configureTestingModule({
      imports: [...TEST_IMPORTS, TvGuideComponent],
      providers: TEST_PROVIDERS,
    }).compileComponents();
    TestBed.inject(GuideEpgCache).entries.clear();
    TestBed.inject(MemoryService).Sources = new Map([[1, { id: 1, name: "Main" }]]);
    fixture = TestBed.createComponent(TvGuideComponent);
    component = fixture.componentInstance;
    component.group = group;
    component.scope = scope;
    element = fixture.nativeElement;
    fixture.detectChanges();
    await settle();
    fixture.detectChanges();
  }

  afterEach(() => {
    resetTauri();
    localStorage.removeItem(GUIDE_SCOPE);
  });

  const lastSearch = () => callsOf(calls, "search").pop()!.args["filters"] as Filters;
  const picker = () => element.querySelector(".guide-scope") as HTMLSelectElement;

  /// Local midnight `days` from today, in seconds.
  const midnight = (days: number) => {
    const date = new Date();
    date.setHours(0, 0, 0, 0);
    date.setDate(date.getDate() + days);
    return date.getTime() / 1000;
  };
  const scroller = () => element.querySelector(".guide-scroller") as HTMLElement;
  /// Where "now" scrolls the timeline: one slot before the now line.
  const nowScroll = () => {
    const max = scroller().scrollWidth - scroller().clientWidth;
    return Math.min(max, Math.max(0, component.nowOffset - TvGuideComponent.SLOT_WIDTH));
  };

  it("spans the whole day in 30 minute slots and opens at the now line", async () => {
    await create();
    expect(component.windowStart).toBe(midnight(0));
    // Past midnight as well, for the late programmes that cross it.
    expect(component.windowEnd).toBeGreaterThanOrEqual(
      midnight(1) + TvGuideComponent.SPILL_SECONDS,
    );
    expect(component.slots[0].timestamp).toBe(midnight(0));
    expect(component.slots[1].timestamp - component.slots[0].timestamp).toBe(
      TvGuideComponent.SLOT_SECONDS,
    );
    expect(element.querySelectorAll(".guide-slot").length).toBe(component.slots.length);
    expect(element.querySelector(".guide-now-line")).not.toBeNull();
    expect(scroller().scrollWidth).toBeGreaterThan(scroller().clientWidth);
    expect(Math.abs(scroller().scrollLeft - nowScroll())).toBeLessThanOrEqual(2);
  });

  it("opens another day at its start and goes back to now with the Now button", async () => {
    await create();
    component.request(component.rows[0]);
    await settle();
    component.shiftDay(1);
    expect(component.windowStart).toBe(midnight(1));
    expect(scroller().scrollLeft).toBe(0);
    fixture.detectChanges();
    element.querySelector<HTMLButtonElement>(".guide-now-btn")?.click();
    fixture.detectChanges();
    expect(component.dayOffset).toBe(0);
    expect(Math.abs(scroller().scrollLeft - nowScroll())).toBeLessThanOrEqual(2);
  });

  it("lists the live channels of the enabled sources, respecting the parental flag", async () => {
    await create();
    const filters = callsOf(calls, "search")[0].args["filters"] as Filters;
    expect(filters.media_types).toEqual([MediaType.livestream]);
    expect(filters.source_ids).toEqual([1]);
    expect(filters.page).toBe(1);
    expect(filters.show_locked).toBeFalse();
    expect(element.querySelectorAll(".guide-row").length).toBe(2);
  });

  it("restricts the rows to the selected group", async () => {
    await create({}, { id: 42, name: "Sports" });
    const filters = callsOf(calls, "search")[0].args["filters"] as Filters;
    expect(filters.group_id).toBe(42);
    expect(picker().selectedOptions[0].textContent).toContain("Sports");
  });

  describe("channel picker", () => {
    const lists = [{ id: 3, name: "Evening", position: 0, count: 2 }];

    it("shows the favorites it was opened from, in the library's order", async () => {
      localStorage.setItem(GUIDE_SCOPE, "all");
      const search = { search: channels, get_favorite_lists: lists };
      await create(search, undefined, "list:3");
      expect(lastSearch().view_type).toBe(ViewMode.Favorites);
      expect(lastSearch().favorite_list).toBe(3);
      expect(picker().selectedOptions[0].textContent).toContain("Evening");
      TestBed.inject(MemoryService).Sort.next([SortType.custom, false]);
      component.pickScope("favorites");
      await settle();
      expect(lastSearch().view_type).toBe(ViewMode.Favorites);
      expect(lastSearch().favorite_list).toBeUndefined();
      expect(lastSearch().sort).toBe(SortType.custom);
      expect(lastSearch().page).toBe(1);
    });

    it("lists other channels when picked and remembers it for the next time", async () => {
      await create({ get_favorite_lists: lists }, { id: 42, name: "Sports" });
      expect(Array.from(picker().options).map((o) => o.value)).toEqual([
        "all",
        "favorites",
        "list:3",
        "group",
      ]);
      let emitted: GuideScope | undefined;
      component.scopeChange.subscribe((scope) => (emitted = scope));
      picker().value = "favorites";
      picker().dispatchEvent(new Event("change"));
      await settle();
      expect(emitted).toBe("favorites");
      expect(lastSearch().view_type).toBe(ViewMode.Favorites);
      expect(lastSearch().group_id).toBeUndefined();
      resetTauri();
      await create();
      expect(component.scope).toBe("favorites");
      expect(lastSearch().view_type).toBe(ViewMode.Favorites);
      // A category it is opened with wins, and is not remembered.
      resetTauri();
      await create({}, { id: 42, name: "Sports" });
      expect(lastSearch().group_id).toBe(42);
      expect(localStorage.getItem(GUIDE_SCOPE)).toBe("favorites");
    });

    it("falls back to the favorites when the list is gone", async () => {
      localStorage.setItem(GUIDE_SCOPE, "list:9");
      await create({ get_favorite_lists: lists });
      expect(component.scope).toBe("favorites");
      expect(lastSearch().favorite_list).toBeUndefined();
    });

    it("does not mix the lists when loading the picked one fails", async () => {
      let fail = false;
      await create({
        search: () => {
          if (fail) throw "offline";
          return channels;
        },
      });
      fail = true;
      component.pickScope("favorites");
      await settle();
      expect(component.rows.length).toBe(0);
      fail = false;
      component.loadMore(true);
      await settle();
      expect(lastSearch().page).toBe(1);
      expect(component.rows.length).toBe(2);
    });
  });

  describe("guide data that got old", () => {
    it("fetches the rows on screen again after two hours, keeping them shown", async () => {
      let title = "First";
      await create({ get_epg: () => [programme(title, now - 600, now + 1200)] });
      const row = component.rows[0];
      component.request(row);
      await settle();
      row.visible = true;
      const fetched = callsOf(calls, "get_epg").length;
      component["tick"]();
      expect(callsOf(calls, "get_epg").length).toBe(fetched);

      const entry = TestBed.inject(GuideEpgCache).entries.get(1)!;
      entry.fetchedAt -= GUIDE_EPG_TTL_MS;
      title = "Second";
      component["tick"]();
      expect(row.state).toBe("done");
      expect(row.blocks[0].epg.title).toBe("First");
      await settle();
      expect(row.blocks[0].epg.title).toBe("Second");
      expect(row.refreshing).toBeFalse();
    });

    it("fetches them again when the sources or the XMLTV guides were refreshed", async () => {
      await create();
      const row = component.rows[0];
      component.request(row);
      await settle();
      row.visible = true;
      const fetched = callsOf(calls, "get_epg").filter(
        (c) => (c.args["channel"] as Channel).id === 1,
      ).length;
      TestBed.inject(NowPlayingService).init();
      await settle();
      await emit("sources-auto-refreshed", ["Main"]);
      await settle();
      expect(
        callsOf(calls, "get_epg").filter((c) => (c.args["channel"] as Channel).id === 1).length,
      ).toBe(fetched + 1);
      // Another day can still be laid out from what the row has.
      TestBed.inject(GuideEpgCache).entries.clear();
      component.shiftDay(1);
      component.goToNow();
      expect(row.blocks.length).toBe(3);
    });
  });

  it("stays on its calendar day when left open past midnight", async () => {
    const noon = new Date();
    noon.setHours(12, 0, 0, 0);
    jasmine.clock().install();
    try {
      jasmine.clock().mockDate(noon);
      calls = mockTauri();
      await TestBed.configureTestingModule({
        imports: [...TEST_IMPORTS, TvGuideComponent],
        providers: TEST_PROVIDERS,
      }).compileComponents();
      component = TestBed.createComponent(TvGuideComponent).componentInstance;
      const row = { channel: channels[0], state: "idle" as const, blocks: [] };
      component.rows = [row];
      component["computeWindow"]();
      component["applyEpg"](row, [programme("P", midnight(1) + 3600, midnight(1) + 7200)]);
      component.shiftDay(1);
      const tomorrow = component.windowStart;
      expect(component.dayTitle).toBe("GUIDE.TOMORROW");
      jasmine.clock().mockDate(new Date(noon.getTime() + 13 * 3600 * 1000));
      component["tick"]();
      expect(component.windowStart).toBe(tomorrow);
      expect(component.dayOffset).toBe(0);
      expect(component.dayTitle).toBe("GUIDE.TODAY");
      // The next midnight takes "today" along.
      jasmine.clock().mockDate(new Date(noon.getTime() + 37 * 3600 * 1000));
      component["tick"]();
      expect(component.windowStart).toBeGreaterThan(tomorrow);
      expect(component.dayOffset).toBe(0);
    } finally {
      jasmine.clock().uninstall();
    }
  });

  it("lays out the programmes of a row inside the window and caches them", async () => {
    await create();
    const row = component.rows[0];
    component.request(row);
    await settle();
    fixture.detectChanges();
    expect(row.blocks.map((b) => b.epg.title)).toEqual(["Past", "Now", "Later"]);
    expect(row.blocks.map((b) => b.state)).toEqual(["past", "now", "future"]);
    const [past, current] = row.blocks;
    expect(current.offset).toBeCloseTo(past.offset + past.width, 0);
    expect(row.blocks[1].tooltip).toContain("About Now");
    expect(TestBed.inject(GuideEpgCache).entries.get(1)?.epg.length).toBe(4);

    const second = component.rows[1];
    component.request(second);
    await settle();
    fixture.detectChanges();
    expect(second.blocks.length).toBe(0);
    expect(element.querySelectorAll(".guide-row")[1].textContent).toContain("GUIDE.NO_EPG");
  });

  it("keeps at most four EPG requests in flight", async () => {
    const many: Channel[] = Array.from({ length: 10 }, (_, i) => ({
      id: 100 + i,
      name: `C${i}`,
      media_type: MediaType.livestream,
      favorite: false,
    }));
    let inFlight = 0;
    let maxInFlight = 0;
    await create({
      search: many,
      get_epg: () => {
        inFlight++;
        maxInFlight = Math.max(maxInFlight, inFlight);
        return new Promise((resolve) =>
          setTimeout(() => {
            inFlight--;
            resolve([]);
          }, 5),
        );
      },
    });
    component.rows.forEach((row) => component.request(row));
    await new Promise((resolve) => setTimeout(resolve, 150));
    expect(maxInFlight).toBe(TvGuideComponent.MAX_IN_FLIGHT);
    // Rows the viewport observer dropped from the queue (scrolled away) are
    // fetched once they are visible again; nothing is left hanging.
    expect(component.rows.every((r) => r.state === "done" || r.state === "idle")).toBeTrue();
    expect(component.rows.some((r) => r.state === "done")).toBeTrue();
  });

  it("plays the channel for the current programme and catch-up for a past one", async () => {
    await create();
    const row = component.rows[0];
    component.request(row);
    await settle();
    const play = spyOn(TestBed.inject(PlaybackService), "play").and.resolveTo();
    await component.activate(row, row.blocks[1]);
    // The player's channel keys get the guide's rows.
    expect(play).toHaveBeenCalledOnceWith(
      row.channel,
      component.rows.map((r) => r.channel),
    );
    expect(callsOf(calls, "add_last_watched").map((c) => c.args)).toEqual([{ id: 1 }]);

    // Catch-up goes the same way (the embedded player, not a second mpv
    // window), with nothing to zap to.
    play.calls.reset();
    await component.activate(row, row.blocks[0]);
    expect(callsOf(calls, "play").length).toBe(0);
    expect(play).toHaveBeenCalledOnceWith(
      jasmine.objectContaining({ id: -1, url: "http://example.test/Past.ts", source_id: 1 }),
      [],
    );
    // Named after channel, programme and day, not passed off as the live channel.
    const name = (play.calls.mostRecent().args[0] as Channel).name ?? "";
    expect(name).toMatch(/^One · Past \(.+\)$/);
    expect(callsOf(calls, "add_last_watched").length).toBe(1);
  });

  it("marks past programmes that are in the archive", async () => {
    await create();
    component.request(component.rows[0]);
    await settle();
    fixture.detectChanges();
    const blocks = element.querySelectorAll<HTMLElement>(".guide-block");
    expect(blocks[0].classList).toContain("has-catchup");
    expect(blocks[0].querySelector(".guide-catchup-icon")).not.toBeNull();
    expect(blocks[0].title).toContain("GUIDE.CATCHUP_AVAILABLE");
    expect(blocks[1].classList).not.toContain("has-catchup");
  });

  it("records the running programme from now on through its menu", async () => {
    await create();
    const row = component.rows[0];
    component.request(row);
    await settle();
    const event = new MouseEvent("contextmenu", { cancelable: true });
    component.onBlockContextMenu(row, row.blocks[1], event);
    expect(event.defaultPrevented).toBeTrue();
    expect(component.menuIsNow()).toBeTrue();
    await component.toggleRecording();
    expect(callsOf(calls, "schedule_recording").map((c) => c.args)).toEqual([
      { channelId: 1, title: "Now", startTimestamp: now - 600, endTimestamp: now + 1200 },
    ]);
    // Past programmes have no menu.
    component.menuBlock = undefined;
    component.onBlockContextMenu(row, row.blocks[0], new MouseEvent("contextmenu"));
    expect(component.menuBlock).toBeUndefined();
  });

  it("goes a day back or ahead and back to now", async () => {
    await create();
    const row = component.rows[0];
    component.request(row);
    await settle();
    const start = component.windowStart;
    component.shiftDay(1);
    // Whole days (the clock may cross a slot boundary while the test runs).
    const near = (a: number, b: number) =>
      expect(Math.abs(a - b)).toBeLessThanOrEqual(TvGuideComponent.SLOT_SECONDS);
    near(component.windowStart, start + TvGuideComponent.DAY_SECONDS);
    expect(component.dayTitle).toBe("GUIDE.TOMORROW");
    // Laid out again from the cache: the far future programme is not in it
    // (today's late ones only when they run past midnight).
    const tomorrow = epg.filter(
      (e) => e.end_timestamp > component.windowStart && e.start_timestamp < component.windowEnd,
    );
    expect(row.blocks.map((b) => b.epg.title)).toEqual(tomorrow.map((e) => e.title));
    expect(tomorrow.map((e) => e.title)).not.toContain("Far future");
    fixture.detectChanges();
    if (tomorrow.length === 0) {
      expect(element.querySelector(".guide-row")?.textContent).toContain(
        "GUIDE.NO_PROGRAMMES_IN_WINDOW",
      );
    }
    // Only as far as the programmes reach: the far future one is 3 days
    // ahead, and nothing is older than today.
    for (let i = 0; i < 10; i++) component.shiftDay(1);
    expect(component.dayOffset).toBe(3);
    expect(component.canShiftDay(1)).toBeFalse();
    for (let i = 0; i < 10; i++) component.shiftDay(-1);
    expect(component.dayOffset).toBe(0);
    expect(component.canShiftDay(-1)).toBeFalse();
    component.shiftDay(1);
    component.goToNow();
    near(component.windowStart, start);
    expect(component.dayTitle).toBe("GUIDE.TODAY");
    expect(row.blocks.map((b) => b.epg.title)).toEqual(["Past", "Now", "Later"]);
  });

  it("tells a failed EPG request from a channel without EPG and retries it", async () => {
    let fail = true;
    await create({
      get_epg: () => {
        if (fail) throw new Error("timeout");
        return epg;
      },
    });
    const row = component.rows[0];
    component.request(row);
    await settle();
    fixture.detectChanges();
    expect(row.state).toBe("error");
    const cell = element.querySelector(".guide-row .guide-epg-failed");
    expect(cell?.textContent).toContain("GUIDE.EPG_FAILED");
    fail = false;
    cell?.querySelector<HTMLButtonElement>(".guide-retry")?.click();
    await settle();
    expect(row.state).toBe("done");
    expect(row.blocks.length).toBe(3);
  });

  it("keeps the player's list in step with the rows loaded after playing", async () => {
    const page = (offset: number): Channel[] =>
      Array.from({ length: TvGuideComponent.PAGE_SIZE }, (_, i) => ({
        id: offset + i,
        name: `C${offset + i}`,
        media_type: MediaType.livestream,
        favorite: false,
      }));
    await create({
      search: (args: Record<string, unknown>) => {
        const filters = args["filters"] as Filters;
        return filters.page === 1 ? page(100) : page(200).slice(0, 3);
      },
    });
    const memory = TestBed.inject(MemoryService);
    // Loading the guide alone does not touch what the player zaps through.
    expect(memory.PlayerChannelList).toEqual([]);
    spyOn(TestBed.inject(PlaybackService), "play").and.callThrough();
    await component.playChannel(component.rows[0].channel);
    // The rows loaded so far (the scroll sentinel may already have fetched
    // the second page in a tall browser window).
    expect(memory.PlayerChannelList.length).toBe(component.rows.length);
    component.loadMore();
    await settle();
    expect(memory.PlayerChannelList.length).toBe(TvGuideComponent.PAGE_SIZE + 3);
  });

  it("loads the next page for the player, once for calls meanwhile", async () => {
    const page = (offset: number, count: number): Channel[] =>
      Array.from({ length: count }, (_, i) => ({
        id: offset + i,
        name: `C${offset + i}`,
        media_type: MediaType.livestream,
        favorite: false,
      }));
    // The scroll sentinel must not load by itself here.
    spyOn(TvGuideComponent.prototype, "loadMore");
    await create({
      search: (args: Record<string, unknown>) =>
        (args["filters"] as Filters).page === 1 ? page(100, 36) : page(200, 3),
    });
    const memory = TestBed.inject(MemoryService);
    await component.playChannel(component.rows[0].channel);
    const more = memory.PlayerListLoadMore!;
    expect(await Promise.all([more(), more()])).toEqual([true, true]);
    expect(callsOf(calls, "search").length).toBe(2);
    expect(memory.PlayerChannelList.length).toBe(39);
    expect(await more()).toBeFalse();
    memory.PlayerChannelList = [];
    expect(await more()).toBeFalse();
    expect(callsOf(calls, "search").length).toBe(2);
  });

  describe("recordings beyond the source's streams", () => {
    async function recordLater(conflicts: unknown, answer: boolean) {
      await create({ recording_conflicts: conflicts });
      const confirm = spyOn(TestBed.inject(ConfirmService), "confirm").and.resolveTo(answer);
      const row = component.rows[0];
      component.request(row);
      await settle();
      component.menuRow = row;
      component.menuBlock = row.blocks[2];
      await component.toggleRecording();
      return confirm;
    }

    it("asks first when the source has no stream left at that time", async () => {
      const confirm = await recordLater(
        { overlapping: 2, max_streams: 2, source_name: "Main" },
        false,
      );
      expect(callsOf(calls, "recording_conflicts").map((c) => c.args)).toEqual([
        { channelId: 1, startTimestamp: now + 1200, endTimestamp: now + 4800 },
      ]);
      expect(confirm).toHaveBeenCalledOnceWith(
        jasmine.objectContaining({
          messages: ["RECORDING.CONFLICT_BODY"],
          params: { source: "Main", max: 2, count: 2 },
          // A question, not a destructive action.
          danger: false,
        }),
      );
      expect(callsOf(calls, "schedule_recording").length).toBe(0);
      confirm.and.resolveTo(true);
      await component.toggleRecording();
      expect(callsOf(calls, "schedule_recording").length).toBe(1);
    });

    it("asks when the drive has too little space", async () => {
      const gb = 1024 ** 3;
      const conflicts = { overlapping: 0, max_streams: 1, source_name: "Main" };
      const confirm = await recordLater(
        { ...conflicts, free_bytes: 2 * gb, needed_bytes: 3 * gb },
        false,
      );
      expect(confirm).toHaveBeenCalledOnceWith(
        jasmine.objectContaining({ messages: ["RECORDING.SPACE_BODY"], danger: false }),
      );
      expect(callsOf(calls, "schedule_recording").length).toBe(0);
    });

    for (const free_bytes of [10, null]) {
      it(`schedules without asking with ${free_bytes ?? "an unknown number of"} free bytes`, async () => {
        const confirm = await recordLater(
          { overlapping: 0, max_streams: 1, source_name: "Main", free_bytes, needed_bytes: 9 },
          false,
        );
        expect(confirm).not.toHaveBeenCalled();
      });
    }

    it("schedules without asking within the limit or without one", async () => {
      const confirm = await recordLater(
        { overlapping: 1, max_streams: 2, source_name: "Main" },
        false,
      );
      expect(confirm).not.toHaveBeenCalled();
      expect(callsOf(calls, "schedule_recording").length).toBe(1);
      resetTauri();
      const unlimited = await recordLater(
        { overlapping: 5, max_streams: null, source_name: "Main" },
        false,
      );
      expect(unlimited).not.toHaveBeenCalled();
      expect(callsOf(calls, "schedule_recording").length).toBe(1);
    });
  });

  it("schedules a recording of a future programme", async () => {
    await create();
    const row = component.rows[0];
    component.request(row);
    await settle();
    component.menuRow = row;
    component.menuBlock = row.blocks[2];
    await component.toggleRecording();
    expect(callsOf(calls, "schedule_recording").map((c) => c.args)).toEqual([
      {
        channelId: 1,
        title: "Later",
        startTimestamp: now + 1200,
        endTimestamp: now + 4800,
      },
    ]);
  });

  it("moves between programmes with the arrow keys", async () => {
    await create();
    const row = component.rows[0];
    component.request(row);
    component.request(component.rows[1]);
    await settle();
    fixture.detectChanges();
    const key = (k: string) =>
      component.onKeyDown(new KeyboardEvent("keydown", { key: k, cancelable: true }));
    key("ArrowRight");
    expect([component.activeRow, component.activeCol]).toEqual([0, 1]);
    key("ArrowRight");
    key("ArrowRight");
    key("ArrowRight"); // stays on the last block
    expect(component.activeCol).toBe(3);
    key("ArrowDown"); // the second row has no programmes: its channel cell
    expect([component.activeRow, component.activeCol]).toEqual([1, 0]);
    key("ArrowUp");
    key("End");
    expect([component.activeRow, component.activeCol]).toEqual([0, 3]);
    key("Home");
    expect(component.activeCol).toBe(0);
    await settle();
    fixture.detectChanges();
    expect(document.activeElement?.id).toBe(component.cellId(0, 0));
  });

  it("moves ten rows with PageDown / PageUp, up to the last row loaded", async () => {
    const many: Channel[] = Array.from({ length: 15 }, (_, i) => ({
      ...channels[0],
      id: i + 1,
      name: `Channel ${i + 1}`,
    }));
    await create({ search: many, get_epg: [] });
    const key = (k: string) =>
      component.onKeyDown(new KeyboardEvent("keydown", { key: k, cancelable: true }));
    key("PageDown");
    expect([component.activeRow, component.activeCol]).toEqual([10, 0]);
    key("PageDown");
    expect(component.activeRow).toBe(14);
    key("PageUp");
    expect(component.activeRow).toBe(4);
    key("PageUp");
    expect(component.activeRow).toBe(0);
    await settle();
    expect(document.activeElement?.id).toBe(component.cellId(0, 0));
  });

  it("loads the next page when PageDown goes past the rows loaded", async () => {
    const page: Channel[] = Array.from({ length: TvGuideComponent.PAGE_SIZE }, (_, i) => ({
      ...channels[0],
      id: i + 1,
      name: `Channel ${i + 1}`,
    }));
    await create({
      search: (args: Record<string, unknown>) =>
        (args["filters"] as Filters).page === 1 ? page : [],
      get_epg: [],
    });
    component.activeRow = TvGuideComponent.PAGE_SIZE - 5;
    component.onKeyDown(new KeyboardEvent("keydown", { key: "PageDown", cancelable: true }));
    expect(component.activeRow).toBe(TvGuideComponent.PAGE_SIZE - 1);
    await settle();
    const pages = callsOf(calls, "search").map((c) => (c.args["filters"] as Filters).page);
    expect(pages).toContain(2);
  });

  it("names channel, time and state of a programme for screen readers", async () => {
    await create();
    const translate = TestBed.inject(TranslateService);
    translate.setTranslation("en", {
      GUIDE: {
        PROGRAMME_LABEL: "{{channel}}: {{title}}, {{time}}",
        STATE_REMINDER_SET: "reminder set",
        CATCHUP_AVAILABLE: "in the archive",
      },
      EPG: { PLAYING_NOW: "on now" },
    });
    await firstValueFrom(translate.use("en"));
    TestBed.inject(MemoryService).Watched_epgs = new Set(["Later"]);
    component.request(component.rows[0]);
    await settle();
    fixture.detectChanges();
    const grid = element.querySelector('[role="grid"]');
    expect(grid).not.toBeNull();
    expect(grid?.querySelectorAll('[role="row"]').length).toBe(2);
    expect(grid?.querySelector('[role="rowheader"] .guide-channel')).not.toBeNull();
    const cells = Array.from(element.querySelectorAll('[role="gridcell"] .guide-block'));
    const labels = cells.map((c) => c.getAttribute("aria-label") ?? "");
    expect(labels.length).toBe(3);
    expect(labels[0]).toMatch(/^One: Past, .+\. in the archive$/);
    expect(labels[1]).toMatch(/^One: Now, .+\. on now$/);
    expect(labels[2]).toMatch(/^One: Later, .+\. reminder set$/);
    // The bell shows on the programme with the reminder only.
    expect(cells.map((c) => !!c.querySelector(".guide-reminder-icon"))).toEqual([
      false,
      false,
      true,
    ]);
  });

  it("shows the country prefix as a pill in badge mode", async () => {
    await create({ search: [{ ...channels[0], name: "TR: Kanal D" }] });
    const memory = TestBed.inject(MemoryService);
    const label = () => element.querySelector(".guide-channel") as HTMLElement;
    expect(label().textContent?.trim()).toBe("TR: Kanal D");
    memory.CountryPrefixMode = "badge";
    fixture.detectChanges();
    expect(label().querySelector(".guide-country")?.textContent?.trim()).toBe("TR");
    expect(label().textContent).not.toContain("TR:");
    memory.CountryPrefixMode = "hide";
    fixture.detectChanges();
    expect(label().querySelector(".guide-country")).toBeNull();
    expect(label().textContent?.trim()).toBe("Kanal D");
  });

  describe("programme search", () => {
    const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
    const debounce = TvGuideComponent.SEARCH_DEBOUNCE_MS + 30;
    const at = (daysAhead: number, hour: number) => {
      const date = new Date();
      date.setDate(date.getDate() + daysAhead);
      date.setHours(hour, 0, 0, 0);
      return Math.floor(date.getTime() / 1000);
    };
    const hit = (title: string, start: number, end: number, channel = channels[0]) =>
      ({
        channel,
        epg_id: `id-${title}`,
        title,
        description: `About ${title}`,
        start_timestamp: start,
        end_timestamp: end,
      }) as ProgrammeHit;
    const hits: ProgrammeHit[] = [
      hit("Tatort live", now - 600, now + 1200),
      hit("Tatort", at(1, 12), at(1, 13), channels[1]),
      hit("Tatort classic", at(3, 12), at(3, 13)),
    ];
    const input = () => element.querySelector(".guide-search") as HTMLInputElement;
    async function type(query: string) {
      input().value = query;
      input().dispatchEvent(new Event("input"));
      await wait(debounce);
      await settle();
      fixture.detectChanges();
    }

    it("searches after a pause and replaces the grid until Escape clears it", async () => {
      await create({ search_programmes: hits });
      await type("Tatort");
      expect(callsOf(calls, "search_programmes").map((c) => c.args)).toEqual([
        { query: "Tatort", showLocked: false },
      ]);
      const scroller = element.querySelector(".guide-scroller") as HTMLElement;
      expect(scroller.hidden).toBeTrue();
      const days = Array.from(element.querySelectorAll(".guide-day-title")).map((d) =>
        d.textContent?.trim(),
      );
      expect(days.slice(0, 2)).toEqual(["GUIDE.TODAY", "GUIDE.TOMORROW"]);
      expect(days[2]).not.toContain("GUIDE.");
      const items = element.querySelectorAll(".guide-hit");
      expect(items.length).toBe(3);
      expect(items[0].classList).toContain("is-now");
      expect(items[0].querySelector(".guide-hit-progress")).not.toBeNull();
      expect(items[1].textContent).toContain("Two");
      expect(items[1].textContent).toContain("About Tatort");

      const escape = new KeyboardEvent("keydown", { key: "Escape", cancelable: true });
      input().dispatchEvent(escape);
      fixture.detectChanges();
      // ngModel writes the emptied value to the field asynchronously.
      await settle();
      // Handled here: the home page must not navigate back as well.
      expect(escape.defaultPrevented).toBeTrue();
      expect(input().value).toBe("");
      expect(element.querySelector(".guide-results")).toBeNull();
      expect(scroller.hidden).toBeFalse();
      expect(element.querySelectorAll(".guide-row").length).toBe(2);
      expect(callsOf(calls, "search").length).toBe(1);
    });

    it("needs two characters and drops the answers to older queries", async () => {
      await create({
        search_programmes: (args: Record<string, unknown>) =>
          args["query"] === "Ta"
            ? new Promise((resolve) => setTimeout(() => resolve([hits[2]]), 600))
            : [hits[1]],
      });
      await type("T");
      expect(callsOf(calls, "search_programmes").length).toBe(0);
      expect(element.querySelector(".guide-results")).toBeNull();

      await type("Ta"); // its answer is still pending when the next query runs
      await type("Tat");
      await wait(450);
      await settle();
      fixture.detectChanges();
      expect(callsOf(calls, "search_programmes").map((c) => c.args["query"])).toEqual([
        "Ta",
        "Tat",
      ]);
      expect(component.searchResults).toEqual([hits[1]]);
      expect(element.querySelectorAll(".guide-hit").length).toBe(1);
    });

    it("watches a running hit, and reminds of and records an upcoming one", async () => {
      await create({ search_programmes: hits });
      TestBed.inject(MemoryService).trayEnabled = true;
      const play = spyOn(TestBed.inject(PlaybackService), "play").and.resolveTo();
      await type("Tatort");
      const items = element.querySelectorAll(".guide-hit");
      const buttons = (i: number) =>
        Array.from(items[i].querySelectorAll<HTMLButtonElement>(".guide-hit-actions button"));
      // A running programme: watch it, or record it from now on.
      expect(buttons(0).length).toBe(2);
      expect(buttons(0)[0].getAttribute("aria-label")).toBe("GUIDE.WATCH: Tatort live");
      expect(buttons(0)[1].getAttribute("aria-label")).toBe("GUIDE.RECORD_FROM_NOW: Tatort live");
      buttons(0)[0].click();
      await settle();
      expect(play).toHaveBeenCalledOnceWith(channels[0], jasmine.any(Array));

      const [remind, record] = buttons(1);
      expect(remind.getAttribute("aria-pressed")).toBe("false");
      remind.click();
      await settle();
      expect(callsOf(calls, "add_epg").map((c) => c.args["epg"])).toEqual([
        {
          channel_name: "Two",
          epg_id: "id-Tatort",
          start_timestamp: at(1, 12),
          title: "Tatort",
        },
      ]);
      record.click();
      await settle();
      expect(callsOf(calls, "schedule_recording").map((c) => c.args)).toEqual([
        { channelId: 2, title: "Tatort", startTimestamp: at(1, 12), endTimestamp: at(1, 13) },
      ]);
    });

    it("explains an empty result and that it needs external EPG sources", async () => {
      await create({ search_programmes: [] });
      const memory = TestBed.inject(MemoryService);
      memory.HasXmltv = false;
      await type("Nothing");
      const results = () => element.querySelector(".guide-results")?.textContent ?? "";
      expect(results()).toContain("GUIDE.SEARCH_NO_RESULTS");
      expect(results()).toContain("GUIDE.SEARCH_NEEDS_XMLTV");
      memory.HasXmltv = true;
      fixture.detectChanges();
      expect(results()).toContain("GUIDE.SEARCH_SCOPE");
      expect(results()).not.toContain("GUIDE.SEARCH_NEEDS_XMLTV");
    });

    describe("always remind / record", () => {
      const bar = () => element.querySelector(".guide-alerts");
      const addButton = (action: string) =>
        element.querySelector(`#guide-alert-${action}-add`) as HTMLButtonElement | null;
      const removeButton = (action: string) =>
        element.querySelector(`#guide-alert-${action}-remove`) as HTMLButtonElement | null;

      /// A backend that keeps the alerts added and deleted during the test.
      function alertBackend(initial: EpgAlert[] = []) {
        let alerts = [...initial];
        return {
          get_epg_alerts: () => alerts,
          add_epg_alert: (args: Record<string, unknown>) => {
            const id = alerts.length + 100;
            alerts = alerts.concat({
              id,
              query: args["query"] as string,
              action: args["action"] as EpgAlert["action"],
              created: now,
            });
            return id;
          },
          delete_epg_alert: (args: Record<string, unknown>) => {
            alerts = alerts.filter((a) => a.id !== args["id"]);
            return null;
          },
        };
      }

      it("records every match, refreshes the rows and shows the alert as active", async () => {
        await create({ search_programmes: hits, ...alertBackend() });
        TestBed.inject(MemoryService).HasXmltv = true;
        await type("Tatort");
        expect(bar()).not.toBeNull();
        const epgIdsBefore = callsOf(calls, "get_epg_ids").length;
        const scheduledBefore = callsOf(calls, "get_scheduled_recordings").length;
        addButton("record")!.click();
        await settle();
        fixture.detectChanges();
        expect(callsOf(calls, "add_epg_alert").map((c) => c.args)).toEqual([
          { query: "Tatort", action: "record" },
        ]);
        // The result rows pick up the reminders and recordings it created.
        expect(callsOf(calls, "get_scheduled_recordings").length).toBe(scheduledBefore + 1);
        expect(callsOf(calls, "get_epg_ids").length).toBe(epgIdsBefore + 1);
        expect(addButton("record")).toBeNull();
        expect(bar()!.textContent).toContain("GUIDE.ALERT_RECORD_ACTIVE");

        removeButton("record")!.click();
        await settle();
        fixture.detectChanges();
        expect(callsOf(calls, "delete_epg_alert").map((c) => c.args)).toEqual([{ id: 100 }]);
        expect(addButton("record")).not.toBeNull();
      });

      it("matches an existing alert case-insensitively", async () => {
        await create({
          search_programmes: hits,
          ...alertBackend([{ id: 5, query: "tatort", action: "remind", created: now }]),
        });
        const memory = TestBed.inject(MemoryService);
        memory.HasXmltv = true;
        memory.trayEnabled = true;
        await type("TATORT ");
        expect(addButton("remind")).toBeNull();
        expect(removeButton("remind")).not.toBeNull();
        expect(addButton("record")).not.toBeNull();
        // A different query has no alert yet.
        await type("Tatort classic");
        expect(addButton("remind")).not.toBeNull();
        expect(addButton("remind")!.disabled).toBeFalse();
      });

      it("needs the tray icon for reminders and XMLTV data for new alerts", async () => {
        await create({ search_programmes: hits, ...alertBackend() });
        const memory = TestBed.inject(MemoryService);
        memory.HasXmltv = false;
        await type("Tatort");
        expect(bar()).toBeNull();
        memory.HasXmltv = true;
        memory.trayEnabled = false;
        fixture.detectChanges();
        expect(addButton("remind")!.disabled).toBeTrue();
        expect(bar()!.textContent).toContain("GUIDE.ALERT_NEEDS_TRAY");
        await component.addAlert("remind");
        expect(callsOf(calls, "add_epg_alert").length).toBe(0);
      });
    });
  });
});
