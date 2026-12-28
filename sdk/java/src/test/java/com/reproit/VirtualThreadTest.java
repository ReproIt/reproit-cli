package com.reproit;

import static org.junit.jupiter.api.Assertions.assertEquals;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.condition.EnabledForJreRange;
import org.junit.jupiter.api.condition.JRE;

/** Run with {@code -Dtest.jvm} set to a Java 21 or later binary. Java 17 has no virtual threads. */
@Timeout(60)
@EnabledForJreRange(min = JRE.JAVA_21)
class VirtualThreadTest {
    @Test
    void eachVirtualThreadHasItsOwnOp() throws Exception {
        // The build targets Java 17, so the method of Java 21 is found at run time.
        ExecutorService threads = (ExecutorService) Executors.class
                .getMethod("newVirtualThreadPerTaskExecutor").invoke(null);
        try (FakeEngine engine = new FakeEngine()) {
            List<Future<?>> results = new ArrayList<>();
            for (int i = 0; i < 500; i++) {
                results.add(threads.submit(() -> Ops.inOp(() -> {
                    String op = Reproit.currentOp();
                    Thread.sleep(5);
                    Reproit.recordValue("op", String.class, () -> op);
                    return null;
                })));
            }
            for (Future<?> result : results) {
                result.get();
            }
            for (Map<String, Object> end : engine.ends(500)) {
                assertEquals(List.of(end.get("op")),
                        Ops.map(Ops.ticks(end).get("values")).get("op"));
            }
            assertEquals(500, engine.frames("end").size());
        } finally {
            threads.shutdown();
        }
    }
}
