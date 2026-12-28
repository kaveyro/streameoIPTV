import { Injectable } from "@angular/core";
import { invoke } from "@tauri-apps/api/core";

/// Logos kept in memory (data URLs); the least recently used ones go first
/// and come from the on-disk cache again.
const MAX_LOGOS = 500;

@Injectable({
  providedIn: "root",
})
export class LogoCacheService {
  private cache = new Map<string, Promise<string>>();

  /**
   * Resolves a channel logo URL to a data URL served from the on-disk cache,
   * downloading and caching it first if necessary. Concurrent requests for the
   * same URL are deduped via an in-memory promise map. On any error the
   * original remote URL is returned so the image can still load directly.
   */
  getLogo(url: string): Promise<string> {
    const existing = this.cache.get(url);
    if (existing) {
      // Back to the end: the map is ordered from least to most recently used.
      this.cache.delete(url);
      this.cache.set(url, existing);
      return existing;
    }
    const promise: Promise<string> = invoke<string>("get_cached_logo", { url }).catch(() => {
      // Drop the failed entry so a later tile can retry, but still resolve
      // to the remote URL as a graceful fallback for current callers.
      if (this.cache.get(url) === promise) this.cache.delete(url);
      return url;
    });
    this.cache.set(url, promise);
    if (this.cache.size > MAX_LOGOS) this.cache.delete(this.cache.keys().next().value!);
    return promise;
  }
}
