package com.reproit.internal;

import java.util.Map;
import java.util.Queue;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.LongConsumer;
import java.util.function.Supplier;

/**
 * The permission of one connection to run a handler before the engine answers its start, and the
 * replies that no caller waits for. Not part of the public API.
 */
final class NoWait {
    // An engine that stops answering is found after this time, because the next handler waits.
    private static final long LEASE_NANOS = TimeUnit.SECONDS.toNanos(1);

    private enum State { NONE, ALLOWED, TAKEN_BACK }

    private record Unwaited(long id, long deadline, CompletableFuture<?> reply) {}

    private final ReentrantLock order = new ReentrantLock();
    private final Queue<Unwaited> unwaited = new ConcurrentLinkedQueue<>();
    private volatile State state = State.NONE;
    private volatile long allowedAtNanos;

    // The `no_wait` field of the next start, or null to leave it out.
    Boolean field() {
        State now = state;
        return now == State.NONE ? null : now == State.ALLOWED;
    }

    boolean fresh() {
        return state == State.ALLOWED && System.nanoTime() - allowedAtNanos <= LEASE_NANOS;
    }

    // The reply to a start. Only the reader thread calls it, so the replies apply in order.
    Map<?, ?> replied(Map<?, ?> reply) {
        if ("ok".equals(reply.get("t")) && state != State.TAKEN_BACK) {
            if (Boolean.TRUE.equals(reply.get("no_wait"))) {
                allowedAtNanos = System.nanoTime();
                state = State.ALLOWED;
            } else if (state == State.ALLOWED) {
                state = State.TAKEN_BACK;
            }
        }
        return reply;
    }

    // Queues a start with the field `want`, or returns null when the state no longer gives it. The
    // engine relies on the order: no start that says true comes after one that says false. So a
    // start that says false also waits for a start that is in the queue call with true.
    <T> T queue(boolean want, Supplier<T> queue) {
        order.lock();
        try {
            return (state == State.ALLOWED) == want ? queue.get() : null;
        } finally {
            order.unlock();
        }
    }

    void unwaited(long id, long deadline, CompletableFuture<?> reply) {
        unwaited.add(new Unwaited(id, deadline, reply));
    }

    // Drops the replies that came or are late, and says whether one was late. The engine answers
    // in order, so the oldest is first and no timer is necessary.
    boolean overdue(LongConsumer forget) {
        boolean late = false;
        for (Unwaited head = unwaited.peek(); head != null; head = unwaited.peek()) {
            boolean answered = head.reply().isDone();
            if (!answered && System.nanoTime() - head.deadline() < 0) {
                break;
            }
            // Only the caller that removes the entry counts it.
            if (unwaited.remove(head) && !answered) {
                forget.accept(head.id());
                late = true;
            }
        }
        return late;
    }
}
