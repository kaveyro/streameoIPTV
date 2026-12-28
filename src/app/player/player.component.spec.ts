import {
  ComponentFixture,
  TestBed,
  discardPeriodicTasks,
  fakeAsync,
  flush,
  flushMicrotasks,
  tick,
} from "@angular/core/testing";
import { emit } from "@tauri-apps/api/event";
import { TranslateService } from "@ngx-translate/core";

import { PlayerComponent, playbackErrorKey, sameChannel } from "./player.component";
import { MemoryService } from "../memory.service";
import { ErrorService } from "../error.service";
import { Channel } from "../models/channel";
import { MediaType } from "../models/mediaType";
import {
  IpcCall,
  TEST_IMPORTS,
  TEST_PROVIDERS,
  callsOf,
  mockTauri,
  resetTauri,
  settle,
} from "../../testing/test-helpers";

describe("PlayerComponent", () => {
  let component: PlayerComponent;
  let fixture: ComponentFixture<PlayerComponent>;
  let calls: IpcCall[];
  let memory: MemoryService;

  const live = (id: number, name: string): Channel => ({
    id,
    name,
    url: `http://example.test/${id}.ts`,
    media_type: MediaType.livestream,
    favorite: false,
    source_id: 1,
  });
  const channels = [live(1, "One"), live(2, "Two"), live(3, "Three")];

  beforeEach(async () => {
    calls = mockTauri();
    await TestBed.configureTestingModule({
      declarations: [PlayerComponent],
      imports: TEST_IMPORTS,
      providers: TEST_PROVIDERS,
    }).compileComponents();
    memory = TestBed.inject(MemoryService);
    memory.PlayerChannelList = channels;
    // The fallback to other feeds would look up alternatives first.
    memory.AutoFallback = false;
    fixture = TestBed.createComponent(PlayerComponent);
    component = fixture.componentInstance;
    fixture.detectChanges();
  });

  afterEach(() => resetTauri());

  async function openFirst() {
    await component.open(channels[0]);
    await settle();
    fixture.detectChanges();
    // mpv started the file and shows it.
    component.onPlayerStatus("connecting");
    component.onPlayerStatus("playing");
  }

  /** A channel that never shows a picture: nothing to reconnect. */
  async function openDead() {
    await component.open(channels[0]);
    await settle();
    fixture.detectChanges();
    component.onPlayerStatus("connecting");
  }

  const plays = () => callsOf(calls, "player_play").map((c) => (c.args["channel"] as Channel).id);
  const osdTexts = () => callsOf(calls, "player_osd").map((c) => c.args["message"] as string);
  const statusTexts = () => callsOf(calls, "player_status").map((c) => c.args["text"]);

  it("explains known mpv errors and leaves unknown ones as they are", () => {
    expect(playbackErrorKey("loading failed")).toBe("PLAYER.ERR_LOADING");
    expect(playbackErrorKey("unrecognized file format")).toBe("PLAYER.ERR_FORMAT");
    expect(playbackErrorKey("no audio or video data played")).toBe("PLAYER.ERR_NO_DATA");
    expect(playbackErrorKey("audio output initialization failed")).toBe("PLAYER.ERR_AUDIO_OUTPUT");
    expect(playbackErrorKey("video output initialization failed")).toBe("PLAYER.ERR_VIDEO_OUTPUT");
    expect(playbackErrorKey("not supported")).toBe("PLAYER.ERR_UNSUPPORTED");
    expect(playbackErrorKey("HTTP error 403 Forbidden")).toBe("PLAYER.ERR_NETWORK");
    expect(playbackErrorKey("something odd")).toBeUndefined();
  });

  it("tells pseudo channels apart by their URL", () => {
    const a: Channel = { id: -1, url: "http://example.test/a", name: "A" };
    const b: Channel = { id: -1, url: "http://example.test/b", name: "B" };
    expect(sameChannel(a, { ...a })).toBeTrue();
    expect(sameChannel(a, b)).toBeFalse();
    expect(sameChannel(channels[0], { ...channels[0], url: "other" })).toBeTrue();
  });

  it("keeps an error over the video, with the explained text and what to do", async () => {
    await openDead();
    const toast = spyOn(TestBed.inject(ErrorService), "handleError");
    component.onPlayerError("loading failed");
    expect(statusTexts()).toEqual([
      "TOAST.PLAYER_ERROR: PLAYER.ERR_LOADING\nPLAYER.ERROR_RETRY_HINT",
    ]);
    // Not also as a passing message, and no toast hidden behind the video.
    expect(osdTexts().some((t) => t.startsWith("TOAST.PLAYER_ERROR"))).toBeFalse();
    expect(toast).not.toHaveBeenCalled();
    // A second report of it: the error stays, without "Connecting…".
    component.onPlayerStatus("connecting");
    component.onPlayerError("loading failed");
    await new Promise((resolve) => setTimeout(resolve, PlayerComponent.CONNECTING_STATUS_MS + 50));
    expect(statusTexts().length).toBe(1);
    // It plays after all: the error goes.
    component.onPlayerStatus("playing");
    expect(statusTexts()).toEqual([jasmine.any(String), null]);
  });

  it("offers the previous channel in the error when there is one", async () => {
    await openFirst();
    await component.switch(channels[1]);
    component.onPlayerStatus("connecting");
    component.onPlayerError("something odd");
    expect(statusTexts()).toContain(
      "TOAST.PLAYER_ERROR: something odd\nPLAYER.ERROR_RETRY_HINT · PLAYER.ERROR_LAST_HINT",
    );
  });

  it("retries the failed channel on Enter, from mpv and from the page", async () => {
    await openFirst();
    // Nothing failed: Enter does nothing.
    component.handlePlayerKey("commit");
    await settle();
    expect(plays()).toEqual([1]);
    await component.switch(channels[1]);
    component.onPlayerStatus("connecting");
    component.onPlayerError("loading failed");
    component.handlePlayerKey("commit");
    await settle();
    expect(plays()).toEqual([1, 2, 2]);
    // The retry removed the error.
    expect(statusTexts()[statusTexts().length - 1]).toBeNull();
    component.onPlayerStatus("connecting");
    component.onPlayerError("loading failed");
    document.body.dispatchEvent(
      new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }),
    );
    await settle();
    expect(plays()).toEqual([1, 2, 2, 2]);
  });

  describe("status text", () => {
    beforeEach(async () => {
      await openFirst();
      jasmine.clock().install();
    });

    afterEach(() => jasmine.clock().uninstall());

    it("shows 'connecting' only when opening takes a while, and removes it", () => {
      component.onPlayerStatus("connecting");
      jasmine.clock().tick(PlayerComponent.CONNECTING_STATUS_MS - 1);
      expect(statusTexts()).toEqual([]);
      jasmine.clock().tick(2);
      expect(statusTexts()).toEqual(["PLAYER.CONNECTING"]);
      component.onPlayerStatus("playing");
      expect(statusTexts()).toEqual(["PLAYER.CONNECTING", null]);
    });

    it("never shows 'buffering' for a short stall", () => {
      component.onPlayerStatus("buffering");
      jasmine.clock().tick(PlayerComponent.BUFFERING_STATUS_MS - 100);
      component.onPlayerStatus("playing");
      jasmine.clock().tick(PlayerComponent.BUFFERING_STATUS_MS);
      expect(statusTexts()).toEqual([]);
    });

    it("replaces the status with 'reconnecting' when the stream breaks off", () => {
      component.onPlayerStatus("buffering");
      jasmine.clock().tick(PlayerComponent.BUFFERING_STATUS_MS + 1);
      expect(statusTexts()).toEqual(["PLAYER.BUFFERING"]);
      component.onPlayerError("loading failed");
      expect(statusTexts()).toEqual(["PLAYER.BUFFERING", "PLAYER.RECONNECTING"]);
    });

    it("replaces the status with the error when the stream never played", async () => {
      jasmine.clock().uninstall();
      await component.switch(channels[1]);
      jasmine.clock().install();
      component.onPlayerStatus("connecting");
      jasmine.clock().tick(PlayerComponent.CONNECTING_STATUS_MS + 1);
      component.onPlayerError("loading failed");
      expect(statusTexts()).toEqual([
        "PLAYER.CONNECTING",
        "TOAST.PLAYER_ERROR: PLAYER.ERR_LOADING\nPLAYER.ERROR_RETRY_HINT · PLAYER.ERROR_LAST_HINT",
      ]);
    });
  });

  it("takes a typed channel number on mpv's Enter key", async () => {
    await openFirst();
    component.handlePlayerKey("commit");
    await settle();
    expect(plays()).toEqual([1]);
    component.handlePlayerKey("digit-3");
    component.handlePlayerKey("commit");
    await settle();
    // Highlighted at once, opened once the keys rest.
    expect(component.current?.id).toBe(3);
    expect(component.zapDigits).toBe("");
    await new Promise((resolve) => setTimeout(resolve, PlayerComponent.ZAP_DEBOUNCE_MS + 50));
    expect(plays()).toEqual([1, 3]);
  });

  it("ignores an error of the stream being replaced", async () => {
    await openFirst();
    const switching = component.switch(channels[1]);
    // The old stream's error arrives while the new play is on its way.
    component.onPlayerError("loading failed");
    await switching;
    component.onPlayerStatus("connecting");
    component.onPlayerStatus("playing");
    await new Promise((resolve) => setTimeout(resolve, PlayerComponent.STALE_ERROR_GRACE_MS + 50));
    expect(statusTexts().some((t) => String(t).startsWith("TOAST.PLAYER_ERROR"))).toBeFalse();
    // Not marked as failed: picking it again does not restart it.
    await component.switch(channels[1]);
    expect(plays()).toEqual([1, 2]);
  });

  it("counts an error without a new file start after a grace time", async () => {
    await openFirst();
    await component.switch(channels[1]);
    jasmine.clock().install();
    try {
      // A rejected loadfile: no file start follows.
      component.onPlayerError("loading failed");
      jasmine.clock().tick(PlayerComponent.STALE_ERROR_GRACE_MS - 1);
      expect(statusTexts()).toEqual([]);
      jasmine.clock().tick(2);
      expect(statusTexts()).toEqual([
        "TOAST.PLAYER_ERROR: PLAYER.ERR_LOADING\nPLAYER.ERROR_RETRY_HINT · PLAYER.ERROR_LAST_HINT",
      ]);
    } finally {
      jasmine.clock().uninstall();
    }
    // Failed: picking it again retries.
    await component.switch(channels[1]);
    expect(plays()).toEqual([1, 2, 2]);
  });

  it("moves from the filter field into the results instead of zapping", async () => {
    await openFirst();
    const element = fixture.nativeElement as HTMLElement;
    const input = element.querySelector<HTMLInputElement>(".player-list-search");
    expect(input).not.toBeNull();
    input?.focus();
    input?.dispatchEvent(
      new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }),
    );
    await settle();
    expect(plays()).toEqual([1]);
    expect(document.activeElement?.classList.contains("player-list-item")).toBeTrue();
  });

  it("rebuilds mpv after playback when a spawn setting changed meanwhile", async () => {
    await openFirst();
    memory.PlayerRebuildPending = true;
    await component.back();
    expect(memory.PlayerRebuildPending).toBeFalse();
    expect(callsOf(calls, "player_destroy").length).toBe(1);
    await component.open(channels[1]);
    await settle();
    expect(callsOf(calls, "player_init").length).toBe(2);
  });

  /** Opens the player inside fakeAsync (mocked IPC answers are microtasks). */
  function openFirstSync() {
    component.open(channels[0]);
    flushMicrotasks();
    tick();
    fixture.detectChanges();
    component.onPlayerStatus("connecting");
    component.onPlayerStatus("playing");
  }

  /** mpv starts the stream of the latest switch and shows pictures. */
  function streamStarts() {
    component.onPlayerStatus("connecting");
    component.onPlayerStatus("playing");
  }

  const history = () => callsOf(calls, "add_last_watched").map((c) => c.args["id"]);

  it("keeps catch-up and recordings out of the history", fakeAsync(() => {
    openFirstSync();
    component.switch({ id: -1, url: "http://example.test/archive", name: "Past" });
    flushMicrotasks();
    streamStarts();
    tick(PlayerComponent.HISTORY_DELAY_MS + 10);
    component.switch(channels[2]);
    flushMicrotasks();
    streamStarts();
    tick(PlayerComponent.HISTORY_DELAY_MS + 10);
    expect(history()).toEqual([3]);
    discardPeriodicTasks();
  }));

  it("writes the history only once a channel played a few seconds", fakeAsync(() => {
    openFirstSync();
    component.switch(channels[1]);
    flushMicrotasks();
    // Not before it shows pictures.
    tick(PlayerComponent.HISTORY_DELAY_MS + 10);
    expect(history()).toEqual([]);
    streamStarts();
    tick(PlayerComponent.HISTORY_DELAY_MS - 100);
    // Left before: never counted.
    component.switch(channels[2]);
    flushMicrotasks();
    tick(200);
    expect(history()).toEqual([]);
    streamStarts();
    tick(PlayerComponent.HISTORY_DELAY_MS + 10);
    expect(history()).toEqual([3]);
    discardPeriodicTasks();
  }));

  describe("zapping", () => {
    const many = [1, 2, 3, 4, 5, 6].map((id) => live(id, `Ch ${id}`));
    const banners = () =>
      callsOf(calls, "player_osd_banner").map((c) => (c.args["banner"] as { title: string }).title);

    it("opens one stream for quick steps, highlighting each at once", fakeAsync(() => {
      memory.PlayerChannelList = many;
      openFirstSync();
      component.next();
      component.handlePlayerKey("next");
      tick(100);
      component.next();
      // The highlight and the banner follow every step.
      expect(component.current?.id).toBe(4);
      expect(banners().slice(-3)).toEqual(["Ch 2", "Ch 3", "Ch 4"]);
      flushMicrotasks();
      expect(plays()).toEqual([1]);
      tick(PlayerComponent.ZAP_DEBOUNCE_MS - 50);
      expect(plays()).toEqual([1]);
      tick(60);
      flushMicrotasks();
      expect(plays()).toEqual([1, 4]);
      // The steps in between are no "last channel".
      expect(component.previous?.id).toBe(1);
      flush();
      discardPeriodicTasks();
    }));

    it("opens nothing when the steps lead back to the channel on screen", fakeAsync(() => {
      memory.PlayerChannelList = many;
      openFirstSync();
      component.next();
      component.prev();
      tick(PlayerComponent.ZAP_DEBOUNCE_MS + 50);
      flushMicrotasks();
      expect(plays()).toEqual([1]);
      expect(component.current?.id).toBe(1);
      flush();
      discardPeriodicTasks();
    }));

    it("plays a pick from the list at once, also the one zapped to", fakeAsync(() => {
      memory.PlayerChannelList = many;
      openFirstSync();
      component.next();
      component.switch(many[1]);
      flushMicrotasks();
      expect(plays()).toEqual([1, 2]);
      tick(PlayerComponent.ZAP_DEBOUNCE_MS + 50);
      flushMicrotasks();
      expect(plays()).toEqual([1, 2]);
      flush();
      discardPeriodicTasks();
    }));
  });

  /** Lets the mocked backend answer. */
  const answers = () => flushMicrotasks();

  /** Ends the player and the timers a test left running. */
  function close() {
    component.back();
    flush();
    discardPeriodicTasks();
  }

  describe("reconnect", () => {
    const fail = () => {
      component.onPlayerStatus("connecting");
      component.onPlayerError("loading failed");
      answers();
    };
    const lastStatus = () => statusTexts()[statusTexts().length - 1];

    /** Starts over with a backend that answers `handlers`. */
    async function withBackend(handlers: Record<string, unknown>) {
      resetTauri();
      calls = mockTauri(handlers);
      await TestBed.configureTestingModule({
        declarations: [PlayerComponent],
        imports: TEST_IMPORTS,
        providers: TEST_PROVIDERS,
      }).compileComponents();
      memory = TestBed.inject(MemoryService);
      memory.PlayerChannelList = channels;
      fixture = TestBed.createComponent(PlayerComponent);
      component = fixture.componentInstance;
      fixture.detectChanges();
    }

    it("tries the channel again with growing pauses", fakeAsync(() => {
      openFirstSync();
      component.onPlayerError("loading failed");
      // Reported twice: still one reconnect.
      component.onPlayerError("loading failed");
      answers();
      expect(lastStatus()).toBe("PLAYER.RECONNECTING");
      let expected = [1];
      for (const seconds of [2, 5, 10, 30, 30]) {
        tick(seconds * 1000 - 1);
        expect(plays()).toEqual(expected);
        tick(1);
        answers();
        expected = [...expected, 1];
        expect(plays()).toEqual(expected);
        fail();
      }
      expect(lastStatus()).toBe("PLAYER.RECONNECTING");
      close();
    }));

    it("ends once the channel plays steadily, and starts over later", fakeAsync(() => {
      openFirstSync();
      fail();
      tick(2000);
      answers();
      streamStarts();
      expect(lastStatus()).toBeNull();
      expect(component["currentFailed"]).toBeFalse();
      // Broken off again soon: the next, longer pause.
      tick(5000);
      fail();
      tick(4999);
      expect(plays()).toEqual([1, 1]);
      tick(1);
      answers();
      expect(plays()).toEqual([1, 1, 1]);
      streamStarts();
      tick(20000);
      fail();
      tick(2000);
      answers();
      expect(plays()).toEqual([1, 1, 1, 1]);
      close();
    }));

    it("shows the error in the end", fakeAsync(() => {
      openFirstSync();
      fail();
      for (let i = 0; i < 40 && component["reconnect"]; i++) {
        tick(30000);
        answers();
        fail();
      }
      expect(component["reconnect"]).toBeUndefined();
      expect(lastStatus()).toBe("TOAST.PLAYER_ERROR: PLAYER.ERR_LOADING\nPLAYER.ERROR_RETRY_HINT");
      const count = plays().length;
      expect(count).toBeGreaterThan(15);
      tick(120000);
      expect(plays().length).toBe(count);
      close();
    }));

    it("tries at once on Enter, a click on the channel and when back online", fakeAsync(() => {
      openFirstSync();
      fail();
      component.handlePlayerKey("commit");
      answers();
      expect(plays()).toEqual([1, 1]);
      fail();
      component.switch(channels[0]);
      answers();
      expect(plays()).toEqual([1, 1, 1]);
      fail();
      window.dispatchEvent(new Event("online"));
      answers();
      expect(plays()).toEqual([1, 1, 1, 1]);
      // No earlier timer fires on top.
      tick(60000);
      expect(plays().length).toBe(4);
      close();
    }));

    it("stops when another channel is picked, the player closes or is destroyed", fakeAsync(() => {
      openFirstSync();
      fail();
      component.switch(channels[1]);
      answers();
      tick(60000);
      expect(plays()).toEqual([1, 2]);
      streamStarts();
      fail();
      component.back();
      answers();
      tick(60000);
      expect(plays()).toEqual([1, 2]);
      openFirstSync();
      fail();
      fixture.destroy();
      tick(60000);
      expect(plays()).toEqual([1, 2, 1]);
      flush();
      discardPeriodicTasks();
    }));

    it("works in the mini player as well", fakeAsync(() => {
      openFirstSync();
      component.minimize();
      tick();
      fail();
      tick(2000);
      answers();
      expect(plays()).toEqual([1, 1]);
      expect(component.mini).toBeTrue();
      close();
    }));

    it("does not take the connection back from a recording", fakeAsync(() => {
      openFirstSync();
      component["yieldSource"] = 1;
      fail();
      tick(60000);
      expect(plays()).toEqual([1]);
      expect(String(lastStatus())).toContain("TOAST.PLAYER_ERROR");
      close();
    }));

    it("goes through the other feeds after two attempts, then back", async () => {
      const other = { ...live(7, "One SD"), source_id: 2 };
      await withBackend({ get_alternative_streams: [other] });
      memory.Sources.set(2, { id: 2, name: "Backup" } as never);
      fakeAsync(() => {
        openFirstSync();
        fail();
        tick(2000);
        answers();
        fail();
        tick(5000);
        answers();
        expect(plays()).toEqual([1, 1, 1]);
        fail();
        expect(plays()).toEqual([1, 1, 1, 7]);
        // Not in the list: the channel chosen stays highlighted.
        expect(component.current?.id).toBe(7);
        expect(component.highlightId).toBe(1);
        fail();
        expect(plays()).toEqual([1, 1, 1, 7, 1]);
        expect(component.current?.id).toBe(1);
        expect(component.previous).toBeUndefined();
        fail();
        tick(29999);
        expect(plays().length).toBe(5);
        tick(1);
        answers();
        expect(plays()).toEqual([1, 1, 1, 7, 1, 1]);
        close();
      })();
    });

    it("names the source of a feed from another one", async () => {
      const other = { ...live(7, "One SD"), source_id: 2 };
      await withBackend({ get_alternative_streams: [other] });
      memory.Sources.set(2, { id: 2, name: "Backup" } as never);
      const translate = spyOn(TestBed.inject(TranslateService), "instant").and.callThrough();
      await openDead();
      component.onPlayerError("loading failed");
      await settle();
      expect(plays()).toEqual([1, 7]);
      expect(translate).toHaveBeenCalledWith("PLAYER.FALLBACK_SWITCHING", {
        name: "One SD (Backup)",
      });
    });

    it("counts a play the backend refuses as a failed attempt", async () => {
      let refuse = false;
      await withBackend({
        player_play: () => (refuse ? Promise.reject("no pipe") : null),
      });
      memory.AutoFallback = false;
      fakeAsync(() => {
        const toast = spyOn(TestBed.inject(ErrorService), "handleError");
        openFirstSync();
        refuse = true;
        fail();
        tick(2000);
        answers();
        refuse = false;
        const before = plays().length;
        tick(5000);
        answers();
        expect(plays().length).toBe(before + 1);
        expect(toast).not.toHaveBeenCalled();
        close();
      })();
    });
  });

  describe("player crash", () => {
    const crash = () => {
      component["onPlayerCrashed"]();
      answers();
    };

    it("resumes the channel once, then tells the user", fakeAsync(() => {
      const info = spyOn(TestBed.inject(ErrorService), "info");
      openFirstSync();
      crash();
      expect(callsOf(calls, "player_init").length).toBe(2);
      expect(plays()).toEqual([1, 1]);
      expect(info).not.toHaveBeenCalled();
      streamStarts();
      tick(10000);
      crash();
      expect(plays()).toEqual([1, 1]);
      expect(info).toHaveBeenCalledOnceWith("TOAST.PLAYER_CRASHED");
      // Picking it again is not "already playing".
      component.switch(channels[0]);
      answers();
      expect(plays()).toEqual([1, 1, 1]);
      streamStarts();
      tick(PlayerComponent.CRASH_WINDOW_MS);
      crash();
      expect(plays()).toEqual([1, 1, 1, 1]);
      close();
    }));

    it("brings the mini player's window back", fakeAsync(() => {
      openFirstSync();
      component.minimize();
      tick();
      const before = callsOf(calls, "player_set_popout").length;
      crash();
      expect(component.mini).toBeTrue();
      expect(plays()).toEqual([1, 1]);
      expect(callsOf(calls, "player_set_popout")[before].args["popout"]).toBeTrue();
      close();
    }));
  });

  describe("place in the list", () => {
    const zapped = () => {
      tick(PlayerComponent.ZAP_DEBOUNCE_MS + 10);
      answers();
    };

    it("goes on from the chosen channel while something not listed plays", fakeAsync(() => {
      openFirstSync();
      component.switch(channels[1]);
      answers();
      component.switch(live(50, "Not listed"));
      answers();
      tick();
      fixture.detectChanges();
      const active = (fixture.nativeElement as HTMLElement).querySelectorAll(
        ".player-list-item.active",
      );
      expect(Array.from(active).map((a) => a.textContent)).toEqual([
        jasmine.stringContaining("Two"),
      ]);
      component.next();
      zapped();
      expect(plays()).toEqual([1, 2, 50, 3]);
      component.switch(live(51, "Not listed"));
      answers();
      component.prev();
      zapped();
      expect(plays()).toEqual([1, 2, 50, 3, 51, 2]);
      close();
    }));

    it("goes on from the old place when the channel left the list", fakeAsync(() => {
      openFirstSync();
      component.switch(channels[1]);
      answers();
      memory.PlayerChannelList = [channels[0], channels[2]];
      component.next();
      expect(component.current?.id).toBe(3);
      close();
    }));

    it("loads the next page at the end and wraps only when it is complete", fakeAsync(() => {
      const pages = [[live(4, "Four")]];
      memory.PlayerListLoadMore = async () => {
        const page = pages.shift();
        if (!page) return false;
        memory.PlayerChannelList = [...memory.PlayerChannelList, ...page];
        return true;
      };
      openFirstSync();
      component.switch(channels[2]);
      answers();
      component.next();
      // Not queued up while the page loads.
      component.next();
      answers();
      zapped();
      expect(component.current?.id).toBe(4);
      component.next();
      answers();
      zapped();
      expect(component.current?.id).toBe(1);
      expect(plays()).toEqual([1, 3, 4, 1]);
      close();
    }));

    it("searches further pages for the filter, within limits", fakeAsync(() => {
      let loads = 0;
      openFirstSync();
      memory.PlayerListLoadMore = async () => {
        loads++;
        const extra = loads % 5 === 0 ? live(100 + loads, "Match") : live(100 + loads, "Other");
        memory.PlayerChannelList = [...memory.PlayerChannelList, extra];
        return true;
      };
      component.filterText = "match";
      component.onFilterChange();
      flush();
      expect(loads).toBe(PlayerComponent.FILTER_MAX_PAGES);
      expect(component.visibleChannels.length).toBeGreaterThan(0);
      component.filterText = "";
      component.onFilterChange();
      flush();
      expect(loads).toBe(PlayerComponent.FILTER_MAX_PAGES);
      memory.PlayerListLoadMore = undefined;
      close();
    }));
  });

  describe("next episode", () => {
    const episode = (id: number): Channel => ({
      ...live(id, `Episode ${id}`),
      media_type: MediaType.movie,
    });

    it("follows mpv to the next episode without playing it", fakeAsync(() => {
      const episodes = [episode(11), episode(12), episode(13)];
      memory.PlayerChannelList = episodes;
      component.open(episodes[0]);
      answers();
      tick();
      fixture.detectChanges();
      streamStarts();
      component["onEpisode"](episodes[1]);
      streamStarts();
      expect(component.current?.id).toBe(12);
      expect(component.highlightId).toBe(12);
      expect(component.previous).toBeUndefined();
      const banners = callsOf(calls, "player_osd_banner");
      expect(banners[banners.length - 1].args["banner"]).toEqual({ title: "Episode 12" });
      tick(PlayerComponent.HISTORY_DELAY_MS + 10);
      expect(history()).toEqual([12]);
      component.restart();
      answers();
      expect(callsOf(calls, "clear_watch_progress").map((c) => c.args["url"])).toEqual([
        episodes[1].url,
      ]);
      expect(plays()).toEqual([11]);
      component.next();
      tick(PlayerComponent.ZAP_DEBOUNCE_MS + 10);
      answers();
      expect(plays()).toEqual([11, 13]);
      // Late news about the series left behind.
      component.switch(channels[0]);
      component["onEpisode"](episodes[2]);
      answers();
      expect(component.current?.id).toBe(1);
      close();
    }));
  });

  describe("sleep timer", () => {
    const minute = 60 * 1000;

    it("steps through its durations and off again", fakeAsync(() => {
      openFirstSync();
      const shown: (number | undefined)[] = [];
      for (let i = 0; i < 6; i++) {
        component.handlePlayerKey("sleep");
        shown.push(component.sleep.minutes);
      }
      expect(shown).toEqual([15, 30, 60, 90, undefined, 15]);
      expect(osdTexts()).toContain("PLAYER.SLEEP_SET");
      expect(osdTexts()).toContain("PLAYER.SLEEP_OFF");
      close();
      expect(component.sleep.minutes).toBeUndefined();
    }));

    it("survives a channel change, warns, and closes the player", fakeAsync(() => {
      openFirstSync();
      component.pressSleep();
      tick(5 * minute);
      component.switch(channels[1]);
      answers();
      expect(component.sleep.minutes).toBe(10);
      fixture.detectChanges();
      const label = (fixture.nativeElement as HTMLElement).querySelector(".psleep");
      expect(label?.textContent).toContain("10");
      tick(9 * minute - 1);
      expect(osdTexts()).not.toContain("PLAYER.SLEEP_SOON");
      tick(1);
      expect(osdTexts()).toContain("PLAYER.SLEEP_SOON");
      expect(component.active).toBeTrue();
      tick(minute);
      answers();
      expect(component.active).toBeFalse();
      expect(callsOf(calls, "player_stop").length).toBe(1);
      flush();
      discardPeriodicTasks();
    }));

    it("is extended in its last minute", fakeAsync(() => {
      openFirstSync();
      component.pressSleep();
      tick(14.5 * minute);
      component.pressSleep();
      tick(15 * minute);
      expect(component.active).toBeTrue();
      expect(component.sleep.minutes).toBe(1);
      tick(0.5 * minute);
      answers();
      expect(component.active).toBeFalse();
      flush();
      discardPeriodicTasks();
    }));
  });

  describe("keys in the WebView", () => {
    const press = (key: string, init: KeyboardEventInit = {}) => {
      const event = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...init });
      document.body.dispatchEvent(event);
      return event;
    };
    const commands = () => callsOf(calls, "player_command").map((c) => c.args["command"]);

    it("zaps once for a held key", async () => {
      await openFirst();
      const held = press("PageDown", { repeat: true });
      expect(held.defaultPrevented).toBeTrue();
      expect(component.current?.id).toBe(1);
      press("ArrowDown", { repeat: true });
      expect(component.current?.id).toBe(1);
      press("PageDown");
      expect(component.current?.id).toBe(2);
    });

    it("seeks a minute with Up/Down in a movie instead of zapping", async () => {
      memory.PlayerChannelList = [];
      const movie: Channel = { ...live(9, "Film"), media_type: MediaType.movie };
      await component.open(movie);
      await settle();
      press("ArrowUp");
      press("ArrowDown", { repeat: true });
      expect(commands()).toEqual(["seek_forward", "seek_back"]);
      expect(component.current?.id).toBe(9);
      await settle();
      expect(plays()).toEqual([9]);
    });

    it("rewinds live TV and offers the way back to live", async () => {
      await openFirst();
      const back = () =>
        (fixture.nativeElement as HTMLElement).querySelector<HTMLElement>(".pbtn-live");
      expect(back()).toBeNull();
      press("ArrowLeft");
      press("ArrowLeft", { repeat: true });
      press("ArrowLeft");
      press("ArrowRight");
      expect(commands()).toEqual(["live_back", "live_back", "live_forward"]);
      // The backend knows how far it could go, also for the keys mpv takes.
      await emit("player-live-behind", 30);
      fixture.detectChanges();
      back()?.click();
      await emit("player-live-behind", 0);
      fixture.detectChanges();
      expect(back()).toBeNull();
      press("End");
      expect(commands().slice(3)).toEqual(["live_edge", "live_edge"]);
      // The caret's own keys in the filter field.
      const input = (fixture.nativeElement as HTMLElement).querySelector(".player-list-search");
      input?.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowLeft", bubbles: true }));
      input?.dispatchEvent(new KeyboardEvent("keydown", { key: "t", bubbles: true }));
      expect(commands().length).toBe(5);
      expect(component.sleep.minutes).toBeUndefined();
      press("t");
      expect(component.sleep.minutes).toBe(15);
    });

    it("leaves the live keys alone in a movie", async () => {
      memory.PlayerChannelList = [];
      await component.open({ ...live(9, "Film"), media_type: MediaType.movie });
      await settle();
      expect(press("ArrowLeft").defaultPrevented).toBeFalse();
      expect(commands()).toEqual([]);
    });

    it("changes the volume with + and -", async () => {
      await openFirst();
      press("+");
      press("-", { code: "NumpadSubtract" });
      press("+", { repeat: true });
      expect(commands()).toEqual(["volume_up", "volume_down", "volume_up"]);
      // Typed into the filter field, not taken as volume.
      const input = (fixture.nativeElement as HTMLElement).querySelector<HTMLInputElement>(
        ".player-list-search",
      );
      input?.dispatchEvent(new KeyboardEvent("keydown", { key: "-", bubbles: true }));
      expect(commands().length).toBe(3);
    });
  });

  describe("side list numbers", () => {
    const numbered = (id: number, name: string, number: number, source_id = 1): Channel => ({
      ...live(id, name),
      number,
      source_id,
    });
    const names = () =>
      Array.from((fixture.nativeElement as HTMLElement).querySelectorAll(".player-list-item")).map(
        (item) => item.querySelector(".pli-num")?.textContent?.trim(),
      );

    it("shows the places of an unnumbered list and finds them with the filter", async () => {
      await openFirst();
      fixture.detectChanges();
      expect(names()).toEqual(["1", "2", "3"]);
      component.filterText = "2";
      expect(component.visibleChannels.map((c) => c.id)).toEqual([2]);
      component.filterText = "thr";
      expect(component.visibleChannels.map((c) => c.id)).toEqual([3]);
    });

    it("shows provider numbers and prefers the current source for a typed one", async () => {
      const list = [
        numbered(1, "One", 1, 1),
        numbered(2, "Two", 2, 1),
        numbered(12, "Twelve", 12, 1),
        numbered(21, "Other one", 1, 2),
        numbered(22, "Other two", 2, 2),
      ];
      memory.PlayerChannelList = list;
      await component.open(list[3]);
      await settle();
      fixture.detectChanges();
      expect(names()).toEqual(["1", "2", "12", "1", "2"]);
      component.filterText = "1";
      expect(component.visibleChannels.map((c) => c.id)).toEqual([1, 12, 21]);
      component.filterText = "";
      component.handlePlayerKey("digit-2");
      component.handlePlayerKey("commit");
      await settle();
      expect(component.current?.id).toBe(22);
    });
  });

  it("brings the live list back after catch-up", async () => {
    await openFirst();
    await component.switch(channels[1]);
    // Catch-up comes with an empty list (nothing to zap to).
    memory.PlayerChannelList = [];
    await component.open({
      id: -1,
      url: "http://example.test/archive",
      name: "Two · Past (Sat 3 Oct, 20:00)",
      media_type: MediaType.movie,
    });
    await settle();
    expect(component.channels).toEqual([]);
    component.handlePlayerKey("last");
    await settle();
    expect(component.current?.id).toBe(2);
    expect(component.channels).toBe(channels);
  });

  it("listens to the backend's episode, crash and sleep key events", async () => {
    await settle();
    await openFirst();
    memory.PlayerChannelList = [];
    await component.open({ ...live(11, "Episode 11"), media_type: MediaType.movie });
    await settle();
    await emit("player-episode", { ...live(12, "Episode 12"), media_type: MediaType.movie });
    await settle();
    expect(component.current?.id).toBe(12);
    await emit("player-key", "sleep");
    await settle();
    expect(component.sleep.minutes).toBe(15);
    await emit("player-crashed");
    await settle();
    expect(plays()).toEqual([1, 11, 12]);
  });

  it("warns over the video when a recording needs the connection", async () => {
    await settle();
    await openFirst();
    await emit("recording-source-busy", { title: "Match" });
    await settle();
    expect(osdTexts()).toContain("PLAYER.RECORDING_SOURCE_BUSY");
  });
});
