import { ComponentFixture, TestBed } from "@angular/core/testing";
import { NgbModal, NgbModalRef } from "@ng-bootstrap/ng-bootstrap";

import { EpgUnmatchedComponent, UnmatchedEpg } from "./epg-unmatched.component";
import { EpgCoverage } from "../../models/epgExtras";
import {
  IpcCall,
  TEST_IMPORTS,
  TEST_PROVIDERS,
  callsOf,
  mockTauri,
  resetTauri,
  settle,
} from "../../../testing/test-helpers";

describe("EpgUnmatchedComponent", () => {
  let component: EpgUnmatchedComponent;
  let fixture: ComponentFixture<EpgUnmatchedComponent>;
  let element: HTMLElement;
  let calls: IpcCall[];
  let coverage: EpgCoverage[];

  const answer = (): UnmatchedEpg => ({
    live: 10,
    matched: 5,
    entries: [
      {
        label: "Kanal D",
        channels: [
          { id: 1, source_id: 1, name: "TR: Kanal D HD" },
          { id: 2, source_id: 1, name: "TR: Kanal D FHD" },
        ],
        suggestions: [
          { id: "KanalD.tr", name: "Kanal D" },
          { id: "KanalD2.tr", name: "Kanal D 2" },
        ],
      },
      { label: "Show", channels: [{ id: 3, source_id: 2, name: "Show" }], suggestions: [] },
    ],
  });

  async function create(handlers: Record<string, unknown> = {}) {
    calls = mockTauri({ get_unmatched_epg_channels: answer(), ...handlers });
    await TestBed.configureTestingModule({
      imports: [...TEST_IMPORTS, EpgUnmatchedComponent],
      providers: TEST_PROVIDERS,
    }).compileComponents();
    fixture = TestBed.createComponent(EpgUnmatchedComponent);
    component = fixture.componentInstance;
    element = fixture.nativeElement;
    coverage = [];
    component.coverage.subscribe((c) => coverage.push(c));
    fixture.detectChanges();
  }

  async function load() {
    element.querySelector<HTMLElement>(".unmatched-load")?.click();
    await settle();
    fixture.detectChanges();
  }

  const items = () => Array.from(element.querySelectorAll(".unmatched-item"));

  afterEach(() => resetTauri());

  it("loads only on demand", async () => {
    await create();
    await component.reload();
    expect(callsOf(calls, "get_unmatched_epg_channels").length).toBe(0);
    await load();
    expect(items().length).toBe(2);
    expect(items()[0].querySelectorAll("button").length).toBe(3);
    expect(items()[1].querySelectorAll("button").length).toBe(1);
    expect(coverage).toEqual([{ live: 10, matched: 5 }]);
  });

  it("assigns a suggestion to every variant and drops the entry", async () => {
    await create();
    await load();
    // The focus moves once the entry is gone from the page.
    fixture.autoDetectChanges();
    items()[0].querySelector("button")?.click();
    await settle();
    expect(callsOf(calls, "assign_epg_suggestion").map((c) => c.args)).toEqual([
      { channelIds: [1, 2], xmltvId: "KanalD.tr" },
    ]);
    expect(items().length).toBe(1);
    expect(coverage[1]).toEqual({ live: 10, matched: 7 });
    expect(items()[0].contains(document.activeElement)).toBeTrue();
  });

  it("keeps the entry when the assignment fails", async () => {
    await create({ assign_epg_suggestion: () => Promise.reject("locked") });
    await load();
    items()[0].querySelector("button")?.click();
    await settle();
    fixture.detectChanges();
    expect(items().length).toBe(2);
    expect(coverage.length).toBe(1);
    expect(component.busy).toBeUndefined();
  });

  it("filters by the label and the variants' names", async () => {
    await create();
    await load();
    component.filterText = "fhd";
    expect(component.visible.map((e) => e.label)).toEqual(["Kanal D"]);
    component.filterText = "sho";
    expect(component.visible.map((e) => e.label)).toEqual(["Show"]);
  });

  it("applies the guide chosen by hand to the other variants", async () => {
    let mapping: string | null = null;
    await create({ get_epg_mapping: () => mapping });
    await load();
    const instance: Record<string, unknown> = {};
    spyOn(TestBed.inject(NgbModal), "open").and.returnValue({
      componentInstance: instance,
      result: Promise.resolve(true),
    } as unknown as NgbModalRef);
    // Handed back to the automatic matching: nothing assigned.
    await component.assignManually(component.visible[0]);
    expect(component.visible.length).toBe(2);
    mapping = "Other.tr";
    await component.assignManually(component.visible[0]);
    expect((instance["channel"] as { id: number }).id).toBe(1);
    expect(callsOf(calls, "assign_epg_suggestion").map((c) => c.args)).toEqual([
      { channelIds: [2], xmltvId: "Other.tr" },
    ]);
    expect(component.visible.map((e) => e.label)).toEqual(["Show"]);
  });
});
