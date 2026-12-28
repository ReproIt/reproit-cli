package com.reproit;

import java.util.List;
import java.util.Map;
import java.util.concurrent.Callable;

/** Runs test code inside a job operation and reads the end frame. */
public final class Ops {
    private Ops() {}

    public static <T> T inOp(Callable<T> body) throws Exception {
        return Reproit.runOp("test", String.class, "x", ignored -> body.call());
    }

    @SuppressWarnings("unchecked")
    public static Map<String, Object> map(Object value) {
        return (Map<String, Object>) value;
    }

    @SuppressWarnings("unchecked")
    public static List<Object> list(Object value) {
        return (List<Object>) value;
    }

    public static Map<String, Object> ticks(Map<String, Object> end) {
        return map(end.get("ticks"));
    }

    public static Map<String, Object> outcome(Map<String, Object> end) {
        return map(end.get("outcome"));
    }
}
