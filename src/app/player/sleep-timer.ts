/// The durations the sleep key and button step through, in minutes.
export const SLEEP_STEPS = [15, 30, 60, 90];
/// The hint shows this long before the end; a press from then on extends.
export const SLEEP_WARNING_MS = 60 * 1000;
export const SLEEP_EXTEND_MINUTES = 15;

const MINUTE_MS = 60 * 1000;

/**
 * The player's sleep timer: every press picks the next duration (or off),
 * one in the last minute adds a quarter of an hour instead. It only wakes up
 * when the shown minute changes, not every second.
 */
export class SleepTimer {
  /// Minutes left, rounded up; undefined while it is off.
  minutes?: number;
  /// The duration picked last, to find the next one.
  private step?: number;
  private endsAt = 0;
  private warned = false;
  private timer?: ReturnType<typeof setTimeout>;

  constructor(
    private onWarning: () => void,
    private onEnd: () => void,
  ) {}

  press() {
    const ending = this.minutes !== undefined && this.endsAt - Date.now() <= SLEEP_WARNING_MS;
    if (ending) {
      this.start(SLEEP_EXTEND_MINUTES, this.endsAt);
      return;
    }
    const next =
      this.step === undefined ? SLEEP_STEPS[0] : SLEEP_STEPS[SLEEP_STEPS.indexOf(this.step) + 1];
    if (next === undefined) this.cancel();
    else this.start(next, Date.now());
  }

  cancel() {
    if (this.timer !== undefined) clearTimeout(this.timer);
    this.timer = undefined;
    this.minutes = undefined;
    this.step = undefined;
  }

  private start(minutes: number, from: number) {
    this.step = minutes;
    this.endsAt = from + minutes * MINUTE_MS;
    this.warned = false;
    this.tick();
  }

  private tick() {
    if (this.timer !== undefined) clearTimeout(this.timer);
    const left = this.endsAt - Date.now();
    if (left <= 0) {
      this.cancel();
      this.onEnd();
      return;
    }
    this.minutes = Math.ceil(left / MINUTE_MS);
    this.timer = setTimeout(() => this.tick(), left % MINUTE_MS || MINUTE_MS);
    if (left <= SLEEP_WARNING_MS && !this.warned) {
      this.warned = true;
      this.onWarning();
    }
  }
}
