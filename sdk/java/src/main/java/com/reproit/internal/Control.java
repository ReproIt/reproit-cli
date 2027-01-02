package com.reproit.internal;

import java.io.IOException;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.Function;
import java.util.function.Supplier;

/**
 * The NDJSON client of the engine. Requests share one socket, so each frame carries an id and a
 * pending map hands each reply to the caller that waits for it. Not part of the public API.
 */
public final class Control {
    /** The version that the hello frame sends. It is the version in pom.xml. */
    public static final String SDK_VERSION = "0.5.1";
    /** The reason of a skip frame for a body or frame over its limit. */
    public static final String TOO_LARGE = "too_large";
    /** The reason of a skip frame for a body that cannot be read or encoded. */
    public static final String UNREADABLE = "unreadable";

    // The longest line that the engine reads.
    private static final int MAX_LINE_BYTES = 8 * 1024 * 1024;
    // Past this many unsent bytes, large frames give way to small ones.
    private static final long MAX_BACKLOG_BYTES = 64L * 1024 * 1024;
    private static final int SMALL_LINE_BYTES = 64 * 1024;
    // The engine takes at most 4000 bytes, so it drops a capture with this reason.
    private static final int REFUSED_REASON_CHARS = 4001;
    private static final int REPLAY_CONNECT_MILLIS = 5_000;

    private static volatile Control instance = fromEnvironment(System::getenv);

    private final String address;
    private final Function<String, String> environment;
    private final long recordMillis;
    private final long replayMillis;
    private final Breaker breaker;
    private final AtomicLong nextId = new AtomicLong();
    private final ReentrantLock connecting = new ReentrantLock();
    private final AtomicBoolean jobReplayed = new AtomicBoolean();
    private volatile boolean replay;
    private volatile Link link;

    private Control(Function<String, String> environment, long recordMillis, long replayMillis,
            long cooldownMillis) {
        this.environment = environment;
        this.address = environment.apply("REPROIT_CONTROL");
        this.replay = "replay".equals(environment.apply("REPROIT_MODE"));
        this.recordMillis = recordMillis;
        this.replayMillis = replayMillis;
        this.breaker = new Breaker(cooldownMillis);
    }

    /** A client for the variables that {@code environment} returns. */
    public static Control fromEnvironment(Function<String, String> environment) {
        return new Control(environment, 2_000, 30_000, Breaker.COOLDOWN_MILLIS);
    }

    /** A client with its own deadlines, for tests. */
    public static Control withTimeouts(Function<String, String> environment, long recordMillis,
            long replayMillis, long cooldownMillis) {
        return new Control(environment, recordMillis, replayMillis, cooldownMillis);
    }

    /** The client of this process. */
    public static Control get() {
        return instance;
    }

    /** Points the SDK at another engine. Tests use it. */
    public static void set(Control control) {
        instance = control;
    }

    /** Whether {@code reproit} started this process. Without it the SDK does nothing. */
    public boolean enabled() {
        return address != null && !address.isEmpty();
    }

    /** The mode of the last hello reply, or the environment hint before the first one. */
    public boolean replay() {
        return replay;
    }

    /** A variable of the process, as this client sees it. */
    public String environment(String name) {
        return environment.apply(name);
    }

    /** Record mode runs without a hung engine. Replay never skips, because it fails closed. */
    public boolean skipping() {
        return !replay && breaker.blocks();
    }

    /** True one time: a job replay runs one call as the replayed op. */
    public boolean takeJobReplay() {
        return jobReplayed.compareAndSet(false, true);
    }

    /** Whether a job replay has already run. */
    public boolean jobReplayed() {
        return jobReplayed.get();
    }

    private long budgetMillis() {
        return replay ? replayMillis : recordMillis;
    }

    /** An op that the engine opened: the connection and the reply. */
    record Opened(Link link, Map<?, ?> reply) {}

    /** No usable reply came. */
    static class NoReply extends Exception {
        private static final long serialVersionUID = 1L;

        NoReply(String message) {
            super(message);
        }
    }

    // `frame` runs after the connect, because the hello reply holds the mode.
    Opened open(Supplier<Map<String, Object>> frame) throws NoReply {
        if (replay) {
            return exchange(frame, Breaker.Permit.YES);
        }
        Link seen = link;
        if (seen != null && seen.overdue()) {
            breaker.miss();
        }
        Breaker.Permit permit = breaker.enter();
        if (permit == Breaker.Permit.NO) {
            throw new NoReply("the engine does not answer");
        }
        boolean hung = false;
        try {
            return exchange(frame, permit);
        } catch (Hung e) {
            hung = true;
            throw new NoReply("the engine does not answer");
        } finally {
            breaker.settle(permit, hung);
        }
    }

    private static final class Hung extends NoReply {
        private static final long serialVersionUID = 1L;

        Hung() {
            super("the engine does not answer");
        }
    }

    private Opened exchange(Supplier<Map<String, Object>> frame, Breaker.Permit permit)
            throws NoReply {
        long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(budgetMillis());
        Link current = connection();
        // A socket that is still full after the cooldown answers the probe.
        if (permit == Breaker.Permit.PROBE && current.writing()) {
            throw new Hung();
        }
        Map<String, Object> start = frame.get();
        long id = nextId.incrementAndGet();
        Sent sent = send(current, start, id);
        // A probe must wait, or a silent engine would close the breaker again.
        if (permit == Breaker.Permit.YES && sent.allowed() && current.noWait().fresh()) {
            current.unwaited(id, deadline, sent.reply());
            return new Opened(current, Map.of());
        }
        try {
            return new Opened(current, await(sent.reply(), deadline));
        } catch (Hung e) {
            if (!replay) {
                abandon(start, current);
            }
            throw e;
        } finally {
            current.forget(id);
        }
    }

    // `allowed` says that the queued frame holds `"no_wait":true`.
    private record Sent(CompletableFuture<Map<?, ?>> reply, boolean allowed) {}

    // Queues a start or skip frame. A start that does not fit becomes a skip, which waits.
    private Sent send(Link current, Map<String, Object> frame, long id) throws NoReply {
        boolean start = !replay && "start".equals(frame.get("t"));
        // Ends: the state changes once at most, from allowed to taken back, which is final.
        while (true) {
            Boolean noWait = start ? current.noWait().field() : null;
            if (noWait != null) {
                frame.put("no_wait", noWait);
            }
            byte[] line = encode(frame, id, current);
            if (line == null) {
                byte[] skip = encode(skipOf(frame), id, current);
                if (skip == null) {
                    throw new NoReply("the frame does not encode");
                }
                return new Sent(current.request(skip, id), false);
            }
            if (noWait == null) {
                return new Sent(current.request(line, id, start), false);
            }
            CompletableFuture<Map<?, ?>> reply =
                    current.noWait().queue(noWait, () -> current.request(line, id, true));
            if (reply != null) {
                return new Sent(reply, noWait);
            }
        }
    }

    // The engine can still read this start later. Without an end its op stays open and makes later
    // calls ambiguous.
    private void abandon(Map<String, Object> start, Link current) {
        Map<String, Object> outcome = new LinkedHashMap<>();
        outcome.put("status", 499);
        outcome.put("error", null);
        Map<String, Object> end = new LinkedHashMap<>();
        end.put("t", "end");
        end.put("op", start.get("op"));
        end.put("outcome", outcome);
        byte[] late = encode(end, nextId.incrementAndGet(), current);
        if (late != null) {
            current.send(late);
        }
    }

    private static Map<?, ?> await(CompletableFuture<Map<?, ?>> reply, long deadline)
            throws NoReply {
        Map<?, ?> frame = waitFor(reply, deadline);
        if ("error".equals(frame.get("t"))) {
            throw new NoReply("the engine refused the frame: " + frame.get("message"));
        }
        return frame;
    }

    // An interrupt of the caller is not lost, and it ends the wait.
    private static <T> T waitFor(CompletableFuture<T> future, long deadline) throws NoReply {
        try {
            return future.get(Math.max(0, deadline - System.nanoTime()), TimeUnit.NANOSECONDS);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new NoReply("the thread was interrupted");
        } catch (TimeoutException e) {
            throw new Hung();
        } catch (ExecutionException e) {
            throw new NoReply("the control connection closed");
        }
    }

    // Sends `end` on the connection of its start and waits until it is on the socket, because a
    // signal can end the process as soon as the client has the response. An acknowledged end also
    // waits for the reply, and returns false without one.
    boolean end(Link current, Map<String, Object> end, boolean acknowledged) {
        long id = nextId.incrementAndGet();
        byte[] line = encodeEnd(end, id, current);
        if (line == null) {
            return false;
        }
        long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(budgetMillis());
        // An interrupted request still sends its end.
        boolean interrupted = Thread.interrupted();
        try {
            if (acknowledged) {
                try {
                    return "ok".equals(await(current.request(line, id), deadline).get("t"));
                } finally {
                    current.forget(id);
                }
            }
            CompletableFuture<Boolean> sent = current.send(line);
            return skipping() || waitFor(sent, deadline);
        } catch (Hung e) {
            if (!replay) {
                breaker.trip();
            }
            return false;
        } catch (NoReply e) {
            return false;
        } finally {
            if (interrupted) {
                Thread.currentThread().interrupt();
            }
        }
    }

    // An end that the engine refuses would leave its op open. So an end that does not fit loses its
    // response first, and then its ticks. The last form makes the engine drop the capture.
    private byte[] encodeEnd(Map<String, Object> end, long id, Link current) {
        byte[] full = encode(end, id, current);
        if (full != null) {
            return full;
        }
        Map<?, ?> outcome = (Map<?, ?>) end.get("outcome");
        Map<Object, Object> smaller = new LinkedHashMap<>(outcome);
        smaller.remove("response");
        end.put("outcome", smaller);
        byte[] small = encode(end, id, current);
        if (small != null) {
            return small;
        }
        Map<String, Object> bare = new LinkedHashMap<>();
        bare.put("status", outcome.get("status"));
        bare.put("error", null);
        if (!replay) {
            bare.put("capture_reason", "x".repeat(REFUSED_REASON_CHARS));
        }
        Map<String, Object> last = new LinkedHashMap<>();
        last.put("t", "end");
        last.put("op", end.get("op"));
        last.put("outcome", bare);
        return encode(last, id, current);
    }

    // The op must still open, or its calls go to other ops.
    private static Map<String, Object> skipOf(Map<String, Object> start) {
        Object target = start.get("req") instanceof Map<?, ?> req
                ? req.get("target") : start.get("target");
        Map<String, Object> skip = new LinkedHashMap<>();
        skip.put("t", "skip");
        skip.put("op", start.get("op"));
        skip.put("target", target);
        skip.put("reason", TOO_LARGE);
        return skip;
    }

    // The line of a frame, or null when it is over a limit or does not encode.
    private static byte[] encode(Map<String, Object> frame, long id, Link current) {
        Map<String, Object> numbered = new LinkedHashMap<>();
        numbered.put("id", id);
        numbered.putAll(frame);
        try {
            byte[] line = Json.utf8(Json.write(numbered, MAX_LINE_BYTES) + "\n");
            boolean fits = line.length <= SMALL_LINE_BYTES || (line.length <= MAX_LINE_BYTES
                    && current.backlogBytes() + line.length <= MAX_BACKLOG_BYTES);
            return fits ? line : null;
        } catch (RuntimeException e) {
            // A bad value costs the capture and never the connection, which other ops use.
            return null;
        }
    }

    // One connection at a time. A dead one is replaced on the next call.
    private Link connection() throws NoReply {
        int millis = replay ? REPLAY_CONNECT_MILLIS : (int) recordMillis;
        try {
            if (!connecting.tryLock(millis, TimeUnit.MILLISECONDS)) {
                throw new Hung();
            }
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new NoReply("the thread was interrupted");
        }
        try {
            if (link == null || link.dead()) {
                link = connect(millis);
            }
            return link;
        } finally {
            connecting.unlock();
        }
    }

    private Link connect(int millis) throws NoReply {
        long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(millis);
        Link fresh;
        try {
            int colon = address.lastIndexOf(':');
            String host = address.substring(0, colon).replace("[", "").replace("]", "");
            fresh = Link.connect(host, Integer.parseInt(address.substring(colon + 1)), millis);
        } catch (IOException | RuntimeException e) {
            throw new NoReply("no connection to the engine");
        }
        Map<String, Object> hello = new LinkedHashMap<>();
        hello.put("t", "hello");
        hello.put("sdk", "java");
        hello.put("version", SDK_VERSION);
        long id = nextId.incrementAndGet();
        boolean done = false;
        try {
            Map<?, ?> reply = await(fresh.request(encode(hello, id, fresh), id), deadline);
            replay = "replay".equals(reply.get("mode"));
            done = true;
            return fresh;
        } finally {
            fresh.forget(id);
            if (!done) {
                fresh.close();
            }
        }
    }
}
