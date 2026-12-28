package com.reproit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.reproit.internal.Json;
import java.math.BigDecimal;
import java.math.BigInteger;
import java.time.Instant;
import java.util.List;
import java.util.Map;
import java.util.Random;
import java.util.Set;
import java.util.UUID;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;

/** Ticks, values, and claims: what record sends is what replay gives back. */
@Timeout(20)
class ReplayTest {
    record Order(long id, BigDecimal total, List<String> items, Instant at, Kind kind) {}

    enum Kind { NEW, PAID }

    static final class Flags {
        private boolean beta;
        private int limit;
        private Map<String, Integer> weights;

        private Flags() {}

        Flags(boolean beta, int limit, Map<String, Integer> weights) {
            this.beta = beta;
            this.limit = limit;
            this.weights = weights;
        }
    }

    private static final Order ORDER = new Order(7, new BigDecimal("12.30"), List.of("a"),
            Instant.parse("2026-01-02T03:04:05.006Z"), Kind.PAID);

    private record Seen(Instant now, double first, double second, int number, UUID uuid,
            String env, Order order, Flags flags, BigInteger big, List<Order> orders, long claims,
            String captured) {}

    private static Seen read() throws Exception {
        Random random = Reproit.random();
        return new Seen(Reproit.now(), Reproit.nextDouble(), Reproit.nextDouble(),
                random.nextInt(1000), Reproit.newUuid(), Reproit.env("REGION"),
                Reproit.recordValue("order", Order.class, () -> ORDER),
                Reproit.recordValue("flags", Flags.class,
                        () -> new Flags(true, 3, Map.of("a", 2))),
                Reproit.recordValue("big", BigInteger.class, () -> BigInteger.TEN.pow(30)),
                Reproit.recordValue("orders", new TypeRef<List<Order>>() {},
                        () -> List.of(ORDER)),
                Reproit.verifyAuth("token", Long.class, t -> 42L),
                Reproit.currentOp());
    }

    @Test
    void replayGivesBackWhatRecordRead() throws Exception {
        Map<String, Object> ticks;
        Seen recorded;
        try (FakeEngine engine = new FakeEngine()) {
            engine.environment.put("REGION", "eu");
            recorded = Ops.inOp(ReplayTest::read);
            ticks = Ops.ticks(engine.end());
        }
        assertEquals(16, recorded.captured().length());
        try (FakeEngine engine = new FakeEngine("replay")) {
            engine.environment.put("REGION", "us");
            engine.environment.put("REPROIT_REPLAY_JOB", "test");
            engine.environment.put("REPROIT_REPLAY_OP", "op-1");
            engine.ticks = ticks;
            engine.payload = "\"x\"";
            Seen replayed = Ops.inOp(ReplayTest::read);
            assertEquals(recorded.now(), replayed.now());
            assertEquals(recorded.first(), replayed.first());
            assertEquals(recorded.second(), replayed.second());
            assertEquals(recorded.number(), replayed.number());
            assertEquals(recorded.uuid(), replayed.uuid());
            assertEquals("eu", replayed.env());
            assertEquals(ORDER, replayed.order());
            assertEquals(3, replayed.flags().limit);
            assertTrue(replayed.flags().beta);
            assertEquals(Map.of("a", 2), replayed.flags().weights);
            assertEquals(BigInteger.TEN.pow(30), replayed.big());
            assertEquals(List.of(ORDER), replayed.orders());
            assertEquals(42L, replayed.claims());
            assertEquals("op-1", replayed.captured());
            assertEquals(Map.of(), Ops.ticks(engine.end()));
        }
    }

    @Test
    void aSpentListHoldsTheClockAndRepeatsFromTheOpId() throws Exception {
        AtomicReference<String> first = new AtomicReference<>();
        for (int run = 0; run < 2; run++) {
            try (FakeEngine engine = new FakeEngine("replay")) {
                engine.environment.put("REPROIT_REPLAY_JOB", "test");
                engine.environment.put("REPROIT_REPLAY_OP", "op-9");
                engine.ticks = Map.of("clock", List.of(1000.5));
                engine.payload = "\"x\"";
                String seen = Ops.inOp(() -> Reproit.now() + " " + Reproit.now() + " "
                        + Reproit.nextDouble() + " " + Reproit.newUuid());
                assertTrue(seen.startsWith(
                        "1970-01-01T00:00:01.000500Z 1970-01-01T00:00:01.000500Z "), seen);
                if (first.getAndSet(seen) != null) {
                    assertEquals(first.get(), seen);
                }
            }
        }
    }

    @Test
    void aValueThatWasNotRecordedIsReadLiveAndMarksTheReplay() throws Exception {
        try (FakeEngine engine = new FakeEngine("replay")) {
            engine.environment.put("REPROIT_REPLAY_JOB", "test");
            engine.environment.put("REPROIT_REPLAY_OP", "op-1");
            engine.payload = "\"x\"";
            engine.ticks = Ops.map(Json.parse("""
                    {"values":{"v":[{"reproit_unrecorded":"it holds itself"}],
                               "n":["text",null]},"auth":[null,"text"]}"""));
            Ops.inOp(() -> {
                assertEquals(1, Reproit.recordValue("v", Integer.class, () -> 1));
                assertEquals(2, Reproit.recordValue("n", Integer.class, () -> 2));
                assertEquals(null, Reproit.recordValue("n", Integer.class, () -> 3));
                assertEquals(4, Reproit.recordValue("n", Integer.class, () -> 4));
                assertThrows(AuthReplayException.class,
                        () -> Reproit.verifyAuth("t", String.class, t -> "live"));
                assertThrows(AuthReplayException.class,
                        () -> Reproit.verifyAuth("t", Integer.class, t -> 1));
                assertThrows(AuthReplayException.class,
                        () -> Reproit.verifyAuth("t", Integer.class, t -> 1));
                return null;
            });
            String why = (String) Ops.outcome(engine.end()).get("unrecorded");
            assertTrue(why.startsWith("the value \"v\" was not recorded"), why);
        }
    }

    @Test
    void namesOfTheSdkAndBadNamesAreNotRecorded() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            Ops.inOp(() -> {
                for (String name : Set.of("reproit:x", "", "a\nb", "é".repeat(129))) {
                    assertEquals(1, Reproit.recordValue(name, Integer.class, () -> 1));
                }
                return Reproit.recordValue("é".repeat(128), Integer.class, () -> 1);
            });
            assertEquals(Set.of("é".repeat(128)),
                    Ops.map(Ops.ticks(engine.end()).get("values")).keySet());
        }
    }

    @Test
    void theFirstReasonWinsAndIsCutBetweenCharacters() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            Ops.inOp(() -> {
                Reproit.assertCondition(true, "not this");
                Reproit.assertCondition(false, "a".repeat(999) + "\ud83d\ude00 more");
                Reproit.unreachable("second");
                return null;
            });
            assertEquals("a".repeat(999), Ops.outcome(engine.end()).get("capture_reason"));
        }
        Reproit.captureNow("outside an op");
        Reproit.assertCondition(false, null);
    }

    @Test
    void outsideAnOpNothingChanges() {
        assertEquals(null, Reproit.currentOp());
        assertEquals("SELECT 1", Reproit.tagSql("SELECT 1"));
        assertEquals(System.getenv("PATH"), Reproit.env("PATH"));
        assertEquals(5, Reproit.recordValue("v", Integer.class, () -> 5));
        assertEquals(6, Reproit.verifyAuth("t", Integer.class, t -> 6));
    }
}
