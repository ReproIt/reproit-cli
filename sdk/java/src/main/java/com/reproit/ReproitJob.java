package com.reproit;

import com.reproit.internal.JobRunner;
import com.reproit.internal.Safe;
import java.lang.reflect.Type;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.ConcurrentHashMap;

/**
 * A named background job (a queue message or a cron run) as an operation. Make it with
 * {@link Reproit#job}. A handler error reaches the caller unchanged, so the queue can retry.
 */
public final class ReproitJob<T, R, X extends Throwable> {
    /** The work of a job. */
    @FunctionalInterface
    public interface Handler<T, R, X extends Throwable> {
        R handle(T payload, Map<String, String> metadata) throws X;
    }

    private static final Map<String, ReproitJob<?, ?, ?>> JOBS = new ConcurrentHashMap<>();

    private final String name;
    private final Type type;
    private final Handler<T, R, X> handler;

    private ReproitJob(String name, Type type, Handler<T, R, X> handler) {
        this.name = name;
        this.type = type;
        this.handler = handler;
    }

    static <T, R, X extends Throwable> ReproitJob<T, R, X> register(
            String name, Type type, Handler<T, R, X> handler) {
        ReproitJob<T, R, X> job = new ReproitJob<>(Objects.requireNonNull(name), type, handler);
        JOBS.put(name, job);
        return job;
    }

    static <T, R, X extends Throwable> R runOnce(String name, Type type, T payload,
            Map<String, String> metadata, Handler<T, R, X> handler) throws X {
        Map<String, String> copy = new LinkedHashMap<>(metadata);
        try {
            return JobRunner.<T, R>run(name, type, payload, copy, handler::handle).result();
        } catch (Throwable t) {
            throw rethrow(t);
        }
    }

    // Throws the same object. The handler declares what it can be.
    @SuppressWarnings("unchecked")
    private static <E extends Throwable> RuntimeException rethrow(Throwable t) throws E {
        throw (E) t;
    }

    /** Runs the handler as one op. */
    public R run(T payload) throws X {
        return run(payload, Map.of());
    }

    /** Runs the handler as one op with the metadata of the message, such as its ID. */
    public R run(T payload, Map<String, String> metadata) throws X {
        return runOnce(name, type, payload, metadata, handler);
    }

    /**
     * Call it after the registration and before the queue consumer starts. A queue has nothing to
     * deliver offline, so in the replay of this job it runs the handler with the recorded payload
     * and metadata, then exits: code 0 when the engine has the outcome, also a failed one, and
     * code 1 when the replay cannot run. In every other case it does nothing.
     */
    public void replay() {
        if (!JobRunner.pending(name)) {
            return;
        }
        System.exit(replayCode());
    }

    // The exit code of a replay, without the exit.
    int replayCode() {
        boolean[] started = new boolean[1];
        try {
            boolean acknowledged = JobRunner.<T, R>run(name, type, null, new LinkedHashMap<>(),
                    (payload, metadata) -> {
                        started[0] = true;
                        return handler.handle(payload, metadata);
                    }).acknowledged();
            if (acknowledged) {
                return 0;
            }
            System.err.println("reproit: the engine did not acknowledge the end of job " + name);
            return 1;
        } catch (Throwable t) {
            Safe.check(t);
            // An error of the handler is the outcome, which the engine has.
            if (started[0]) {
                return 0;
            }
            System.err.println("reproit: replay of job " + name + " failed: " + t.getMessage());
            return 1;
        }
    }

    static void replayRegistered() {
        JOBS.values().forEach(ReproitJob::replay);
    }
}
