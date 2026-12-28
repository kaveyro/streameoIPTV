import { CommonModule } from "@angular/common";
import { Component, ElementRef, EventEmitter, Output } from "@angular/core";
import { FormsModule } from "@angular/forms";
import { NgbModal } from "@ng-bootstrap/ng-bootstrap";
import { TranslatePipe, TranslateService } from "@ngx-translate/core";
import { invoke } from "@tauri-apps/api/core";
import { EpgMappingModalComponent } from "../../epg-mapping-modal/epg-mapping-modal.component";
import { ErrorService } from "../../error.service";
import { MemoryService } from "../../memory.service";
import { EpgCoverage } from "../../models/epgExtras";
import { MediaType } from "../../models/mediaType";
import { NowPlayingService } from "../../now-playing.service";

/** A live channel (with its HD/SD/... variants) no guide was found for. */
export interface UnmatchedEpgEntry {
  label: string;
  channels: { id: number; source_id: number; name: string }[];
  /// Guide channels with a similar name, best first; may be empty.
  suggestions: { id: string; name: string }[];
}

/** Answer of `get_unmatched_epg_channels` (at most 300 entries). */
export interface UnmatchedEpg extends EpgCoverage {
  entries: UnmatchedEpgEntry[];
}

/**
 * The live channels without a guide, with the guide channels that may be
 * theirs: one click assigns one to all variants of the channel, the dialog
 * known from the channel menu finds any other. Loaded on demand, comparing
 * the names of a large playlist takes a moment.
 */
@Component({
  selector: "app-epg-unmatched",
  imports: [CommonModule, FormsModule, TranslatePipe],
  templateUrl: "./epg-unmatched.component.html",
  styleUrl: "./epg-unmatched.component.css",
})
export class EpgUnmatchedComponent {
  /// The numbers as loaded, and after every assignment.
  @Output() coverage = new EventEmitter<EpgCoverage>();
  data?: UnmatchedEpg;
  loading = false;
  filterText = "";
  /// The entry being assigned.
  busy?: UnmatchedEpgEntry;

  constructor(
    private modal: NgbModal,
    private error: ErrorService,
    private translate: TranslateService,
    private nowPlaying: NowPlayingService,
    private memory: MemoryService,
    private host: ElementRef<HTMLElement>,
  ) {}

  async load() {
    if (this.loading) return;
    this.loading = true;
    try {
      this.data = await invoke<UnmatchedEpg>("get_unmatched_epg_channels", {
        showLocked: this.memory.ShowLocked,
      });
      this.emitCoverage();
    } catch (e) {
      this.error.handleError(e);
    } finally {
      this.loading = false;
    }
  }

  /** The guides changed: what is shown may be matched now. */
  async reload() {
    if (this.data) await this.load();
  }

  get visible(): UnmatchedEpgEntry[] {
    const entries = this.data?.entries ?? [];
    const text = this.filterText.trim().toLowerCase();
    if (!text) return entries;
    return entries.filter(
      (entry) =>
        entry.label.toLowerCase().includes(text) ||
        entry.channels.some((c) => c.name.toLowerCase().includes(text)),
    );
  }

  /** The variants' full names, unless they say no more than the label. */
  names(entry: UnmatchedEpgEntry): string {
    const names = [...new Set(entry.channels.map((c) => c.name))];
    return names.length === 1 && names[0] === entry.label ? "" : names.join(" · ");
  }

  async assign(entry: UnmatchedEpgEntry, xmltvId: string) {
    if (this.busy) return;
    this.busy = entry;
    try {
      await invoke("assign_epg_suggestion", {
        channelIds: entry.channels.map((c) => c.id),
        xmltvId,
      });
      this.error.success(
        this.translate.instant("TOAST.EPG_MAPPED", { name: entry.label, id: xmltvId }),
      );
      this.assigned(entry);
    } catch (e) {
      this.error.handleError(e, this.translate.instant("TOAST.EPG_MAPPING_FAILED"));
    } finally {
      this.busy = undefined;
    }
  }

  /** Searches the guides by hand; what is chosen goes for every variant. */
  async assignManually(entry: UnmatchedEpgEntry) {
    if (this.busy) return;
    const { id, source_id, name } = entry.channels[0];
    const channel = { id, source_id, name, media_type: MediaType.livestream, favorite: false };
    const ref = this.modal.open(EpgMappingModalComponent, {
      backdrop: "static",
      size: "lg",
      keyboard: false,
      ariaLabelledBy: "epg-mapping-title",
    });
    this.memory.ModalRef = ref;
    ref.componentInstance.channel = channel;
    const changed = await ref.result.catch(() => false);
    this.memory.ModalRef = undefined;
    if (changed !== true) return;
    this.busy = entry;
    try {
      const xmltvId = await invoke<string | null>("get_epg_mapping", { channel });
      // Handed back to the automatic matching: still without a guide.
      if (!xmltvId) return;
      const others = entry.channels.slice(1).map((c) => c.id);
      if (others.length > 0) {
        await invoke("assign_epg_suggestion", { channelIds: others, xmltvId });
      }
      this.assigned(entry);
    } catch (e) {
      this.error.handleError(e, this.translate.instant("TOAST.EPG_MAPPING_FAILED"));
    } finally {
      this.busy = undefined;
    }
  }

  private assigned(entry: UnmatchedEpgEntry) {
    entry.channels.forEach((c) => this.nowPlaying.invalidate(c.id));
    const data = this.data;
    if (!data) return;
    // The focused button goes with its entry: on to the one that follows.
    const place = this.visible.indexOf(entry);
    data.entries = data.entries.filter((e) => e !== entry);
    data.matched = Math.min(data.live, data.matched + entry.channels.length);
    this.emitCoverage();
    setTimeout(() => {
      const items = this.host.nativeElement.querySelectorAll(".unmatched-item");
      items[Math.min(place, items.length - 1)]?.querySelector<HTMLElement>("button")?.focus();
    }, 0);
  }

  private emitCoverage() {
    if (this.data) this.coverage.emit({ live: this.data.live, matched: this.data.matched });
  }
}
