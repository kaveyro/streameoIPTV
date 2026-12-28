import { TestBed } from "@angular/core/testing";
import { NgbModal } from "@ng-bootstrap/ng-bootstrap";
import { UpdateService } from "./update.service";
import { UpdateModalComponent } from "./update-modal/update-modal.component";
import {
  IpcCall,
  TEST_IMPORTS,
  TEST_PROVIDERS,
  callsOf,
  mockTauri,
  resetTauri,
  settle,
} from "../testing/test-helpers";

describe("UpdateService", () => {
  const available = {
    rid: 1,
    currentVersion: "1.0.0",
    version: "2.0.0",
    date: null,
    body: "",
    rawJson: {},
  };

  let calls: IpcCall[];

  function setup(update: unknown, handlers: Record<string, unknown> = {}) {
    calls = mockTauri({ "plugin:updater|check": update, ...handlers });
    TestBed.configureTestingModule({
      declarations: [UpdateModalComponent],
      imports: TEST_IMPORTS,
      providers: TEST_PROVIDERS,
    });
    return TestBed.inject(UpdateService);
  }

  afterEach(() => resetTauri());

  it("is busy but no longer checking while the dialog is open, idle afterwards", async () => {
    const service = setup(available);
    const modal = TestBed.inject(NgbModal);
    const done = service.check(true);
    expect(service.Checking).toBeTrue();
    await settle();
    expect(modal.hasOpenModals()).toBeTrue();
    expect(service.Busy).toBeTrue();
    expect(service.Checking).toBeFalse();
    modal.dismissAll();
    await done;
    expect(service.Busy).toBeFalse();
    expect(service.Checking).toBeFalse();
  });

  it("hands the dialog an installer for the offered update", async () => {
    const service = setup(available);
    const modal = TestBed.inject(NgbModal);
    const open = spyOn(modal, "open").and.callThrough();
    const done = service.check(false);
    await settle();
    const instance = open.calls.mostRecent().returnValue.componentInstance as UpdateModalComponent;
    expect(instance.version).toBe("2.0.0");
    expect(typeof instance.install).toBe("function");
    modal.dismissAll();
    await done;
  });

  it("prepares the app between the download and the installation", async () => {
    const service = setup(available);
    const modal = TestBed.inject(NgbModal);
    const open = spyOn(modal, "open").and.callThrough();
    const done = service.check(false);
    await settle();
    const instance = open.calls.mostRecent().returnValue.componentInstance as UpdateModalComponent;
    await instance.install?.(() => undefined);
    const steps = calls
      .map((c) => c.cmd)
      .filter((cmd) => cmd === "prepare_update" || /updater\|(download|install)/.test(cmd));
    expect(steps).toEqual(["plugin:updater|download", "prepare_update", "plugin:updater|install"]);
    modal.dismissAll();
    await done;
  });

  it("does not stop anything for a failed download", async () => {
    const service = setup(available, {
      "plugin:updater|download": () => Promise.reject("offline"),
    });
    const modal = TestBed.inject(NgbModal);
    const open = spyOn(modal, "open").and.callThrough();
    const done = service.check(false);
    await settle();
    const instance = open.calls.mostRecent().returnValue.componentInstance as UpdateModalComponent;
    await expectAsync(instance.install?.(() => undefined)).toBeRejected();
    expect(callsOf(calls, "prepare_update").length).toBe(0);
    modal.dismissAll();
    await done;
  });

  it("is idle again when there is nothing to install", async () => {
    const service = setup(null);
    await service.check(true);
    expect(service.Busy).toBeFalse();
    expect(service.Checking).toBeFalse();
  });
});
