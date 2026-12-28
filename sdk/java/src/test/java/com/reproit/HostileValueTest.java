package com.reproit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.reproit.internal.Json;
import com.reproit.internal.Values;
import java.io.IOException;
import java.math.BigInteger;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Instant;
import java.util.AbstractList;
import java.util.AbstractMap;
import java.util.ArrayList;
import java.util.ConcurrentModificationException;
import java.util.Date;
import java.util.HashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.function.Supplier;
import java.util.stream.Stream;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.MethodSource;

/** The shared table of host values that must never break a live request, and Java's own. */
@Timeout(20)
class HostileValueTest {
    static final class Cycle {
        Cycle self;
    }

    static final class User {
        String name = "u1";
    }

    record BadGetter(String name) {
        @Override
        public String name() {
            throw new IllegalStateException("getter");
        }
    }

    static final class BadSerializer extends AbstractMap<String, Object> {
        @Override
        public Set<Entry<String, Object>> entrySet() {
            throw new IllegalStateException("serializer");
        }
    }

    private static Cycle cycle() {
        Cycle c = new Cycle();
        c.self = c;
        return c;
    }

    private static Object deep() {
        List<Object> deep = new ArrayList<>();
        for (int i = 0; i < 100_000; i++) {
            List<Object> outer = new ArrayList<>(1);
            outer.add(deep);
            deep = outer;
        }
        return deep;
    }

    private static final Map<String, Supplier<Object>> SHARED = Map.ofEntries(
            Map.entry("big_integer", () -> BigInteger.TEN.pow(40)),
            Map.entry("cycle", HostileValueTest::cycle),
            Map.entry("custom_object", User::new),
            Map.entry("throwing_serializer", BadSerializer::new),
            Map.entry("throwing_getter", () -> new BadGetter("x")),
            Map.entry("date", Date::new),
            Map.entry("not_a_number", () -> Double.NaN),
            Map.entry("bytes", () -> new byte[] {0, (byte) 255}),
            Map.entry("function", () -> (Supplier<Integer>) () -> 1),
            Map.entry("deep_nesting", HostileValueTest::deep),
            Map.entry("lone_surrogate", () -> "a\ud800b"),
            Map.entry("pending_async", () -> new CompletableFuture<Integer>()));

    private static final class Endless extends AbstractList<Object> {
        @Override
        public Object get(int index) {
            return "x";
        }

        @Override
        public int size() {
            return Integer.MAX_VALUE;
        }
    }

    private static final class Racing extends AbstractList<Object> {
        @Override
        public Iterator<Object> iterator() {
            throw new ConcurrentModificationException();
        }

        @Override
        public Object get(int index) {
            return null;
        }

        @Override
        public int size() {
            return 1;
        }
    }

    record Recursing(int n) {
        @Override
        public int n() {
            return n() + 1;
        }
    }

    record Failing(Throwable error) {
        @Override
        public Throwable error() {
            throw sneaky(error);
        }

        @SuppressWarnings("unchecked")
        static <E extends Throwable> RuntimeException sneaky(Throwable t) throws E {
            throw (E) t;
        }
    }

    static class BadText {
        @Override
        public String toString() {
            throw new IllegalStateException("toString");
        }
    }

    static Stream<Object[]> shared() throws IOException {
        Path file = Path.of(System.getProperty("reproit.repo"), "sdk/hostile_values.json");
        Map<String, Object> table = Ops.map(Json.parse(Files.readString(file)));
        assertEquals(SHARED.keySet(), Set.copyOf(Ops.list(table.get("cases")).stream()
                .map(c -> (String) Ops.map(c).get("name")).toList()));
        return Ops.list(table.get("cases")).stream().map(c -> new Object[] {
            Ops.map(c).get("name"), Ops.map(c).get("recorded")});
    }

    private static Map<String, Object> roundTrip(Object value) throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            Ops.inOp(() -> {
                Object claims = Reproit.verifyAuth("t", Object.class, t -> value);
                Object read = Reproit.recordValue("v", Object.class, () -> value);
                assertSame(value, claims);
                assertSame(value, read);
                return null;
            });
            // A value that throws InterruptedException leaves the thread interrupted.
            // Its own test asserts the status. Here it must only not end the next op.
            Thread.interrupted();
            // The next op uses the same connection, so the frame did not cost it.
            Ops.inOp(() -> "again");
            Map<String, Object> end = engine.ends(2).get(0);
            assertEquals(1, engine.frames("hello").size());
            engine.lines.forEach(Json::parse);
            return Ops.ticks(end);
        }
    }

    @ParameterizedTest
    @MethodSource("shared")
    void aSharedHostileValueReachesTheAppUnchanged(String name, String recorded) throws Exception {
        Map<String, Object> ticks = roundTrip(SHARED.get(name).get());
        Object auth = Ops.list(ticks.get("auth")).get(0);
        Object value = Ops.list(Ops.map(ticks.get("values")).get("v")).get(0);
        assertTrue(recorded.equals("null") || recorded.equals("json"), recorded);
        if (recorded.equals("null")) {
            assertEquals(null, auth);
            assertTrue(Values.unrecorded(value) != null, "a marker for " + name + ": " + value);
        }
    }

    static Stream<Object> javaValues() {
        Map<Object, Object> objectKeys = new HashMap<>();
        objectKeys.put(new Object(), 1);
        return Stream.of(new Endless(), new Racing(), new Recursing(1),
                new Failing(new InterruptedException()), new Failing(new AssertionError()),
                new BadText() {}, "x".repeat(9_000_000), Stream.of(1), List.of(1).iterator(),
                new Thread(), objectKeys, Double.POSITIVE_INFINITY);
    }

    @ParameterizedTest(name = "{index}")
    @MethodSource("javaValues")
    void aJavaValueReachesTheAppUnchanged(Object value) throws Exception {
        Object recorded = Ops.list(Ops.map(roundTrip(value).get("values")).get("v")).get(0);
        // An empty class is data with no fields.
        if (!(value instanceof BadText)) {
            assertTrue(Values.unrecorded(recorded) != null, String.valueOf(recorded));
        }
    }

    @Test
    void anInterruptStaysWithTheThread() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            Ops.inOp(() -> {
                Reproit.recordValue("v", Object.class,
                        () -> new Failing(new InterruptedException()));
                assertTrue(Thread.interrupted(), "the getter set the interrupt");
                Thread.currentThread().interrupt();
                return null;
            });
            assertTrue(Thread.interrupted());
            // The end of an interrupted request still goes out.
            assertEquals(1, engine.ends(1).size());
        }
    }

    @Test
    void anOutOfMemoryErrorIsNotHidden() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            Error error = new OutOfMemoryError("test");
            Ops.inOp(() -> {
                try {
                    Reproit.recordValue("v", Object.class, () -> new Failing(error));
                    throw new AssertionError("swallowed");
                } catch (OutOfMemoryError e) {
                    assertSame(error, e);
                }
                return null;
            });
            assertEquals(1, engine.ends(1).size());
        }
    }

    @Test
    void aFutureIsRecordedWhenItHasItsResult() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            Ops.inOp(() -> {
                CompletableFuture<Instant> later = new CompletableFuture<>();
                CompletableFuture<Instant> read = Reproit.recordValue(
                        "f", new TypeRef<CompletableFuture<Instant>>() {}, () -> later);
                assertSame(later, read);
                later.complete(Instant.EPOCH);
                return null;
            });
            assertEquals(List.of("1970-01-01T00:00:00Z"),
                    Ops.map(Ops.ticks(engine.end()).get("values")).get("f"));
        }
    }
}
