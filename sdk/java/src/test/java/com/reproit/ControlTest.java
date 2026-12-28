package com.reproit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assertions.assertThrows;

import com.reproit.internal.Control;
import com.reproit.internal.Hosts;
import java.io.IOException;
import java.net.URI;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;

/** The control connection, the circuit breaker, jobs, and the op on other threads. */
@Timeout(30)
class ControlTest {
    private static long millis(long from) {
        return (System.nanoTime() - from) / 1_000_000;
    }

    @Test
    void theHelloSendsTheSdkAndTheVersionOfThePom() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            Ops.inOp(() -> 1);
            Map<String, Object> hello = engine.frames("hello").get(0);
            assertEquals("java", hello.get("sdk"));
            assertEquals(Control.SDK_VERSION, hello.get("version"));
            String pom = Files.readString(Path.of("pom.xml"));
            assertTrue(pom.contains("<artifactId>reproit</artifactId>\n  <version>"
                    + Control.SDK_VERSION + "</version>"), "pom.xml has another version");
        }
    }

    @Test
    void aJobSendsItsFramesAndItsErrorReachesTheCallerUnchanged() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            engine.captureResponse = true;
            var job = Reproit.job("price", Integer.class,
                    (Integer id, Map<String, String> meta) -> {
                        if (id < 0) {
                            throw new IOException("negative");
                        }
                        return Map.of("id", id);
                    });
            assertEquals(Map.of("id", 7), job.run(7, Map.of("id", "m1")));
            IOException error = assertThrows(IOException.class, () -> job.run(-1));
            assertEquals("negative", error.getMessage());
            List<Map<String, Object>> ends = engine.ends(2);
            Map<String, Object> req = Ops.map(engine.frames("start").get(0).get("req"));
            assertEquals("JOB", req.get("method"));
            assertEquals("/price", req.get("target"));
            assertEquals(List.of(List.of("id", "m1")), req.get("headers"));
            assertEquals(Map.of("text", "7"), req.get("body"));
            assertEquals(200L, Ops.outcome(ends.get(0)).get("status"));
            assertEquals(Map.of("text", "{\"id\":7}"),
                    Ops.map(Ops.outcome(ends.get(0)).get("response")).get("body"));
            Map<String, Object> failed = Ops.map(Ops.outcome(ends.get(1)).get("error"));
            assertEquals("java.io.IOException", failed.get("kind"));
            assertTrue(((String) failed.get("frame")).startsWith("com/reproit/ControlTest.java:"));
        }
    }

    @Test
    void aPayloadThatIsNotJsonOrIsTooLargeSkips() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            assertEquals(1, (int) Reproit.runOp("a", Object.class, new Thread(), x -> 1));
            assertEquals(2, (int) Reproit.runOp("b", String.class, "x".repeat(5 << 20), x -> 2));
            // Inside another op, that op keeps the calls.
            Ops.inOp(() -> Reproit.runOp("c", Object.class, new Thread(), x -> 3));
            List<Map<String, Object>> skips = engine.frames("skip");
            assertEquals(List.of("unreadable", "too_large"),
                    skips.stream().map(s -> s.get("reason")).toList());
        }
    }

    @Test
    void replayOfAJobRunsItOnceWithTheRecordedPayload() throws Exception {
        try (FakeEngine engine = new FakeEngine("replay")) {
            engine.environment.put("REPROIT_REPLAY_JOB", "sum");
            engine.environment.put("REPROIT_REPLAY_OP", "op-1");
            engine.payload = "[1,2]";
            engine.metadata = List.of(List.of("id", "9"));
            List<String> seen = new ArrayList<>();
            var job = Reproit.job("sum", new TypeRef<List<Integer>>() {},
                    (items, meta) -> {
                        seen.add(items + " " + meta + " " + Reproit.currentOp());
                        throw new IllegalStateException("outcome");
                    });
            assertEquals(0, job.replayCode(), "a failed job is still an outcome");
            job.replay();
            assertEquals(List.of("[1, 2] {id=9} op-1"), seen);
            assertEquals(500L, Ops.outcome(engine.end()).get("status"));
        }
    }

    @Test
    void replayFailsClosedWithoutTicksOrPayload() throws Exception {
        try (FakeEngine engine = new FakeEngine("replay")) {
            engine.environment.put("REPROIT_REPLAY_JOB", "closed");
            engine.environment.put("REPROIT_REPLAY_OP", "op-1");
            var job = Reproit.job("closed", String.class, (p, m) -> {
                throw new AssertionError("ran with a live payload");
            });
            assertEquals(1, job.replayCode());
            assertEquals(0, engine.frames("end").size());
        }
    }

    @Test
    void anEngineThatHangsIsSkippedUntilTheCooldownEnds() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            engine.use(300, 500);
            engine.silent = Set.of("start");
            long first = System.nanoTime();
            assertEquals(null, Ops.inOp(Reproit::currentOp));
            assertTrue(millis(first) >= 300 && millis(first) < 2000);
            // The op whose start timed out still gets an end, so it does not stay open.
            assertEquals(499L, Ops.outcome(engine.ends(1).get(0)).get("status"));
            long skipped = System.nanoTime();
            assertEquals(null, Ops.inOp(Reproit::currentOp));
            assertTrue(millis(skipped) < 100, "the breaker is open");
            engine.silent = Set.of();
            Thread.sleep(600);
            assertTrue(Ops.inOp(Reproit::currentOp) != null, "the probe opens it again");
        }
    }

    @Test
    void anEngineThatStopsReadingCannotStallRequests() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            engine.use(300, 60_000);
            engine.deaf = true;
            String big = "x".repeat(3 << 20);
            long start = System.nanoTime();
            for (int i = 0; i < 40; i++) {
                assertEquals(1, (int) Reproit.runOp("big", String.class, big, x -> 1));
            }
            assertTrue(millis(start) < 5000, "took " + millis(start));
            engine.deaf = false;
        }
    }

    @Test
    void anAbsentEngineAndGarbageRepliesFailOpen() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            engine.environment.put("REPROIT_CONTROL", "127.0.0.1:1");
            engine.use();
            assertEquals(1, Ops.inOp(() -> 1));
            engine.environment.put("REPROIT_CONTROL", "nonsense");
            engine.use();
            assertEquals(1, Ops.inOp(() -> 1));
            engine.environment.put("REPROIT_CONTROL", engine.address());
            engine.garbage = "{{{";
            engine.use(200, 100);
            assertEquals(1, Ops.inOp(() -> 1));
        }
    }

    @Test
    void aLostConnectionIsMadeAgain() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            Ops.inOp(() -> 1);
            engine.dropConnections();
            Thread.sleep(100);
            assertTrue(Ops.inOp(Reproit::currentOp) != null);
            assertEquals(2, engine.frames("hello").size());
        }
    }

    @Test
    void concurrentOpsStayApartAndPoolThreadsStayClean() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            ExecutorService pool = Executors.newFixedThreadPool(4);
            ExecutorService other = Executors.newFixedThreadPool(4);
            ExecutorService carried = Reproit.executorService(other);
            List<Future<Boolean>> results = new ArrayList<>();
            for (int i = 0; i < 200; i++) {
                results.add(pool.submit(() -> Ops.inOp(() -> {
                    String op = Reproit.currentOp();
                    Reproit.recordValue("op", String.class, () -> op);
                    return op.equals(carried.submit(Reproit::currentOp).get())
                            && op.equals(Reproit.currentOp());
                })));
            }
            for (Future<Boolean> result : results) {
                assertTrue(result.get());
            }
            for (Map<String, Object> end : engine.ends(200)) {
                assertEquals(List.of(end.get("op")),
                        Ops.map(Ops.ticks(end).get("values")).get("op"));
            }
            for (int i = 0; i < 16; i++) {
                assertEquals(null, pool.submit(Reproit::currentOp).get());
            }
            pool.shutdown();
            other.shutdown();
        }
    }

    @Test
    void theOpGoesWithWrappedTasksAndNothingElse() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            ExecutorService pool = Executors.newSingleThreadExecutor();
            Ops.inOp(() -> {
                String op = Reproit.currentOp();
                assertEquals(op, Reproit.executorService(pool).submit(Reproit::currentOp).get());
                assertEquals(op, CompletableFuture.supplyAsync(Reproit::currentOp,
                        Reproit.executor(pool)).get());
                assertEquals(op, CompletableFuture.supplyAsync(
                        Reproit.wrapSupplier(Reproit::currentOp), pool)
                        .thenApplyAsync(Reproit.wrapFunction(
                                before -> before.equals(Reproit.currentOp()) ? before : null))
                        .get());
                assertEquals(op, pool.submit(Reproit.wrapCallable(Reproit::currentOp)).get());
                assertEquals(null, pool.submit(Reproit::currentOp).get());
                IllegalStateException bug = new IllegalStateException("bug");
                Runnable failing = Reproit.wrap(() -> {
                    throw bug;
                });
                assertSame(bug, assertThrows(IllegalStateException.class, failing::run));
                assertEquals(op, Reproit.currentOp());
                return null;
            });
            pool.shutdown();
        }
    }

    @Test
    void outboundHeadersFollowTheInternalHosts() throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            engine.environment.put("REPROIT_INTERNAL_HOSTS",
                    "Billing, pay:8443 ,[::1]:8001,api.example.com:443");
            Ops.inOp(() -> {
                String op = Reproit.currentOp();
                for (String url : List.of("http://billing/x", "http://billing:81/",
                        "https://pay:8443", "http://[::1]:8001/", "https://api.example.com/")) {
                    Map<String, String> headers = Reproit.outboundHeaders(URI.create(url));
                    assertEquals(op, headers.get(Hosts.PARENT_HEADER), url);
                    assertEquals(32, headers.get(Hosts.TRACE_HEADER).length(), url);
                }
                for (String url : List.of("http://pay/", "http://[::1]:8002/", "http://other/",
                        "http://api.example.com/")) {
                    assertEquals(Map.of(Hosts.OP_HEADER, op),
                            Reproit.outboundHeaders(URI.create(url)), url);
                }
                return null;
            });
        }
    }
}
