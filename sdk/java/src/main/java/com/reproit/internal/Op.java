package com.reproit.internal;

import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.HexFormat;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.SplittableRandom;
import java.util.UUID;
import java.util.concurrent.ThreadLocalRandom;
import java.util.function.Function;
import java.util.function.Supplier;

/**
 * The operation of one inbound request or job: its IDs, its ticks, and what it must report.
 * Record passes no ticks, replay passes the recorded ones. Not part of the public API.
 */
public final class Op {
    private static final ThreadLocal<Op> CURRENT = new ThreadLocal<>();
    private static final SecureRandom IDS = new SecureRandom();

    private final String id;
    private final String trace;
    private final Map<?, ?> replayTicks;
    private final Lane<Double> clock;
    private final Lane<Double> rand;
    private final Lane<String> uuid;
    private final Lane<Slot> auth;
    private final Map<String, String> env = new LinkedHashMap<>();
    private final Map<String, List<Slot>> values = new LinkedHashMap<>();
    private final Map<String, Integer> served = new LinkedHashMap<>();
    private int valueCount;
    private SplittableRandom prng;
    private Double lastClock;
    private String reason;
    private String unrecorded;

    /** The place of one recorded claim or value, filled when the op ends. */
    public static final class Slot {
        private Supplier<Object> json = () -> null;

        public synchronized void set(Object tree) {
            json = () -> tree;
        }

        /** The value is read when the op ends, for a result that is not there yet. */
        public synchronized void later(Supplier<Object> tree) {
            json = tree;
        }

        synchronized Object get() {
            return json.get();
        }
    }

    Op(String id, String trace, Map<?, ?> replayTicks) {
        this.id = id;
        this.trace = trace;
        this.replayTicks = replayTicks;
        this.clock = new Lane<>(read("clock", n -> ((Number) n).doubleValue()));
        this.rand = new Lane<>(read("rand", n -> ((Number) n).doubleValue()));
        this.uuid = new Lane<>(read("uuid", n -> (String) n));
        this.auth = new Lane<>(read("auth", n -> {
            Slot slot = new Slot();
            slot.set(n);
            return slot;
        }));
    }

    private <T> List<T> read(String name, Function<Object, T> convert) {
        if (replayTicks == null) {
            return null;
        }
        List<T> out = new ArrayList<>();
        if (replayTicks.get(name) instanceof List<?> list) {
            for (Object item : list) {
                out.add(convert.apply(item));
            }
        }
        return out;
    }

    /** The op of this thread, or null. */
    public static Op current() {
        return CURRENT.get();
    }

    /** Puts {@code op} on this thread. Close the scope in a finally block. */
    public static Scope attach(Op op) {
        Op before = CURRENT.get();
        set(op);
        return () -> set(before);
    }

    private static void set(Op op) {
        if (op == null) {
            CURRENT.remove();
        } else {
            CURRENT.set(op);
        }
    }

    /** Restores the op that the thread had before. */
    public interface Scope extends AutoCloseable {
        @Override
        void close();
    }

    public String id() {
        return id;
    }

    public String trace() {
        return trace;
    }

    public boolean replaying() {
        return replayTicks != null;
    }

    /** Lowercase hex from the OS random source: 8 bytes for an op ID, 16 for a trace ID. */
    public static String newId(int bytes) {
        byte[] random = new byte[bytes];
        IDS.nextBytes(random);
        return HexFormat.of().formatHex(random);
    }

    /** Whether an op or trace ID from outside is 1 to 64 characters of {@code [A-Za-z0-9_-]}. */
    public static boolean validId(String id) {
        return id != null && id.matches("[A-Za-z0-9_-]{1,64}");
    }

    // Seeded from the op ID, so a replay past the recorded ticks gives the same values each run.
    private SplittableRandom prng() {
        if (prng == null) {
            long seed = 0xcbf29ce484222325L;
            for (int i = 0; i < id.length(); i++) {
                seed = (seed ^ id.charAt(i)) * 0x100000001b3L;
            }
            prng = new SplittableRandom(seed);
        }
        return prng;
    }

    private static double realClock() {
        java.time.Instant now = java.time.Instant.now();
        return now.getEpochSecond() * 1000.0 + now.getNano() / 1_000_000.0;
    }

    /** Unix milliseconds. A spent clock holds its last value. */
    public synchronized double clock() {
        lastClock = clock.next(Op::realClock, () -> lastClock != null ? lastClock : realClock());
        return lastClock;
    }

    public synchronized double rand() {
        return rand.next(() -> ThreadLocalRandom.current().nextDouble(), () -> prng().nextDouble());
    }

    public synchronized UUID uuid() {
        return UUID.fromString(uuid.next(() -> UUID.randomUUID().toString(), this::seededUuid));
    }

    private String seededUuid() {
        long high = (prng().nextLong() & ~0xf000L) | 0x4000L;
        long low = (prng().nextLong() & 0x3fffffffffffffffL) | 0x8000000000000000L;
        return new UUID(high, low).toString();
    }

    /** A variable as the op saw it. {@code real} reads it now. */
    public synchronized String env(String name, Function<String, String> real) {
        if (replayTicks != null && replayTicks.get("env") instanceof Map<?, ?> recorded
                && recorded.containsKey(name)) {
            return (String) recorded.get(name);
        }
        String value = real.apply(name);
        if (replayTicks == null && env.size() < Lane.MAX_TICKS) {
            env.put(name, value);
        }
        return value;
    }

    /** Record adds an empty place. Replay serves the next claims, empty past the end. */
    public synchronized Slot nextAuth() {
        return auth.next(Slot::new, Slot::new);
    }

    /** The claims of a replay slot. */
    public Object claims(Slot slot) {
        return slot.get();
    }

    public synchronized Slot addValue(String name) {
        Slot slot = new Slot();
        if (valueCount < Lane.MAX_TICKS) {
            valueCount++;
            values.computeIfAbsent(name, n -> new ArrayList<>()).add(slot);
        }
        return slot;
    }

    /** A recorded value of a name in replay. */
    public record Next(Object tree) {}

    /** The next recorded value, or null when the list is spent or the name is unknown. */
    public synchronized Next takeValue(String name) {
        if (!(replayTicks.get("values") instanceof Map<?, ?> all
                && all.get(name) instanceof List<?> list)) {
            return null;
        }
        int at = served.getOrDefault(name, 0);
        if (at >= list.size()) {
            return null;
        }
        served.put(name, at + 1);
        return new Next(list.get(at));
    }

    /** Marks the op to be captured. The first reason wins, cut to 1000 chars. */
    public synchronized void markReason(String why) {
        if (reason != null) {
            return;
        }
        String text = why == null ? "" : why;
        int end = Math.min(text.length(), 1000);
        if (end < text.length() && Character.isHighSurrogate(text.charAt(end - 1))) {
            end--;
        }
        reason = text.substring(0, end);
    }

    /** In replay, the app read a value that the capture does not hold. */
    public synchronized void markUnrecorded(String why) {
        if (unrecorded == null) {
            unrecorded = why;
        }
    }

    synchronized String reason() {
        return reason;
    }

    synchronized String unrecorded() {
        return unrecorded;
    }

    // The ticks of the end frame. Replay sends none.
    synchronized Map<String, Object> ticks() {
        Map<String, Object> ticks = new LinkedHashMap<>();
        if (replaying()) {
            return ticks;
        }
        ticks.put("clock", new ArrayList<>(clock.recorded()));
        ticks.put("rand", new ArrayList<>(rand.recorded()));
        ticks.put("uuid", new ArrayList<>(uuid.recorded()));
        ticks.put("env", new LinkedHashMap<>(env));
        if (!auth.recorded().isEmpty()) {
            ticks.put("auth", slots(auth.recorded()));
        }
        if (!values.isEmpty()) {
            Map<String, Object> named = new LinkedHashMap<>();
            values.forEach((name, list) -> named.put(name, slots(list)));
            ticks.put("values", named);
        }
        return ticks;
    }

    private static List<Object> slots(List<Slot> slots) {
        List<Object> out = new ArrayList<>(slots.size());
        for (Slot slot : slots) {
            out.add(slot.get());
        }
        return out;
    }
}
