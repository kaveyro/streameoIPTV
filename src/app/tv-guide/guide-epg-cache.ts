import { Injectable } from "@angular/core";
import { EPG } from "../models/epg";

/// Guide data older than this is fetched again (providers keep adding days;
/// without XMLTV sources nothing else clears it).
export const GUIDE_EPG_TTL_MS = 2 * 60 * 60 * 1000;

export interface GuideEpgEntry {
  epg: EPG[];
  /// Date.now() of the fetch.
  fetchedAt: number;
}

/// Session cache of the guide data per channel id, kept when the guide closes.
/// In its own file so services can use it without pulling the (lazy loaded)
/// guide component into the initial bundle.
@Injectable({ providedIn: "root" })
export class GuideEpgCache {
  readonly entries: Map<number, GuideEpgEntry> = new Map();

  /** The channel's guide data, unless it is missing or too old. */
  fresh(channelId?: number): EPG[] | undefined {
    const entry = channelId === undefined ? undefined : this.entries.get(channelId);
    return entry && Date.now() - entry.fetchedAt < GUIDE_EPG_TTL_MS ? entry.epg : undefined;
  }

  set(channelId: number, epg: EPG[]) {
    this.entries.set(channelId, { epg, fetchedAt: Date.now() });
  }
}
