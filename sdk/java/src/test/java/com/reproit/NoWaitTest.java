package com.reproit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.reproit.internal.Json;
import java.util.List;
import java.util.Map;
import java.util.Set;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;

/** A handler that does not wait for the reply to its start, when the engine allows it. */
@Timeout(30)
class NoWaitTest {
    private static long millis(long from) {
        return (System.nanoTime() - from) / 1_000_000;
    }

    private static String run() throws Exception {
        return Ops.inOp(Reproit::currentOp);
    }

    // The first start waits, and its reply gives the permission.
    private static void allow(FakeEngine engine) throws Exception {
        engine.noWait = true;
        assertNotNull(run());
    }

    private static Object noWaitOfStart(FakeEngine engine, int at) {
        return engine.frames("start").get(at).get("no_wait");
    }

    @Test
    void aGrantedHandlerRunsBeforeTheReplyAndItsFramesStayInOrder() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            engine.use(5_000, 60_000);
            allow(engine);
            engine.silent = Set.of("start");
            long held = System.nanoTime();
            String op = run();
            assertNotNull(op);
            assertTrue(millis(held) < 500, "took " + millis(held));
            engine.ends(2);
            assertFalse(engine.frames("start").get(0).containsKey("no_wait"));
            assertEquals(true, noWaitOfStart(engine, 1));
            List<Object> frames = engine.lines.stream()
                    .map(line -> Ops.map(Json.parse(line)))
                    .filter(frame -> op.equals(frame.get("op")))
                    .map(frame -> frame.get("t"))
                    .toList();
            assertEquals(List.of("start", "end"), frames);
        }
    }

    @Test
    void aSkipHasNoFieldAndWaits() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            engine.use(300, 60_000);
            allow(engine);
            engine.silent = Set.of("skip");
            long held = System.nanoTime();
            Reproit.runOp("big", String.class, "x".repeat(5 << 20), ignored -> 1);
            assertTrue(millis(held) >= 300, "took " + millis(held));
            assertFalse(engine.frames("skip").get(0).containsKey("no_wait"));
        }
    }

    @Test
    void aReplyWithoutThePermissionTakesItBackForGood() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            engine.use(300, 60_000);
            allow(engine);
            engine.noWait = false;
            assertNotNull(run());
            engine.ends(2);
            engine.noWait = true;
            assertNotNull(run());
            assertNotNull(run());
            engine.silent = Set.of("start");
            long held = System.nanoTime();
            assertNull(run());
            assertTrue(millis(held) >= 300, "took " + millis(held));
            assertEquals(true, noWaitOfStart(engine, 1));
            for (int i = 2; i < 5; i++) {
                assertEquals(false, noWaitOfStart(engine, i));
            }
        }
    }

    @Test
    void afterTheLeaseTheHandlerWaitsSoASilentEngineTripsTheBreaker() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            engine.use(300, 60_000);
            allow(engine);
            engine.silent = Set.of("start");
            Thread.sleep(1_100);
            long held = System.nanoTime();
            assertNull(run());
            assertTrue(millis(held) >= 300, "took " + millis(held));
            assertEquals(true, noWaitOfStart(engine, 1));
            long skipped = System.nanoTime();
            assertNull(run());
            assertTrue(millis(skipped) < 100, "the breaker is open");
        }
    }

    @Test
    void anUnwaitedReplyThatNeverComesTripsTheBreaker() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            engine.use(200, 60_000);
            allow(engine);
            engine.silent = Set.of("start");
            assertNotNull(run());
            Thread.sleep(300);
            long held = System.nanoTime();
            assertNull(run());
            assertTrue(millis(held) < 100, "the breaker is open");
            assertEquals(2, engine.frames("start").size());
        }
    }

    @Test
    void aNewConnectionStartsWithoutThePermission() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            allow(engine);
            engine.dropConnections();
            Thread.sleep(100);
            assertNotNull(run());
            assertFalse(engine.frames("start").get(1).containsKey("no_wait"));
        }
    }

    @Test
    void replayNeverSendsTheField() throws Exception {
        try (FakeEngine engine = new FakeEngine("replay")) {
            engine.noWait = true;
            engine.environment.put("REPROIT_REPLAY_JOB", "test");
            engine.environment.put("REPROIT_REPLAY_OP", "op-1");
            engine.payload = "\"x\"";
            assertEquals(0, Reproit.job("test", String.class, (p, m) -> 1).replayCode());
            Map<String, Object> start = engine.frames("start").get(0);
            assertFalse(start.containsKey("no_wait"));
        }
    }
}
