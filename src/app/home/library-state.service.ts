import { Injectable } from "@angular/core";
import { Channel } from "../models/channel";
import { Filters } from "../models/filters";
import { Node } from "../models/node";
import { ViewMode } from "../models/viewMode";
import type { GuideScope } from "../tv-guide/guide-scope";
import type { HomePanel } from "./home.component";

/// Where the user was in the library: what to load, never the loaded rows.
export interface LibrarySnapshot {
  filters: Filters;
  /// The opened levels, outermost first.
  nodes: Node[];
  /// The series that is open, to load its episodes again.
  openSeries?: Channel;
  continueWatching: boolean;
  panel: HomePanel;
  guideGroup?: { id: number; name: string };
  guideScope?: GuideScope;
  /// Scroll position of the library (also while a panel covered it).
  scrollY: number;
  /// The settings' default view when it was taken.
  defaultView: ViewMode;
}

/**
 * Keeps the library's place while the home page is gone (settings, setup):
 * HomeComponent is destroyed on the way there and puts it back on return.
 */
@Injectable({ providedIn: "root" })
export class LibraryStateService {
  private snapshot?: LibrarySnapshot;

  save(snapshot: LibrarySnapshot) {
    this.snapshot = snapshot;
  }

  /** The saved place, once: a later start of the page begins afresh. */
  take(): LibrarySnapshot | undefined {
    const snapshot = this.snapshot;
    this.snapshot = undefined;
    return snapshot;
  }
}
