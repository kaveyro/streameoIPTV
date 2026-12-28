import { NO_ERRORS_SCHEMA } from "@angular/core";
import { ComponentFixture, TestBed } from "@angular/core/testing";

import { HomeComponent } from "./home.component";
import { ChannelTileComponent } from "../channel-tile/channel-tile.component";
import { SortButtonComponent } from "./sort-button/sort-button.component";
import { FavoriteListChipsComponent } from "../favorite-lists/favorite-list-chips/favorite-list-chips.component";
import { TvGuideComponent } from "../tv-guide/tv-guide.component";
import { RecordingsComponent } from "../recordings/recordings.component";
import { MemoryService } from "../memory.service";
import { ParentalService } from "../parental.service";
import { Filters } from "../models/filters";
import { MediaType } from "../models/mediaType";
import { SourceType } from "../models/sourceType";
import { ViewMode } from "../models/viewMode";
import { NodeType } from "../models/nodeType";
import { SortType } from "../models/sortType";
import { Channel } from "../models/channel";
import { CdkDragDrop } from "@angular/cdk/drag-drop";
import { FavoriteListsService } from "../favorite-lists/favorite-lists.service";
import { FocusArea } from "../models/focusArea";
import { Router } from "@angular/router";
import { ConfirmService } from "../confirm.service";
import { BulkActionType } from "../models/bulkActionType";
import { LIBRARY_SORT } from "../models/localStorage";
import { WatchProgressService } from "../watch-progress.service";
import { PlaybackService } from "../playback.service";
import {
  IpcCall,
  TEST_IMPORTS,
  TEST_PROVIDERS,
  callsOf,
  mockTauri,
  resetTauri,
  settle,
} from "../../testing/test-helpers";

describe("HomeComponent", () => {
  let component: HomeComponent;
  let fixture: ComponentFixture<HomeComponent>;
  let element: HTMLElement;
  let calls: IpcCall[];

  const source = { id: 1, name: "Main", source_type: SourceType.M3ULink, enabled: true };

  /// Whether the end of the list is near the viewport. Tiles are not rendered
  /// in these shallow tests, so the real measurement would always say yes and
  /// load page after page: by default it says no.
  let nearEnd: (home: HomeComponent) => boolean;

  beforeEach(() => (nearEnd = () => false));

  async function create(handlers: Record<string, unknown> = {}) {
    // A second create() in the same spec keeps the spy.
    if (!jasmine.isSpy(HomeComponent.prototype.sentinelNearViewport)) {
      spyOn(HomeComponent.prototype, "sentinelNearViewport").and.callFake(function (
        this: HomeComponent,
      ) {
        return nearEnd(this);
      });
    }
    calls = mockTauri({ get_sources: [source], ...handlers });
    await TestBed.configureTestingModule({
      imports: [...TEST_IMPORTS, HomeComponent],
      providers: TEST_PROVIDERS,
    })
      // Shallow: tiles, sort button, guide and recordings have their own specs.
      .overrideComponent(HomeComponent, {
        remove: {
          imports: [
            ChannelTileComponent,
            SortButtonComponent,
            FavoriteListChipsComponent,
            TvGuideComponent,
            RecordingsComponent,
          ],
        },
        add: { schemas: [NO_ERRORS_SCHEMA] },
      })
      .compileComponents();
    fixture = TestBed.createComponent(HomeComponent);
    component = fixture.componentInstance;
    element = fixture.nativeElement;
    fixture.detectChanges();
    await settle();
    fixture.detectChanges();
  }

  /// The guide and recordings panels are @defer blocks: their content
  /// renders once the (lazy) dependencies have loaded.
  async function renderDeferred() {
    fixture.detectChanges();
    await fixture.whenStable();
    fixture.detectChanges();
  }

  function lastSearch(): Filters {
    const searches = callsOf(calls, "search");
    return searches[searches.length - 1].args["filters"] as Filters;
  }

  afterEach(() => {
    resetTauri();
    sessionStorage.removeItem("favoriteListSelected");
    localStorage.removeItem(LIBRARY_SORT);
  });

  const live = (id: number): Channel => ({
    id,
    name: `Channel ${id}`,
    media_type: MediaType.livestream,
    source_id: 1,
    favorite: false,
  });

  /// A backend with `total` channels in pages of 36 (HomeComponent.PAGE_SIZE);
  /// ids in `gone` are no longer listed (removed from the history, hidden).
  function pagedBackend(total: number, gone = new Set<number>()) {
    const all = Array.from({ length: total }, (_, i) => live(i + 1));
    return (args: Record<string, unknown>) => {
      const page = (args["filters"] as Filters).page;
      return all.filter((c) => !gone.has(c.id!)).slice((page - 1) * 36, page * 36);
    };
  }

  function grid(): HTMLElement {
    return component.tileGrid!.nativeElement;
  }

  describe("automatic loading", () => {
    it("loads further pages while the list does not fill the window", async () => {
      // No scrollbar, so no scroll event: the sentinel check alone loads on.
      nearEnd = (home) => home.channels.length < 72;
      await create({ search: pagedBackend(200) });
      await settle(10);
      expect(callsOf(calls, "search").map((c) => (c.args["filters"] as Filters).page)).toEqual([
        1, 2,
      ]);
      expect(component.channels.length).toBe(72);
      expect(element.querySelector(".scroll-sentinel")).not.toBeNull();
    });

    it("stops at the last page and after a failed page", async () => {
      nearEnd = () => true;
      let fail = false;
      await create({
        search: (args: Record<string, unknown>) => {
          if (fail) throw "offline";
          return pagedBackend(50)(args);
        },
      });
      await settle(10);
      expect(component.channels.length).toBe(50);
      expect(component.reachedMax).toBeTrue();
      expect(callsOf(calls, "search").length).toBe(2);

      fail = true;
      component.reachedMax = false;
      await component.loadMore();
      await settle(10);
      // One failed attempt; the "Load more" button is the way to retry.
      expect(callsOf(calls, "search").length).toBe(3);
      expect(component.loadMoreFailed).toBeTrue();
    });

    it("moves on to the next page with ArrowDown on the last row", async () => {
      await create({ search: pagedBackend(100) });
      component.focusArea = FocusArea.Tiles;
      component.focus = 35;
      await component.nav("ArrowDown");
      expect(component.channels.length).toBe(72);
      expect(component.focus).toBeGreaterThan(35);
      expect(component.focusArea).toBe(FocusArea.Tiles);
    });
  });

  describe("changes in place", () => {
    it("drops a tile removed from the history without reloading the first page", async () => {
      const gone = new Set<number>();
      await create({ search: pagedBackend(100, gone) });
      await component.switchMode(ViewMode.History);
      const searches = callsOf(calls, "search").length;
      gone.add(2);
      TestBed.inject(MemoryService).RemoveTile.next({ channel: live(2) });
      fixture.detectChanges();
      expect(callsOf(calls, "search").length).toBe(searches);
      expect(component.gridLoading).toBeFalse();
      expect(component.channels.length).toBe(35);
      expect(component.channels.some((c) => c.id === 2)).toBeFalse();

      // The backend's pages moved up by one: the next page is the same one
      // again, so channel 37 is not skipped.
      await component.loadMore(true);
      expect(lastSearch().page).toBe(1);
      expect(component.channels.length).toBe(36);
      expect(component.channels[35].id).toBe(37);
      await component.loadMore(true);
      expect(lastSearch().page).toBe(2);
      expect(component.channels[36].id).toBe(38);
    });

    it("keeps an unfavorited tile where the favorites are not listed", async () => {
      await create({ search: pagedBackend(3) });
      TestBed.inject(MemoryService).RemoveTile.next({ channel: live(2), unfavorited: true });
      expect(component.channels.length).toBe(3);
      await component.switchMode(ViewMode.Favorites);
      TestBed.inject(MemoryService).RemoveTile.next({ channel: live(2), unfavorited: true });
      expect(component.channels.map((c) => c.id)).toEqual([1, 3]);
    });

    it("refreshes in place: no skeletons, all loaded pages, same scroll position", async () => {
      await create({ search: pagedBackend(100) });
      await component.loadMore(true);
      const searches = callsOf(calls, "search").length;
      const scroll = spyOn(window, "scrollTo");
      TestBed.inject(MemoryService).Refresh.next(false);
      fixture.detectChanges();
      expect(component.gridLoading).toBeFalse();
      expect(element.querySelector(".skeleton")).toBeNull();
      expect(component.channels.length).toBe(72);
      await settle();
      const pages = callsOf(calls, "search")
        .slice(searches)
        .map((c) => (c.args["filters"] as Filters).page);
      expect(pages).toEqual([1, 2]);
      expect(component.channels.length).toBe(72);
      expect(component.filters?.page).toBe(2);
      expect(scroll.calls.mostRecent().args[0] as unknown).toEqual({
        top: window.scrollY,
        behavior: "instant",
      });
    });
  });

  describe("typing a search", () => {
    function type(value: string) {
      const input = element.querySelector("#search") as HTMLInputElement;
      input.value = value;
      input.dispatchEvent(new Event("input"));
      input.dispatchEvent(new KeyboardEvent("keyup", { key: value.slice(-1) }));
      fixture.detectChanges();
    }

    it("keeps the old results dimmed with a spinner until the new ones are in", async () => {
      await create({ search: pagedBackend(3) });
      type("news");
      expect(component.searchPending).toBeTrue();
      expect(grid().classList).toContain("stale");
      expect(grid().getAttribute("aria-busy")).toBe("true");
      expect(element.querySelector(".skeleton")).toBeNull();
      expect(element.querySelector(".search-spinner")).not.toBeNull();
      expect(component.channels.length).toBe(3);

      await new Promise((resolve) => setTimeout(resolve, 350));
      await settle();
      fixture.detectChanges();
      expect(lastSearch().query).toBe("news");
      expect(component.searchPending).toBeFalse();
      expect(grid().classList).not.toContain("stale");
      expect(element.querySelector(".search-spinner")).toBeNull();
    });

    it("names the category or series it searches in", async () => {
      await create();
      const input = element.querySelector("#search") as HTMLInputElement;
      expect(input.placeholder).toBe("HOME.SEARCH_PLACEHOLDER");
      await component.switchMode(ViewMode.Categories);
      TestBed.inject(MemoryService).SetNode.next({ id: 9, name: "Kids", type: NodeType.Category });
      await settle();
      fixture.detectChanges();
      expect(input.placeholder).toBe("HOME.SEARCH_IN");
      expect(component.searchScope()).toBe("Kids");
    });

    it("searches right away on Enter and moves to the first result", async () => {
      await create({ search: pagedBackend(3) });
      const input = element.querySelector("#search") as HTMLInputElement;
      input.value = "news";
      input.dispatchEvent(new Event("input"));
      input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
      await settle();
      expect(lastSearch().query).toBe("news");
      expect(component.focusArea).toBe(FocusArea.Tiles);
      expect(component.focus).toBe(0);
    });
  });

  describe("the active nav item", () => {
    it("goes back to the top of the view and drops the query", async () => {
      await create();
      await component.switchMode(ViewMode.Categories);
      TestBed.inject(MemoryService).SetNode.next({ id: 9, name: "Kids", type: NodeType.Category });
      await settle();
      component.filters!.query = "news";
      fixture.detectChanges();
      (element.querySelector("#viewMode-1") as HTMLButtonElement).click();
      await settle();
      expect(component.nodeStack.hasNodes()).toBeFalse();
      expect(lastSearch().group_id).toBeUndefined();
      expect(lastSearch().query).toBe("");
      expect(lastSearch().view_type).toBe(ViewMode.Categories);
    });

    it("does nothing at the top of the view", async () => {
      await create();
      const searches = callsOf(calls, "search").length;
      (element.querySelector("#viewMode-0") as HTMLButtonElement).click();
      await settle();
      expect(callsOf(calls, "search").length).toBe(searches);
    });
  });

  describe("arrow keys", () => {
    function focus(selector: string) {
      (element.querySelector(selector) as HTMLElement).focus();
    }

    it("move along the vertical sidebar and ArrowRight enters the content", async () => {
      await create({ search: pagedBackend(3) });
      component.narrow = false;
      focus("#viewMode-0");
      await component.nav("ArrowDown");
      expect(document.activeElement?.id).toBe("viewMode-1");
      await component.nav("ArrowUp");
      expect(document.activeElement?.id).toBe("viewMode-0");
      await component.nav("ArrowRight");
      expect(component.focusArea).toBe(FocusArea.Tiles);
      expect(component.focus).toBe(0);
    });

    it("enter the filter row from the sidebar when there are no tiles", async () => {
      await create();
      component.narrow = false;
      focus("#viewMode-0");
      await component.nav("ArrowRight");
      expect(document.activeElement?.id).toBe("filter-0");
    });

    it("go from the first tile row up to the filters, not to the last nav item", async () => {
      await create({ search: pagedBackend(3) });
      component.focusArea = FocusArea.Tiles;
      component.focus = 0;
      await component.nav("ArrowUp");
      expect(document.activeElement?.id).toBe("filter-0");
      // From the pills up to the search box, and from there to the active view.
      await component.nav("ArrowUp");
      expect(document.activeElement?.id).toBe("search");
      await component.nav("ArrowUp");
      expect(document.activeElement?.id).toBe("viewMode-0");
    });

    it("go from the search box down to the first tile", async () => {
      await create({ search: pagedBackend(3) });
      focus("#search");
      await component.nav("ArrowDown");
      expect(component.focusArea).toBe(FocusArea.Tiles);
      expect(component.focus).toBe(0);
    });

    it("use Left/Right in the narrow top bar and ArrowDown into the content", async () => {
      await create({ search: pagedBackend(3) });
      component.narrow = true;
      focus("#viewMode-0");
      await component.nav("ArrowRight");
      expect(document.activeElement?.id).toBe("viewMode-1");
      await component.nav("ArrowDown");
      expect(component.focusArea).toBe(FocusArea.Tiles);
    });
  });

  describe("empty states", () => {
    it("says when all sources are disabled and links to the settings", async () => {
      await create({ get_sources: [{ ...source, enabled: false }] });
      expect(component.allSourcesDisabled).toBeTrue();
      expect(callsOf(calls, "search").length).toBe(0);
      const empty = element.querySelector(".empty-state") as HTMLElement;
      expect(empty.textContent).toContain("EMPTY.ALL_SOURCES_DISABLED");
      expect(element.textContent).not.toContain("EMPTY.NO_CHANNELS_FOUND");
      (empty.querySelector("button") as HTMLButtonElement).click();
      await settle();
      expect(TestBed.inject(Router).url).toBe("/settings");
    });

    it("lists the active filters and clears them", async () => {
      await create({
        get_countries: [
          { code: "TR", count: 2 },
          { code: "DE", count: 1 },
        ],
      });
      component.setCountry("TR");
      component.chkLiveStream = false;
      component.updateMediaTypes(MediaType.livestream);
      await settle();
      fixture.detectChanges();
      const empty = element.querySelector(".empty-state") as HTMLElement;
      expect(empty.textContent).toContain("EMPTY.NO_MATCH_FILTERS");
      expect(empty.textContent).toContain("EMPTY.ACTIVE_FILTERS");
      expect(component.activeFilters()).toEqual([
        "HOME.PILL.MOVIES_VODS_SERIES",
        "EMPTY.FILTER_COUNTRY",
      ]);

      (empty.querySelector(".clear-filters-btn") as HTMLButtonElement).click();
      await settle();
      expect(component.chkLiveStream).toBeTrue();
      expect(lastSearch().media_types).toEqual([
        MediaType.livestream,
        MediaType.movie,
        MediaType.serie,
      ]);
      expect(lastSearch().country).toBeUndefined();
      expect(component.activeFilters()).toEqual([]);
    });
  });

  describe("sort", () => {
    it("remembers the chosen sort over the settings' default", async () => {
      await create({ get_settings: { default_sort: SortType.number } });
      expect(lastSearch().sort).toBe(SortType.number);
      TestBed.inject(MemoryService).Sort.next([SortType.alphabeticalDescending, true]);
      await settle();
      expect(localStorage.getItem(LIBRARY_SORT)).toBe(
        `${SortType.alphabeticalDescending}|${SortType.number}`,
      );

      resetTauri();
      await create({ get_settings: { default_sort: SortType.number } });
      expect(lastSearch().sort).toBe(SortType.alphabeticalDescending);
      expect(TestBed.inject(MemoryService).Sort.getValue()[0]).toBe(
        SortType.alphabeticalDescending,
      );
    });

    it("follows a default sort changed in the settings again", async () => {
      localStorage.setItem(LIBRARY_SORT, `${SortType.alphabeticalDescending}|${SortType.number}`);
      await create({ get_settings: { default_sort: SortType.provider } });
      expect(lastSearch().sort).toBe(SortType.provider);
    });

    it("ignores a stored value that is no sort", async () => {
      localStorage.setItem(LIBRARY_SORT, "banana");
      await create({ get_settings: { default_sort: SortType.number } });
      expect(lastSearch().sort).toBe(SortType.number);
    });
  });

  describe("hidden view", () => {
    it("lists the hidden items without sort or country filter", async () => {
      await create({
        get_countries: [
          { code: "TR", count: 2 },
          { code: "DE", count: 1 },
        ],
      });
      component.setCountry("TR");
      await settle();
      (element.querySelector("#viewMode-7") as HTMLButtonElement).click();
      await settle();
      fixture.detectChanges();
      expect(lastSearch().view_type).toBe(ViewMode.Hidden);
      expect(lastSearch().country).toBeUndefined();
      expect(element.querySelector("#viewMode-7")?.getAttribute("aria-current")).toBe("page");
      expect(element.querySelector("h1")?.textContent?.trim()).toBe("HOME.NAV.HIDDEN");
      expect(element.querySelector("app-sort-button")).toBeNull();
      expect(element.querySelector("select.country-select")).toBeNull();
      expect(element.querySelector(".empty-state")?.textContent).toContain("EMPTY.NOTHING_HIDDEN");
    });
  });

  describe("multi-selection", () => {
    it("shows an action bar for the selection and hides it in one go", async () => {
      await create({ search: pagedBackend(3), hide_channel: null });
      component.toggleSelection(component.channels[0]);
      component.toggleSelection(component.channels[2]);
      fixture.detectChanges();
      const bar = element.querySelector(".selection-bar") as HTMLElement;
      expect(bar.getAttribute("role")).toBe("toolbar");
      expect(bar.textContent).toContain("HOME.SELECTION.COUNT");
      expect(component.isSelected(component.channels[0])).toBeTrue();
      expect(component.isSelected(component.channels[1])).toBeFalse();
      const searches = callsOf(calls, "search").length;

      (bar.querySelector(".selection-hide") as HTMLButtonElement).click();
      await settle();
      fixture.detectChanges();
      expect(callsOf(calls, "hide_channel").map((c) => c.args)).toEqual([
        { id: 1, hidden: true },
        { id: 3, hidden: true },
      ]);
      expect(component.selection.size).toBe(0);
      expect(element.querySelector(".selection-bar")).toBeNull();
      // One reload, in place.
      expect(callsOf(calls, "search").length).toBe(searches + 1);
      expect(component.gridLoading).toBeFalse();
    });

    it("selects the range from the last selected tile with Shift", async () => {
      await create({ search: pagedBackend(8) });
      const select = (index: number, range = false) =>
        component.toggleSelection(component.channels[index], range);
      const selected = () => [...component.selection.values()].map((c) => c.id).sort();
      // Nothing selected yet: just this one.
      select(1, true);
      expect(selected()).toEqual([2]);
      select(4, true);
      expect(selected()).toEqual([2, 3, 4, 5]);
      // The tile clicked last is where the next range starts, also upwards.
      select(7);
      select(6, true);
      expect(selected()).toEqual([2, 3, 4, 5, 7, 8]);
      select(6);
      expect(selected()).toEqual([2, 3, 4, 5, 8]);
    });

    it("favorites the selection", async () => {
      await create({ search: pagedBackend(3), favorite_channel: null });
      component.toggleSelection(component.channels[1]);
      fixture.detectChanges();
      (element.querySelector(".selection-favorite") as HTMLButtonElement).click();
      await settle();
      expect(callsOf(calls, "favorite_channel").map((c) => c.args)).toEqual([{ channelId: 2 }]);
    });

    it("clears the selection on Escape instead of going back", async () => {
      await create({ search: pagedBackend(3) });
      const back = spyOn(component, "goBackHotkey");
      component.toggleSelection(component.channels[0]);
      const escape = new KeyboardEvent("keydown", { key: "Escape", cancelable: true });
      document.dispatchEvent(escape);
      expect(component.selection.size).toBe(0);
      expect(escape.defaultPrevented).toBeTrue();
      expect(back).not.toHaveBeenCalled();
    });

    it("acts on all results of a search after confirming the count", async () => {
      await create({ search: pagedBackend(3), bulk_update: null });
      const confirm = spyOn(TestBed.inject(ConfirmService), "confirm").and.resolveTo(true);
      component.filters!.query = "news";
      fixture.detectChanges();
      expect(component.resultActionsVisible()).toBeTrue();
      await component.applyToAllResults(BulkActionType.Hide);
      expect(confirm.calls.mostRecent().args[0].params).toEqual({ count: "3", query: "news" });
      const bulk = callsOf(calls, "bulk_update");
      expect(bulk.length).toBe(1);
      expect(bulk[0].args["action"]).toBe(BulkActionType.Hide);
      expect((bulk[0].args["filters"] as Filters).query).toBe("news");
    });
  });

  describe("history toolbar", () => {
    it("clears the history only after confirming", async () => {
      await create({ search: pagedBackend(3), clear_history: null });
      await component.switchMode(ViewMode.History);
      fixture.detectChanges();
      const button = element.querySelector(".clear-history-btn") as HTMLButtonElement;
      expect(button.getAttribute("aria-label")).toBe("HOME.CLEAR_HISTORY");
      const confirm = spyOn(TestBed.inject(ConfirmService), "confirm").and.resolveTo(false);
      button.click();
      await settle();
      expect(confirm).toHaveBeenCalled();
      expect(callsOf(calls, "clear_history").length).toBe(0);

      confirm.and.resolveTo(true);
      const searches = callsOf(calls, "search").length;
      button.click();
      await settle();
      expect(callsOf(calls, "clear_history").length).toBe(1);
      expect(callsOf(calls, "search").length).toBe(searches + 1);
    });

    it("is not offered outside the history", async () => {
      await create({ search: pagedBackend(3) });
      expect(element.querySelector(".clear-history-btn")).toBeNull();
    });
  });

  it("should create and load the library", async () => {
    await create();
    expect(component).toBeTruthy();
    expect(callsOf(calls, "search").length).toBe(1);
  });

  it("sends the session's parental flag with every search", async () => {
    await create();
    expect(lastSearch().show_locked).toBeFalse();
    TestBed.inject(MemoryService).ShowLocked = true;
    await component.reload();
    expect(lastSearch().show_locked).toBeTrue();
  });

  it("shows the lock button only when a PIN exists", async () => {
    await create({ has_parental_pin: true });
    const lock = element.querySelector('button[aria-label="PARENTAL.SHOW_LOCKED"]');
    expect(lock).not.toBeNull();
    const toggle = spyOn(TestBed.inject(ParentalService), "toggleShowLocked").and.resolveTo(true);
    (lock as HTMLButtonElement).click();
    await settle();
    expect(toggle).toHaveBeenCalled();
    expect(callsOf(calls, "search").length).toBe(2);
  });

  it("has no lock button without a PIN", async () => {
    await create({ has_parental_pin: false });
    expect(element.querySelector('button[aria-label="PARENTAL.SHOW_LOCKED"]')).toBeNull();
  });

  it("'continue watching' is the history of started movies and episodes", async () => {
    await create();
    await component.switchMode(ViewMode.History, true);
    expect(lastSearch().view_type).toBe(ViewMode.History);
    expect(lastSearch().continue_watching).toBeTrue();
    expect(component.isContinueWatching()).toBeTrue();
    expect(component.isMode(ViewMode.History)).toBeFalse();
    expect(component.filtersVisible()).toBeFalse();
    fixture.detectChanges();
    expect(element.querySelector("#viewMode-4")?.classList).toContain("active");

    // The plain history keeps all media types.
    await component.switchMode(ViewMode.History);
    expect(lastSearch().continue_watching).toBeUndefined();
    expect(lastSearch().media_types).toEqual([
      MediaType.livestream,
      MediaType.movie,
      MediaType.serie,
    ]);
    expect(component.isMode(ViewMode.History)).toBeTrue();
  });

  it("the media shortcuts do not change 'continue watching'", async () => {
    await create();
    await component.switchMode(ViewMode.History, true);
    const searches = callsOf(calls, "search").length;
    component.updateMediaTypes(MediaType.livestream);
    expect(callsOf(calls, "search").length).toBe(searches);
    expect(component.filters?.media_types.length).toBe(3);
  });

  describe("an item finished in 'continue watching'", () => {
    const item = (id: number): Channel => ({
      id,
      name: `Item ${id}`,
      media_type: MediaType.movie,
      source_id: 1,
      url: `http://host/${id}.mkv`,
    });
    let items: Channel[];
    const progress = (id: number, position: number | null, finished: boolean) =>
      TestBed.inject(WatchProgressService).changed.next({
        source_id: 1,
        url: `http://host/${id}.mkv`,
        position,
        finished,
      });

    beforeEach(async () => {
      items = [item(1), item(2), item(3)];
      await create({ search: () => items });
      await component.switchMode(ViewMode.History, true);
    });

    it("leaves the list, an earlier episode may take its place", async () => {
      progress(2, 60, false);
      expect(component.channels.length).toBe(3);
      items = [item(1), item(7), item(3)];
      progress(2, null, true);
      expect(component.channels.map((c) => c.id)).toEqual([1, 3]);
      expect(component.gridLoading).toBeFalse();
      await settle();
      expect(component.channels.map((c) => c.id)).toEqual([1, 7, 3]);
    });

    it("stays in the plain history", async () => {
      await component.switchMode(ViewMode.History);
      const searches = callsOf(calls, "search").length;
      progress(2, null, true);
      expect(component.channels.length).toBe(3);
      expect(callsOf(calls, "search").length).toBe(searches);
    });

    it("leaves the player's list too, without a tile taking the focus behind it", async () => {
      const memory = TestBed.inject(MemoryService);
      memory.PlayerChannelList = memory.LibraryChannelList;
      memory.PlayerVisible = true;
      const focus = spyOn(document, "getElementById").and.callThrough();
      items = [item(1), item(3)];
      progress(2, null, true);
      await settle();
      expect(memory.PlayerChannelList.map((c) => c.id)).toEqual([1, 3]);
      expect(focus).not.toHaveBeenCalled();
    });
  });

  describe("more channels for the player", () => {
    it("loads the next page of its list while the player covers the grid", async () => {
      await create({ search: pagedBackend(80) });
      const memory = TestBed.inject(MemoryService);
      memory.PlayerChannelList = memory.LibraryChannelList;
      memory.PlayerVisible = true;
      const more = memory.LibraryListLoadMore!;
      expect(await Promise.all([more(), more()])).toEqual([true, true]);
      expect(callsOf(calls, "search").length).toBe(2);
      expect(memory.PlayerChannelList.length).toBe(72);
      expect(await memory.PlayerListLoadMore!()).toBeTrue();
      expect(memory.PlayerChannelList.length).toBe(80);
      expect(await memory.PlayerListLoadMore!()).toBeFalse();
      expect(callsOf(calls, "search").length).toBe(3);
    });

    it("skips a page without anything to play", async () => {
      const series = Array.from({ length: 36 }, (_, i) => ({
        ...live(100 + i),
        media_type: MediaType.serie,
      }));
      await create({
        search: (args: Record<string, unknown>) =>
          [Array.from({ length: 36 }, (_, i) => live(i + 1)), series, [live(200)]][
            (args["filters"] as Filters).page - 1
          ],
      });
      const memory = TestBed.inject(MemoryService);
      memory.PlayerChannelList = memory.LibraryChannelList;
      expect(await memory.LibraryListLoadMore!()).toBeTrue();
      expect(memory.PlayerChannelList.length).toBe(37);
    });

    it("has nothing for a list that is not the library's, or when a page fails", async () => {
      let fail = false;
      await create({
        search: (args: Record<string, unknown>) => {
          if (fail) throw "offline";
          return pagedBackend(80)(args);
        },
      });
      const memory = TestBed.inject(MemoryService);
      await TestBed.inject(PlaybackService).play(live(1), []);
      expect(await memory.LibraryListLoadMore!()).toBeFalse();
      expect(callsOf(calls, "search").length).toBe(1);
      memory.PlayerChannelList = memory.LibraryChannelList;
      fail = true;
      expect(await memory.LibraryListLoadMore!()).toBeFalse();
      fail = false;
      expect(await memory.LibraryListLoadMore!()).toBeTrue();
    });
  });

  describe("back from the guide or the recordings", () => {
    const press = (key: string) => {
      const event = new KeyboardEvent("keydown", { key, cancelable: true, bubbles: true });
      document.dispatchEvent(event);
      return event;
    };

    it("returns to the library as it was, not a level up in it", async () => {
      await create({ search: pagedBackend(100) });
      await component.switchMode(ViewMode.Categories);
      TestBed.inject(MemoryService).SetNode.next({ id: 9, name: "Kids", type: NodeType.Category });
      await settle();
      component.filters!.query = "a";
      await component.loadMore(true);
      component.toggleSelection(component.channels[0]);
      const channels = component.channels.length;
      component.showPanel("recordings");
      component["libraryScrollY"] = 420;
      const scroll = spyOn(window, "scrollTo");
      expect(press("Escape").defaultPrevented).toBeTrue();
      expect(component.panel).toBe("library");
      expect(component.channels.length).toBe(channels);
      expect(component.gridLoading).toBeFalse();
      await settle();
      expect(scroll.calls.first().args[0] as unknown).toEqual({ top: 420, behavior: "instant" });
      expect(component.nodeStack.get()?.name).toBe("Kids");
      expect(component.selection.size).toBe(1);
      expect(lastSearch().group_id).toBe(9);
      expect(lastSearch().query).toBe("a");
      expect(component.channels.length).toBe(channels);
    });

    it("leaves a key the panel handled alone", async () => {
      await create();
      component.showPanel("guide");
      const event = new KeyboardEvent("keydown", { key: "Escape", cancelable: true });
      event.preventDefault();
      document.dispatchEvent(event);
      expect(component.panel).toBe("guide");
    });

    it("focuses the guide's own search with Ctrl+F", async () => {
      await create();
      const input = document.createElement("input");
      input.id = "guide-search";
      document.body.appendChild(input);
      component.showPanel("guide");
      component.focusSearch();
      expect(document.activeElement).toBe(input);
      input.blur();
      component.showPanel("recordings");
      component.focusSearch();
      expect(component.searchFocused()).toBeFalse();
      input.remove();
    });

    it("keeps the loaded pages when the sources are refreshed meanwhile", async () => {
      await create({ search: pagedBackend(100) });
      await component.loadMore(true);
      component.showPanel("recordings");
      TestBed.inject(MemoryService).Refresh.next(false);
      await settle();
      expect(component.channels.length).toBe(72);
    });
  });

  it("opens the guide with the channels of the favorites or the list shown", async () => {
    await create({ get_favorite_lists: [{ id: 3, name: "Evening", position: 0, count: 1 }] });
    component.showPanel("guide");
    expect(component.guideScope).toBeUndefined();
    await component.switchMode(ViewMode.Favorites);
    component.showPanel("guide");
    expect(component.guideScope).toBe("favorites");
    await component.switchMode(ViewMode.Favorites);
    await component.selectFavoriteList(3);
    component.showPanel("guide");
    expect(component.guideScope).toBe("list:3");
  });

  describe("back from the settings", () => {
    let handlers: Record<string, unknown>;
    let exists: boolean;

    beforeEach(async () => {
      exists = true;
      handlers = {
        get_settings: { default_view: ViewMode.All },
        search: (args: Record<string, unknown>) => (exists ? pagedBackend(100)(args) : []),
      };
      await create(handlers);
      await component.switchMode(ViewMode.Categories);
      TestBed.inject(MemoryService).SetNode.next({ id: 9, name: "Kids", type: NodeType.Category });
      await settle();
    });

    /// The home page goes away for the settings and comes back.
    async function comeBack(changed: Record<string, unknown> = {}) {
      fixture.destroy();
      calls = mockTauri({ get_sources: [source], ...handlers, ...changed });
      fixture = TestBed.createComponent(HomeComponent);
      component = fixture.componentInstance;
      element = fixture.nativeElement;
      fixture.detectChanges();
      await settle(15);
      fixture.detectChanges();
    }

    it("puts level, search, media types, pages and position back with new rows", async () => {
      component.chkMovie = false;
      component.updateMediaTypes(MediaType.movie);
      component.filters!.query = "a";
      await component.load();
      await component.loadMore(true);
      component["libraryScrollY"] = 700;
      const scroll = spyOn(window, "scrollTo");
      await comeBack();
      expect(component.nodeStack.get()?.name).toBe("Kids");
      expect(element.querySelector("nav.crumbs")).not.toBeNull();
      expect((element.querySelector("#search") as HTMLInputElement).value).toBe("a");
      expect(component.chkMovie).toBeFalse();
      expect(lastSearch().view_type).toBe(ViewMode.Categories);
      expect(lastSearch().group_id).toBe(9);
      expect(lastSearch().query).toBe("a");
      expect(lastSearch().media_types).toEqual([MediaType.livestream, MediaType.serie]);
      expect(lastSearch().page).toBe(2);
      expect(component.channels.length).toBe(72);
      expect(scroll.calls.mostRecent().args[0] as unknown).toEqual({
        top: 700,
        behavior: "instant",
      });
    });

    it("shows the default view when the category is gone", async () => {
      exists = false;
      await comeBack();
      expect(component.nodeStack.hasNodes()).toBeFalse();
      expect(lastSearch().view_type).toBe(ViewMode.All);
      expect(lastSearch().group_id).toBeUndefined();
      expect(component.gridLoading).toBeFalse();
    });

    it("shows a default view changed in the settings", async () => {
      await comeBack({ get_settings: { default_view: ViewMode.Favorites } });
      expect(component.nodeStack.hasNodes()).toBeFalse();
      expect(lastSearch().view_type).toBe(ViewMode.Favorites);
    });

    it("searches the sources enabled now", async () => {
      await comeBack({ get_sources: [source, { ...source, id: 2 }] });
      expect(lastSearch().group_id).toBe(9);
      expect(lastSearch().source_ids).toEqual([1, 2]);
    });

    it("loads the episodes of an open series again, unless its source is gone", async () => {
      const serie = { ...live(4), media_type: MediaType.serie, url: "123" };
      component.channels = [serie];
      const memory = TestBed.inject(MemoryService);
      memory.SetNode.next({ id: 123, name: "Show", type: NodeType.Series, sourceId: 1 });
      await settle();
      await comeBack();
      expect(callsOf(calls, "get_episodes").map((c) => (c.args["channel"] as Channel).id)).toEqual([
        4,
      ]);
      expect(lastSearch().series_id).toBe(123);
      await comeBack({ get_sources: [{ ...source, id: 2 }] });
      expect(component.nodeStack.hasNodes()).toBeFalse();
      expect(lastSearch().series_id).toBeUndefined();
      expect(lastSearch().source_ids).toEqual([2]);
    });

    it("keeps the guide open", async () => {
      component.showPanel("guide");
      await comeBack();
      expect(component.panel).toBe("guide");
      expect(component.guideScope).toBe("group");
      expect(component.guideGroup?.name).toBe("Kids");
    });

    it("is restored once: starting again begins with the default view", async () => {
      await comeBack();
      component.filters = undefined;
      await comeBack();
      expect(lastSearch().view_type).toBe(ViewMode.All);
      expect(component.nodeStack.hasNodes()).toBeFalse();
    });
  });

  it("shows the recordings without searching", async () => {
    await create();
    const searches = callsOf(calls, "search").length;
    (element.querySelector("#viewMode-6") as HTMLButtonElement).click();
    await renderDeferred();
    expect(component.panel).toBe("recordings");
    expect(element.querySelector("app-recordings")).not.toBeNull();
    expect(element.querySelector("app-channel-tile")).toBeNull();
    expect(callsOf(calls, "search").length).toBe(searches);
    expect(element.querySelector("#viewMode-6")?.getAttribute("aria-current")).toBe("page");
  });

  it("opens the guide for the current group and returns to it", async () => {
    await create();
    await component.switchMode(ViewMode.Categories);
    component.filters!.group_id = 5;
    component.showPanel("guide");
    await renderDeferred();
    expect(component.guideGroup?.id).toBe(5);
    expect(element.querySelector("app-tv-guide")).not.toBeNull();

    await component.switchMode(ViewMode.Categories);
    expect(component.panel).toBe("library");
    expect(lastSearch().group_id).toBe(5);
    // The @defer trigger fires once; the guide itself is still removed.
    fixture.detectChanges();
    expect(element.querySelector("app-tv-guide")).toBeNull();
  });

  it("takes the stream fallback setting from the settings", async () => {
    await create({ get_settings: { auto_fallback: false } });
    expect(TestBed.inject(MemoryService).AutoFallback).toBeFalse();
  });

  it("keeps the stream fallback on when it was never set", async () => {
    await create();
    expect(TestBed.inject(MemoryService).AutoFallback).toBeTrue();
  });

  it("takes the country prefix display mode from the settings", async () => {
    await create({ get_settings: { country_prefix: "badge" } });
    expect(TestBed.inject(MemoryService).CountryPrefixMode).toBe("badge");
  });

  describe("navigation levels", () => {
    const tiles = (count: number): Channel[] =>
      Array.from({ length: count }, (_, i) => ({
        id: i + 1,
        name: `Channel ${i + 1}`,
        media_type: MediaType.livestream,
        source_id: 1,
        favorite: false,
      }));

    it("names the view in a heading at the top level", async () => {
      await create();
      expect(element.querySelector("h1")?.textContent?.trim()).toBe("HOME.NAV.ALL_CHANNELS");
      expect(element.querySelector("nav.crumbs")).toBeNull();
      await component.switchMode(ViewMode.History, true);
      fixture.detectChanges();
      expect(element.querySelector("h1")?.textContent?.trim()).toBe("HOME.NAV.CONTINUE_WATCHING");
    });

    it("shows the whole path of the opened levels as a breadcrumb", async () => {
      await create();
      const memory = TestBed.inject(MemoryService);
      memory.SetNode.next({ id: 5, name: "Show", type: NodeType.Series, sourceId: 1 });
      await settle();
      memory.SetNode.next({ id: 2, name: "Season 2", type: NodeType.Season });
      await settle();
      fixture.detectChanges();
      expect(component.nodeStack.get()?.pathLabel()).toBe("Show › Season 2");
      const nav = element.querySelector("nav.crumbs");
      expect(nav?.getAttribute("aria-label")).toBe("HOME.BREADCRUMB");
      const crumbs = Array.from(nav!.querySelectorAll("button.crumb")).map((b) =>
        b.textContent?.trim(),
      );
      expect(crumbs).toEqual(["HOME.NAV.ALL_CHANNELS", "Show"]);
      const current = nav!.querySelector('[aria-current="page"]');
      expect(current?.tagName).toBe("H1");
      expect(current?.textContent?.trim()).toBe("Season 2");
      expect(element.querySelectorAll("h1").length).toBe(1);
      expect(element.querySelector("button.go-back-btn")?.getAttribute("aria-label")).toBe(
        "COMMON.GO_BACK",
      );
    });

    it("pops back to the level of a breadcrumb segment", async () => {
      await create({ search: tiles(36) });
      await component.switchMode(ViewMode.Categories);
      const memory = TestBed.inject(MemoryService);
      memory.SetNode.next({ id: 9, name: "Kids", type: NodeType.Category });
      await settle();
      memory.SetNode.next({ id: 5, name: "Show", type: NodeType.Series, sourceId: 1 });
      await settle();
      memory.SetNode.next({ id: 2, name: "Season 2", type: NodeType.Season });
      await settle();
      fixture.detectChanges();
      const scroll = spyOn(window, "scrollTo");
      const crumbs = element.querySelectorAll<HTMLButtonElement>("nav.crumbs button.crumb");
      // "Categories › Kids › Show › Season 2": back to "Kids" in one step.
      crumbs[1].click();
      await settle();
      fixture.detectChanges();
      expect(component.nodeStack.get()?.name).toBe("Kids");
      expect(lastSearch().group_id).toBe(9);
      expect(lastSearch().series_id).toBeUndefined();
      expect(lastSearch().season).toBeUndefined();
      expect(scroll).toHaveBeenCalled();
      expect(element.querySelector('nav.crumbs [aria-current="page"]')?.textContent?.trim()).toBe(
        "Kids",
      );

      // The view itself: no levels left.
      element.querySelector<HTMLButtonElement>("nav.crumbs button.crumb")!.click();
      await settle();
      fixture.detectChanges();
      expect(component.nodeStack.hasNodes()).toBeFalse();
      expect(lastSearch().group_id).toBeUndefined();
      expect(element.querySelector("nav.crumbs")).toBeNull();
      expect(element.querySelector("h1")?.textContent?.trim()).toBe("HOME.NAV.CATEGORIES");
    });

    it("loads the pages of the level again and scrolls back on the way back", async () => {
      await create({ search: tiles(36) });
      await component.switchMode(ViewMode.Categories);
      await component.loadMore(true);
      expect(component.filters?.page).toBe(2);
      const memory = TestBed.inject(MemoryService);
      memory.SetNode.next({ id: 9, name: "Kids", type: NodeType.Category });
      await settle();
      expect(lastSearch().group_id).toBe(9);
      const scroll = spyOn(window, "scrollTo");
      const searches = callsOf(calls, "search").length;
      await component.goBack();
      // Page 1 and 2 of the categories again.
      expect(callsOf(calls, "search").length).toBe(searches + 2);
      expect(lastSearch().group_id).toBeUndefined();
      expect(lastSearch().page).toBe(2);
      expect(component.channels.length).toBe(72);
      expect(scroll).toHaveBeenCalled();
    });

    it("does not take the search of a category along to the level above", async () => {
      await create({ search: tiles(3) });
      await component.switchMode(ViewMode.Categories);
      TestBed.inject(MemoryService).SetNode.next({ id: 9, name: "Kids", type: NodeType.Category });
      await settle();
      const input = element.querySelector("#search") as HTMLInputElement;
      input.value = component.prevSearchValue = component.searchText = "inside";
      component.filters!.query = "inside";
      await component.goBack();
      expect(lastSearch().query).toBe("");
      expect(input.value).toBe("");
      expect(component.searchText).toBe("");
      expect(component.prevSearchValue).toBe("");
    });
  });

  describe("load errors", () => {
    it("shows an error with a retry instead of the empty state", async () => {
      let fail = true;
      await create({
        search: () => {
          if (fail) throw "offline";
          return [];
        },
      });
      expect(component.loadFailed).toBeTrue();
      expect(element.querySelector(".empty-state")?.textContent).toContain("EMPTY.LOAD_FAILED");
      expect(element.textContent).not.toContain("EMPTY.NO_CHANNELS_FOUND");

      fail = false;
      const retry = element.querySelector(".empty-state button") as HTMLButtonElement;
      expect(retry.textContent).toContain("EMPTY.RETRY");
      retry.click();
      await settle();
      fixture.detectChanges();
      expect(component.loadFailed).toBeFalse();
      expect(element.querySelector(".empty-state")?.textContent).toContain(
        "EMPTY.NO_CHANNELS_FOUND",
      );
    });

    it("offers a retry instead of the setup when the start fails", async () => {
      let fail = true;
      await create({
        get_settings: () => {
          if (fail) throw "ipc down";
          return {};
        },
      });
      expect(TestBed.inject(Router).url).not.toBe("/setup");
      expect(component.loadFailed).toBeTrue();
      expect(callsOf(calls, "search").length).toBe(0);

      fail = false;
      const retry = element.querySelector(".empty-state button") as HTMLButtonElement;
      expect(retry.textContent).toContain("EMPTY.RETRY");
      retry.click();
      await settle();
      fixture.detectChanges();
      expect(component.loadFailed).toBeFalse();
      expect(callsOf(calls, "search").length).toBe(1);
      expect(TestBed.inject(Router).url).not.toBe("/setup");
    });

    it("still goes to the setup without any source", async () => {
      await create({ get_sources: [] });
      expect(TestBed.inject(Router).url).toBe("/setup");
    });
  });

  describe("refresh on start", () => {
    afterEach(() => sessionStorage.removeItem("refreshedOnStart"));

    it("reloads the list once the sources are refreshed", async () => {
      sessionStorage.removeItem("refreshedOnStart");
      let finishRefresh!: () => void;
      await create({
        get_settings: { refresh_on_start: true },
        refresh_all: () => new Promise<void>((resolve) => (finishRefresh = resolve)),
      });
      expect(callsOf(calls, "search").length).toBe(1);
      finishRefresh();
      await settle();
      expect(callsOf(calls, "search").length).toBe(2);
    });

    it("keeps the list when the refresh failed", async () => {
      sessionStorage.removeItem("refreshedOnStart");
      await create({
        get_settings: { refresh_on_start: true },
        refresh_all: () => {
          throw "offline";
        },
      });
      await settle();
      expect(callsOf(calls, "refresh_all").length).toBe(1);
      expect(callsOf(calls, "search").length).toBe(1);
    });
  });

  describe("Enter key", () => {
    function enter() {
      document.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }),
      );
    }

    it("toggles a focused media pill once", async () => {
      await create();
      const live = element.querySelector("#filter-0") as HTMLInputElement;
      const click = spyOn(live, "click").and.callThrough();
      live.focus();
      enter();
      expect(click).toHaveBeenCalledTimes(1);
    });

    it("leaves a focused button to its own activation, whatever the focus area", async () => {
      await create();
      // Arrow keys last put the focus area on the filters; Tab moved on since.
      component.focusArea = FocusArea.Filters;
      const reload = element.querySelector("button.reload-btn") as HTMLButtonElement;
      const click = spyOn(reload, "click");
      reload.focus();
      enter();
      expect(click).not.toHaveBeenCalled();
    });
  });

  describe("media type pills", () => {
    it("keeps the last active one on (shortcut path)", async () => {
      await create();
      component.chkLiveStream = false;
      component.updateMediaTypes(MediaType.livestream);
      await settle();
      const searches = callsOf(calls, "search").length;
      component.chkMovie = false;
      component.updateMediaTypes(MediaType.movie);
      await settle();
      expect(component.chkMovie).toBeTrue();
      expect(component.filters?.media_types).toContain(MediaType.movie);
      expect(callsOf(calls, "search").length).toBe(searches);
    });

    it("does not let a click switch off the last active one", async () => {
      await create();
      component.chkLiveStream = false;
      component.updateMediaTypes(MediaType.livestream);
      await settle();
      fixture.detectChanges();
      await fixture.whenStable();
      const searches = callsOf(calls, "search").length;
      const movies = element.querySelector("#filter-1") as HTMLInputElement;
      movies.click();
      await settle();
      expect(movies.checked).toBeTrue();
      expect(component.chkMovie).toBeTrue();
      expect(callsOf(calls, "search").length).toBe(searches);
    });
  });

  it("hides the sort button where the order is fixed", async () => {
    await create();
    expect(element.querySelector("app-sort-button")).not.toBeNull();
    await component.switchMode(ViewMode.History);
    fixture.detectChanges();
    expect(element.querySelector("app-sort-button")).toBeNull();
    await component.switchMode(ViewMode.History, true);
    fixture.detectChanges();
    expect(element.querySelector("app-sort-button")).toBeNull();
    await component.switchMode(ViewMode.All);
    fixture.detectChanges();
    expect(element.querySelector("app-sort-button")).not.toBeNull();
  });

  describe("search box", () => {
    function input(): HTMLInputElement {
      return element.querySelector("#search") as HTMLInputElement;
    }

    function type(value: string) {
      input().value = value;
      input().dispatchEvent(new Event("input"));
      fixture.detectChanges();
    }

    it("has a label and a clear button while text is in it", async () => {
      await create();
      expect(input().getAttribute("aria-label")).toBe("HOME.SEARCH_LABEL");
      expect(input().getAttribute("style")).toBeNull();
      expect(element.querySelector(".search-clear")).toBeNull();
      type("news");
      const clear = element.querySelector(".search-clear") as HTMLButtonElement;
      expect(clear.getAttribute("aria-label")).toBe("HOME.CLEAR_SEARCH");
      clear.click();
      await settle();
      fixture.detectChanges();
      expect(input().value).toBe("");
      expect(lastSearch().query).toBe("");
      expect(element.querySelector(".search-clear")).toBeNull();
    });

    it("empties the box on Escape without leaving it", async () => {
      await create();
      type("news");
      input().focus();
      const searches = callsOf(calls, "search").length;
      const escape = new KeyboardEvent("keydown", {
        key: "Escape",
        bubbles: true,
        cancelable: true,
      });
      input().dispatchEvent(escape);
      await settle();
      expect(escape.defaultPrevented).toBeTrue();
      expect(input().value).toBe("");
      expect(component.filters?.query).toBe("");
      expect(callsOf(calls, "search").length).toBe(searches + 1);
      expect(document.activeElement).toBe(input());
    });
  });

  it("gives the icon-only toolbar actions real buttons", async () => {
    await create();
    const reload = element.querySelector("button.reload-btn") as HTMLButtonElement;
    expect(reload.getAttribute("aria-label")).toBe("HOME.RELOAD_VIEW");
    const searches = callsOf(calls, "search").length;
    reload.click();
    await settle();
    expect(callsOf(calls, "search").length).toBe(searches + 1);
  });

  describe("country filter", () => {
    const countries = [
      { code: "TR", count: 299 },
      { code: "DE", count: 120 },
    ];

    function select(): HTMLSelectElement | null {
      return element.querySelector("select.country-select");
    }

    it("loads the countries of the shown sources", async () => {
      await create({ get_countries: countries });
      expect(callsOf(calls, "get_countries").map((c) => c.args)).toEqual([
        { sourceIds: [1], showLocked: false },
      ]);
      const options = Array.from(select()!.options).map((o) => o.textContent?.trim());
      expect(options).toEqual(["HOME.ALL_COUNTRIES", "TR · 299", "DE · 120"]);
      expect(select()!.getAttribute("aria-label")).toBe("HOME.COUNTRY_FILTER");
    });

    it("is hidden with fewer than two countries", async () => {
      await create({ get_countries: [{ code: "TR", count: 5 }] });
      expect(select()).toBeNull();
    });

    it("reloads the list for the chosen country, from the first page", async () => {
      await create({ get_countries: countries });
      component.filters!.page = 3;
      const s = select()!;
      s.value = s.options[1].value;
      s.dispatchEvent(new Event("change"));
      await settle();
      expect(lastSearch().country).toBe("TR");
      expect(lastSearch().page).toBe(1);

      component.setCountry("");
      await settle();
      expect(lastSearch().country).toBeUndefined();
    });

    it("does not apply inside a category and is hidden there", async () => {
      await create({ get_countries: countries });
      component.setCountry("TR");
      await settle();
      component.filters!.group_id = 5;
      await component.reload();
      fixture.detectChanges();
      expect(lastSearch().country).toBeUndefined();
      expect(select()).toBeNull();
      // Kept for the level above.
      expect(component.filters!.country).toBe("TR");
    });

    it("drops a chosen country that is no longer offered", async () => {
      let offered = countries;
      await create({ get_countries: () => offered });
      component.setCountry("DE");
      await settle();
      offered = [
        { code: "TR", count: 299 },
        { code: "UK", count: 12 },
      ];
      const searches = callsOf(calls, "search").length;
      await component.loadCountries();
      await settle();
      expect(component.filters!.country).toBeUndefined();
      expect(callsOf(calls, "search").length).toBe(searches + 1);
      expect(lastSearch().country).toBeUndefined();
    });
  });

  describe("favorites lists", () => {
    const sport = { id: 4, name: "Sport", position: 1, count: 2 };

    it("shows the list chips in the favorites view only", async () => {
      await create({ get_favorite_lists: [sport] });
      expect(element.querySelector("app-favorite-list-chips")).toBeNull();
      await component.switchMode(ViewMode.Favorites);
      fixture.detectChanges();
      expect(element.querySelector("app-favorite-list-chips")).not.toBeNull();
      expect(component.favoriteListItems).toEqual([sport]);
    });

    it("loads the chosen list from the first page and remembers it", async () => {
      await create({ get_favorite_lists: [sport] });
      await component.switchMode(ViewMode.Favorites);
      component.filters!.page = 3;
      await component.selectFavoriteList(4);
      expect(lastSearch().favorite_list).toBe(4);
      expect(lastSearch().page).toBe(1);
      expect(TestBed.inject(FavoriteListsService).selected).toBe(4);
      expect(component.shownFavoriteList).toBe(4);

      await component.selectFavoriteList(undefined);
      expect(lastSearch().favorite_list).toBeUndefined();
      expect(component.shownFavoriteList).toBeUndefined();
    });

    it("starts with the list remembered for the session", async () => {
      sessionStorage.setItem("favoriteListSelected", "4");
      await create({
        get_favorite_lists: [sport],
        get_settings: { default_view: ViewMode.Favorites },
      });
      expect(lastSearch().favorite_list).toBe(4);
      expect(lastSearch().view_type).toBe(ViewMode.Favorites);
    });

    it("drops a remembered list that no longer exists", async () => {
      sessionStorage.setItem("favoriteListSelected", "9");
      await create({
        get_favorite_lists: [sport],
        get_settings: { default_view: ViewMode.Favorites },
      });
      await settle();
      expect(component.filters!.favorite_list).toBeUndefined();
      expect(lastSearch().favorite_list).toBeUndefined();
      expect(TestBed.inject(FavoriteListsService).selected).toBeUndefined();
    });

    it("selects a new list right away", async () => {
      await create({ get_favorite_lists: [sport] });
      await component.switchMode(ViewMode.Favorites);
      spyOn(TestBed.inject(FavoriteListsService), "promptCreate").and.resolveTo(4);
      await component.createFavoriteList();
      expect(lastSearch().favorite_list).toBe(4);
    });
  });

  describe("own order", () => {
    const channel = (id: number): Channel => ({
      id,
      name: `Channel ${id}`,
      media_type: MediaType.livestream,
      source_id: 1,
      favorite: true,
    });
    const page = (from: number, count: number) =>
      Array.from({ length: count }, (_, i) => channel(from + i));

    /// Opens the favorites in the own order; `pages` answers the searches.
    async function favoritesInOwnOrder(
      pages: (filters: Filters) => Channel[],
      handlers: Record<string, unknown> = {},
    ) {
      await create({
        search: (args: Record<string, unknown>) => pages(args["filters"] as Filters),
        ...handlers,
      });
      await component.switchMode(ViewMode.Favorites);
      TestBed.inject(MemoryService).Sort.next([SortType.custom, true]);
      await settle();
      fixture.detectChanges();
    }

    function drop(previousIndex: number, currentIndex: number) {
      component.onTileDropped({ previousIndex, currentIndex } as CdkDragDrop<Channel[]>);
    }

    function moves() {
      return callsOf(calls, "move_favorite").map((c) => c.args);
    }

    it("is only on for the favorites in the own order", async () => {
      await create({ search: page(1, 3) });
      expect(component.customOrderActive()).toBeFalse();
      await component.switchMode(ViewMode.Favorites);
      expect(component.customOrderActive()).toBeFalse();
      TestBed.inject(MemoryService).Sort.next([SortType.custom, true]);
      await settle();
      expect(component.customOrderActive()).toBeTrue();
      await component.switchMode(ViewMode.All);
      expect(component.customOrderActive()).toBeFalse();
    });

    it("saves a dropped tile in front of the tile now after it", async () => {
      await favoritesInOwnOrder(() => page(1, 3));
      drop(2, 0);
      await settle();
      expect(component.channels.map((c) => c.id)).toEqual([3, 1, 2]);
      expect(moves()).toEqual([{ listId: null, channelId: 3, beforeId: 1 }]);
    });

    it("saves a tile dropped at the end with no successor", async () => {
      await favoritesInOwnOrder(() => page(1, 3));
      drop(0, 2);
      await settle();
      expect(component.channels.map((c) => c.id)).toEqual([2, 3, 1]);
      expect(moves()).toEqual([{ listId: null, channelId: 1, beforeId: null }]);
    });

    it("moves within the shown favorites list", async () => {
      await favoritesInOwnOrder(() => page(1, 3), {
        get_favorite_lists: [{ id: 4, name: "Sport", position: 1, count: 3 }],
      });
      await component.selectFavoriteList(4);
      drop(0, 1);
      await settle();
      expect(moves()).toEqual([{ listId: 4, channelId: 1, beforeId: 3 }]);
    });

    it("does nothing outside the own order", async () => {
      await create({ search: page(1, 3) });
      await component.switchMode(ViewMode.Favorites);
      drop(0, 2);
      await settle();
      expect(moves()).toEqual([]);
      expect(component.channels.map((c) => c.id)).toEqual([1, 2, 3]);
    });

    it("moves by keyboard one place forward or back", async () => {
      await favoritesInOwnOrder(() => page(1, 3));
      await component.moveChannel(1, -1);
      expect(component.channels.map((c) => c.id)).toEqual([2, 1, 3]);
      await component.moveChannel(1, 1);
      expect(component.channels.map((c) => c.id)).toEqual([2, 3, 1]);
      expect(moves()).toEqual([
        { listId: null, channelId: 2, beforeId: 1 },
        { listId: null, channelId: 1, beforeId: null },
      ]);
      // Nothing before the first or after the last one.
      await component.moveChannel(0, -1);
      await component.moveChannel(2, 1);
      expect(moves().length).toBe(2);
    });

    it("loads the next page to find the successor of the last loaded tile", async () => {
      const size = 36; // HomeComponent.PAGE_SIZE
      await favoritesInOwnOrder((filters) =>
        filters.page === 1 ? page(1, size) : page(size + 1, 2),
      );
      expect(component.reachedMax).toBeFalse();
      await component.moveChannel(size - 1, 1);
      expect(component.channels.length).toBe(size + 2);
      expect(component.channels[size].id).toBe(size);
      expect(moves()).toEqual([{ listId: null, channelId: size, beforeId: size + 2 }]);
    });

    it("goes back to the saved order when saving failed", async () => {
      await favoritesInOwnOrder(() => page(1, 3), {
        move_favorite: () => {
          throw "nope";
        },
      });
      const searches = callsOf(calls, "search").length;
      drop(0, 2);
      await settle();
      expect(callsOf(calls, "search").length).toBe(searches + 1);
      expect(component.channels.map((c) => c.id)).toEqual([1, 2, 3]);
    });
  });
});
