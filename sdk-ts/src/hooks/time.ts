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
  journalCleared,
  type OpContext,
  operations,
  outsideOperationInReplay,
  real,
  recordEffect,
  recordPending,
  type Started,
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
function recorded(context: OpContext, delay: number, started: () => Started | undefined, callback: () => void): () => void {
  return () => {
    recordEffect(context, timerCall(delay), { ok: { fired: true } }, started());
    callback();
  };
}

type Callback = (...args: unknown[]) => void;

/** Record mode: the start of each timer that waits, so a clear ends it
 * (decision 240). */
const waiting = new WeakMap<object, Started | undefined>();

/** Ends a recorded timer that is cleared. */
function cleared(timer: unknown): void {
  if (typeof timer !== "object" || timer === null || !waiting.has(timer)) return;
  journalCleared(waiting.get(timer));
  waiting.delete(timer);
}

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
    const started = recordPending(context, timerCall(delay));
    const timer: NodeJS.Timeout = real.setTimeout(
      recorded(context, delay, () => started, () => {
        waiting.delete(timer);
        callback(...args);
      }),
      delay,
    );
    waiting.set(timer, started);
    return timer;
  }
  const timer = new VirtualTimer();
  const position = replayFired(context, delay);
  if (position !== null) schedule(position, () => !timer.cancelled && callback(...args));
  return timer;
}

function hookedSetInterval(callback: Callback, delay = 0, ...args: unknown[]): unknown {
  const context = timerContext(callback);
  if (!context) return realSetInterval(callback, delay, ...args);
  if (currentMode() === "record") {
    // Each tick waits for the next one, so a crash leaves the next one pending.
    let started = recordPending(context, timerCall(delay));
    const timer = realSetInterval(
      recorded(context, delay, () => started, () => {
        started = recordPending(context, timerCall(delay));
        waiting.set(timer, started);
        callback(...args);
      }),
      delay,
    );
    waiting.set(timer, started);
    return timer;
  }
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

/** Replay: each signal that `AbortSignal.timeout` made in an operation. It
 * aborts only when a call pending at the crash waits on it, on a virtual
 * timer, so the CLI decides whether it fires before the crash (decision
 * 240). Record mode does not record these timers, so replay asks for none
 * otherwise. */
const timeoutSignals = new WeakMap<AbortSignal, { controller: AbortController; ms: number }>();

/** Replay: starts the timer of a signal from `AbortSignal.timeout`. */
export function armTimeout(signal: AbortSignal): void {
  const found = timeoutSignals.get(signal);
  if (!found) return;
  timeoutSignals.delete(signal);
  const reason = (): DOMException => new DOMException("The operation was aborted due to timeout", "TimeoutError");
  hookedSetTimeout(() => found.controller.abort(reason()), found.ms);
}

function installAbortTimeout(): void {
  const realTimeout = AbortSignal.timeout.bind(AbortSignal);
  AbortSignal.timeout = (ms: number): AbortSignal => {
    // The real one checks the delay and throws as Node.js does.
    if (!current() || typeof ms !== "number" || !(ms >= 0)) return realTimeout(ms);
    const controller = new AbortController();
    timeoutSignals.set(controller.signal, { controller, ms });
    return controller.signal;
  };
}

function hookedClearTimeout(timer: unknown): void {
  if (timer instanceof VirtualTimer) timer.cancelled = true;
  else {
    cleared(timer);
    real.clearTimeout(timer as Parameters<typeof clearTimeout>[0]);
  }
}

function hookedClearInterval(timer: unknown): void {
  if (timer instanceof VirtualTimer) timer.cancelled = true;
  else {
    cleared(timer);
    realClearInterval(timer as Parameters<typeof clearInterval>[0]);
  }
}

export function install(): void {
  installDate();
  installPerformance();
  globalThis.setTimeout = hookedSetTimeout as unknown as typeof setTimeout;
  globalThis.setInterval = hookedSetInterval as unknown as typeof setInterval;
  globalThis.clearTimeout = hookedClearTimeout;
  globalThis.clearInterval = hookedClearInterval;
  if (currentMode() === "replay") installAbortTimeout();
}
