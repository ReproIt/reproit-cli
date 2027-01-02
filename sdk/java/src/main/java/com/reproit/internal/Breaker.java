package com.reproit.internal;

/**
 * Stops the wait for an engine that accepts frames and does not answer. One missed deadline opens
 * it for a cooldown, in which requests and jobs run as if the engine were absent. Then one caller
 * probes the engine. Not part of the public API.
 */
public final class Breaker {
    /** How long requests run without Repro It after a missed deadline. */
    public static final long COOLDOWN_MILLIS = 30_000;

    private enum State { CLOSED, OPEN, PROBING }

    private final long cooldownNanos;
    private State state = State.CLOSED;
    private long openUntil;

    Breaker(long cooldownMillis) {
        this.cooldownNanos = cooldownMillis * 1_000_000;
    }

    /** True while a caller must not even prepare a frame. It takes no probe. */
    synchronized boolean blocks() {
        return state == State.PROBING || (state == State.OPEN && System.nanoTime() < openUntil);
    }

    /** Whether the caller can wait for the engine. Each {@code PROBE} or {@code YES} must settle. */
    enum Permit { NO, YES, PROBE }

    synchronized Permit enter() {
        if (state == State.CLOSED) {
            return Permit.YES;
        }
        if (state == State.PROBING || System.nanoTime() < openUntil) {
            return Permit.NO;
        }
        state = State.PROBING;
        return Permit.PROBE;
    }

    // Only the probe changes an open breaker, so callers that still wait from before cannot make
    // the cooldown longer.
    synchronized void settle(Permit permit, boolean hung) {
        if (permit == Permit.PROBE || state == State.CLOSED) {
            if (hung) {
                trip();
            } else {
                state = State.CLOSED;
            }
        }
    }

    // A missed reply that nobody waited for. An open breaker stays as it is, so that an old
    // miss cannot make the cooldown longer.
    synchronized void miss() {
        if (state == State.CLOSED) {
            trip();
        }
    }

    synchronized void trip() {
        state = State.OPEN;
        openUntil = System.nanoTime() + cooldownNanos;
    }
}
