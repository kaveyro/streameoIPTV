import { Channel } from "../models/channel";

/// Wait before each reconnect of a live channel; the last one repeats.
export const RECONNECT_DELAYS_MS = [2000, 5000, 10000, 30000];
/// Failed reconnects before the automatic fallback looks for another feed.
export const RECONNECTS_BEFORE_FALLBACK = 2;
/// From then on the channel is tried this long before the error stays up.
export const RECONNECT_LIMIT_MS = 10 * 60 * 1000;
/// Pictures for this long end the reconnect: a stream that breaks again
/// sooner goes on with the next, longer wait instead of starting over.
export const RECONNECT_STABLE_MS = 20 * 1000;

/** A live channel that played and broke off, until it plays steadily again. */
export class Reconnect {
  /// Reconnects sent so far.
  attempts = 0;
  /// The latest attempt (or fallback feed) shows pictures.
  played = false;
  /// When to stop trying; set once the quick attempts and the fallback failed.
  giveUpAt?: number;
  private timer?: ReturnType<typeof setTimeout>;
  private stableTimer?: ReturnType<typeof setTimeout>;

  /// `previous` is what the "last channel" key led to when it broke off.
  constructor(
    readonly channel: Channel,
    readonly previous?: Channel,
  ) {}

  /** A reconnect is due and not sent yet. */
  get waiting(): boolean {
    return this.timer !== undefined;
  }

  schedule(attempt: () => void) {
    this.stop();
    const last = RECONNECT_DELAYS_MS.length - 1;
    this.timer = setTimeout(() => {
      this.timer = undefined;
      attempt();
    }, RECONNECT_DELAYS_MS[Math.min(this.attempts, last)]);
  }

  /** Pictures: `done` runs once they lasted. */
  playing(done: () => void) {
    this.stop();
    this.played = true;
    this.stableTimer = setTimeout(done, RECONNECT_STABLE_MS);
  }

  /** The stream stalls or opens again: it is not steady yet. */
  interrupted() {
    if (this.stableTimer !== undefined) clearTimeout(this.stableTimer);
    this.stableTimer = undefined;
  }

  stop() {
    this.interrupted();
    if (this.timer !== undefined) clearTimeout(this.timer);
    this.timer = undefined;
  }
}
