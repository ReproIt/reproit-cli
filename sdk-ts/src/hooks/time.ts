// Clock and timers. Replaces Date, performance.now, setTimeout, and
// setInterval.
//
// In replay the clock returns the recorded time, and a timer that fired when
// recorded fires at once, in recorded order. A timer that never fired (it was
// cleared) never fires in replay.

import { performance } from "node:perf_hooks";

import {
  current,
  currentMode,
  DivergedError,
  effectSync,
  isQuiet,
  type OpContext,
  operations,
  outsideOperationInReplay,
  real,
  recordEffect,
  recordPending,
  replayLookup,
} from "../mode.ts";

const realPerformanceNow = performance.now.bind(performance);
const realSetInterval = globalThis.setInterval;
const realClearInterval = globalThis.clearInterval;

function clock(source: "wall" | "monotonic", live: () => number): number {
  if (outsideOperationInReplay()) return live();
  return effectSync(
    () => ({ kind: "clock", call: { source } }),
    () => {
      const value = live();
      return { recorded: value, value };
    },
    (recorded) => Number(recorded),
  );
}

export function now(): number {
  return clock("wall", real.dateNow);
}

function installDate(): void {
  const RealDate = real.Date;
  // A function, not a class: Date() without `new` must return a string.
  function HookedDate(this: unknown, ...args: unknown[]): unknown {
    if (!new.target) return new RealDate(now()).toString();
    return Reflect.construct(RealDate, args.length === 0 ? [now()] : args, new.target);
  }
  HookedDate.prototype = RealDate.prototype;
  Object.setPrototypeOf(HookedDate, RealDate);
  Object.defineProperty(HookedDate, "now", { value: now, writable: true, configurable: true });
  globalThis.Date = HookedDate as unknown as DateConstructor;
}

function installPerformance(): void {
  Object.defineProperty(performance, "now", {
    value: () => clock("monotonic", realPerformanceNow),
    writable: true,
    configurable: true,
  });
}

/** A timer made in replay. It fires from the virtual queue. */
class VirtualTimer {
  cancelled = false;
  private refed = true;
  private static next = 1;
  readonly id = VirtualTimer.next++;
  ref(): this {
    this.refed = true;
    return this;
  }
  unref(): this {
    this.refed = false;
    return this;
  }
  hasRef(): boolean {
    return this.refed;
  }
  refresh(): this {
    return this;
  }
  close(): this {
    this.cancelled = true;
    return this;
  }
  [Symbol.toPrimitive](): number {
    return this.id;
  }
}

const pending: { position: number; fire: () => void }[] = [];
let flushScheduled = false;

/** Fires every pending virtual timer on the next turn, in recorded order. */
function schedule(position: number, fire: () => void): void {
  pending.push({ position, fire });
  if (flushScheduled) return;
  flushScheduled = true;
  real.setImmediate(() => {
    flushScheduled = false;
    for (const timer of pending.splice(0).sort((a, b) => a.position - b.position)) timer.fire();
  });
}

function timerCall(delay: number): { kind: "timer"; call: { delay_ms: number } } {
  return { kind: "timer", call: { delay_ms: Math.max(0, Math.trunc(delay)) } };
}

/** In replay: the recorded position of this timer, or null when it never
 * fired. */
function replayFired(context: OpContext, delay: number): number | null {
  try {
    const found = replayLookup(context, timerCall(delay));
    // A timer pending at the crash never fires either (decision 240).
    if (found.pending === true) return null;
    return (found.value as { fired?: boolean } | null)?.fired === false ? null : found.position;
  } catch (error) {
    if (error instanceof DivergedError) return null;
    throw error;
  }
}

/** In record: records the timer when it fires, then runs the callback. */
function recorded(context: OpContext, delay: number, callback: () => void): () => void {
  return () => {
    recordEffect(context, timerCall(delay), { ok: { fired: true } });
    callback();
  };
}

type Callback = (...args: unknown[]) => void;

/** The operation a new timer belongs to, or undefined for a plain timer. */
function timerContext(callback: unknown): OpContext | undefined {
  const context = current();
  if (typeof callback !== "function" || !context || context.suppressed || isQuiet()) return undefined;
  return currentMode() === "off" || !context.sampled ? undefined : context;
}

function hookedSetTimeout(callback: Callback, delay = 0, ...args: unknown[]): unknown {
  const context = timerContext(callback);
  if (!context) return real.setTimeout(callback, delay, ...args);
  if (currentMode() === "record") {
    recordPending(context, timerCall(delay));
    return real.setTimeout(recorded(context, delay, () => callback(...args)), delay);
  }
  const timer = new VirtualTimer();
  const position = replayFired(context, delay);
  if (position !== null) schedule(position, () => !timer.cancelled && callback(...args));
  return timer;
}

function hookedSetInterval(callback: Callback, delay = 0, ...args: unknown[]): unknown {
  const context = timerContext(callback);
  if (!context) return realSetInterval(callback, delay, ...args);
  if (currentMode() === "record") return realSetInterval(recorded(context, delay, () => callback(...args)), delay);
  const timer = new VirtualTimer();
  const tick = (): void => {
    const position = timer.cancelled ? null : replayFired(context, delay);
    if (position === null) return;
    schedule(position, () => {
      if (timer.cancelled) return;
      callback(...args);
      operations.run(context, tick);
    });
  };
  tick();
  return timer;
}

function hookedClearTimeout(timer: unknown): void {
  if (timer instanceof VirtualTimer) timer.cancelled = true;
  else real.clearTimeout(timer as Parameters<typeof clearTimeout>[0]);
}

function hookedClearInterval(timer: unknown): void {
  if (timer instanceof VirtualTimer) timer.cancelled = true;
  else realClearInterval(timer as Parameters<typeof clearInterval>[0]);
}

export function install(): void {
  installDate();
  installPerformance();
  globalThis.setTimeout = hookedSetTimeout as unknown as typeof setTimeout;
  globalThis.setInterval = hookedSetInterval as unknown as typeof setInterval;
  globalThis.clearTimeout = hookedClearTimeout;
  globalThis.clearInterval = hookedClearInterval;
}
