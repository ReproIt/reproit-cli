package com.reproit;

import com.reproit.internal.Control;
import com.reproit.internal.Hooks;
import com.reproit.internal.Hosts;
import com.reproit.internal.Op;
import com.reproit.internal.Values;
import java.lang.reflect.Type;
import java.net.URI;
import java.time.Clock;
import java.time.Instant;
import java.time.ZoneId;
import java.time.ZoneOffset;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Random;
import java.util.UUID;
import java.util.concurrent.AbstractExecutorService;
import java.util.concurrent.Callable;
import java.util.concurrent.Executor;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.TimeUnit;
import java.util.function.Function;
import java.util.function.Supplier;

/**
 * Deterministic sources and tags for code that runs inside a request or job operation. Outside an
 * operation, each method gives the real value and records nothing.
 */
public final class Reproit {
    private Reproit() {}

    /** The op ID of the current request or job, or null outside an operation. */
    public static String currentOp() {
        Op op = Op.current();
        return op == null ? null : op.id();
    }

    /** {@code /*reproit:op*}{@code / sql} inside an operation, and {@code sql} unchanged outside. */
    public static String tagSql(String sql) {
        Op op = Op.current();
        return op == null || sql == null || sql.startsWith("/*reproit:")
                ? sql : "/*reproit:" + op.id() + "*/ " + sql;
    }

    /**
     * The headers of an outbound call to {@code uri}: {@code x-reproit-op} inside an operation,
     * and the trace headers for a host of {@code REPROIT_INTERNAL_HOSTS}. Empty outside.
     */
    public static Map<String, String> outboundHeaders(URI uri) {
        return Hosts.headers(uri);
    }

    // ---- Clock, random, UUID, and environment ----

    /** The current time, recorded and replayed inside an operation. */
    public static Instant now() {
        Op op = Op.current();
        if (op == null) {
            return Instant.now();
        }
        double millis = op.clock();
        long whole = (long) Math.floor(millis);
        return Instant.ofEpochMilli(whole).plusNanos(Math.round((millis - whole) * 1_000_000));
    }

    /** {@link #now} as Unix milliseconds. */
    public static long currentTimeMillis() {
        return now().toEpochMilli();
    }

    /** A UTC {@link Clock} that reads {@link #now}. */
    public static Clock clock() {
        return new ReproitClock(ZoneOffset.UTC);
    }

    private static final class ReproitClock extends Clock {
        private final ZoneId zone;

        ReproitClock(ZoneId zone) {
            this.zone = zone;
        }

        @Override
        public ZoneId getZone() {
            return zone;
        }

        @Override
        public Clock withZone(ZoneId other) {
            return new ReproitClock(other);
        }

        @Override
        public Instant instant() {
            return Reproit.now();
        }
    }

    /** A version 4 UUID, recorded and replayed inside an operation. */
    public static UUID newUuid() {
        Op op = Op.current();
        return op == null ? UUID.randomUUID() : op.uuid();
    }

    /** A value in {@code [0, 1)}, recorded and replayed inside an operation. */
    public static double nextDouble() {
        Op op = Op.current();
        return op == null ? ThreadLocalRandom.current().nextDouble() : op.rand();
    }

    /**
     * A {@link Random} whose values come from {@link #nextDouble}. It is not a source of secrets.
     * Each {@code long} takes two recorded values.
     */
    public static Random random() {
        return new ReproitRandom();
    }

    private static final class ReproitRandom extends Random {
        private static final long serialVersionUID = 1L;

        @Override
        protected int next(int bits) {
            return (int) (long) (Reproit.nextDouble() * (1L << bits));
        }

        @Override
        public double nextDouble() {
            return Reproit.nextDouble();
        }
    }

    /**
     * An environment variable, recorded and replayed inside an operation. Do not read a secret
     * with it: the value is stored as it is.
     */
    public static String env(String name) {
        Op op = Op.current();
        return op == null ? System.getenv(name) : op.env(name, Control.get()::environment);
    }

    // ---- Recorded values and auth ----

    /**
     * Records what {@code fn} reads from in-memory state, such as a cache or a flag map. Replay
     * returns the next value recorded under {@code name} without calling {@code fn}. It calls
     * {@code fn} when the list is spent or the value does not fit {@code type}. Outside an
     * operation it only calls {@code fn}.
     */
    public static <T, X extends Throwable> T recordValue(
            String name, Class<T> type, ThrowingSupplier<? extends T, X> fn) throws X {
        return value(name, type, fn);
    }

    /** {@link #recordValue(String, Class, ThrowingSupplier)} for a generic type. */
    public static <T, X extends Throwable> T recordValue(
            String name, TypeRef<T> type, ThrowingSupplier<? extends T, X> fn) throws X {
        return value(name, type.type(), fn);
    }

    @SuppressWarnings("unchecked")
    private static <T, X extends Throwable> T value(
            String name, Type type, ThrowingSupplier<? extends T, X> fn) throws X {
        Op op = Op.current();
        if (op == null || !Hooks.validName(name)) {
            return fn.get();
        }
        if (op.replaying()) {
            Op.Next next = op.takeValue(name);
            if (next == null) {
                return fn.get();
            }
            String why = Values.unrecorded(next.tree());
            if (why != null) {
                String message = "the value \"" + name + "\" was not recorded, because " + why
                        + ". Replay read it live, so this replay cannot show a fix. Give it with"
                        + " --value";
                System.err.println("reproit: " + message + ".");
                op.markUnrecorded(message);
                return fn.get();
            }
            Hooks.Served served = Hooks.serve(next.tree(), type);
            return served == null ? fn.get() : (T) served.value();
        }
        T result = fn.get();
        Hooks.record(result, op.addValue(name), name);
        return result;
    }

    /**
     * Verifies a token and records only the claims, never the token. Replay returns the recorded
     * claims and does not call {@code verify}, so an expired token replays. Replay throws
     * {@link AuthReplayException} when the recorded check failed, or the claims do not fit.
     */
    public static <T, X extends Throwable> T verifyAuth(
            String token, Class<T> type, ThrowingFunction<String, ? extends T, X> verify) throws X {
        return auth(token, type, verify);
    }

    /** {@link #verifyAuth(String, Class, ThrowingFunction)} for a generic type. */
    public static <T, X extends Throwable> T verifyAuth(String token, TypeRef<T> type,
            ThrowingFunction<String, ? extends T, X> verify) throws X {
        return auth(token, type.type(), verify);
    }

    @SuppressWarnings("unchecked")
    private static <T, X extends Throwable> T auth(
            String token, Type type, ThrowingFunction<String, ? extends T, X> verify) throws X {
        Op op = Op.current();
        if (op == null) {
            return verify.apply(token);
        }
        if (op.replaying()) {
            Object claims = op.claims(op.nextAuth());
            Hooks.Served served = claims == null ? null : Hooks.serve(claims, type);
            if (served == null) {
                throw new AuthReplayException(claims == null
                        ? "the recorded auth verification failed"
                        : "the recorded auth claims do not fit " + type.getTypeName());
            }
            return (T) served.value();
        }
        // The empty place stays null when the check throws.
        Op.Slot slot = op.nextAuth();
        T claims = verify.apply(token);
        Hooks.record(claims, slot, null);
        return claims;
    }

    // ---- Forced captures ----

    /**
     * Marks the current operation to be captured with {@code reason}, also on success. The first
     * reason wins. Outside an operation it does nothing. It never throws.
     */
    public static void captureNow(String reason) {
        Op op = Op.current();
        if (op != null) {
            op.markReason(reason);
        }
    }

    /** A production-safe assertion: a false {@code condition} calls {@link #captureNow}. */
    public static void assertCondition(boolean condition, String reason) {
        if (!condition) {
            captureNow(reason);
        }
    }

    /** Marks a code path that must not run: it calls {@link #captureNow}. It never throws. */
    public static void unreachable(String reason) {
        captureNow(reason);
    }

    // ---- Jobs ----

    /** Registers {@code handler} as the job {@code name}. The last registration wins. */
    public static <T, R, X extends Throwable> ReproitJob<T, R, X> job(
            String name, Class<T> payload, ReproitJob.Handler<T, R, X> handler) {
        return ReproitJob.register(name, payload, handler);
    }

    /** {@link #job(String, Class, ReproitJob.Handler)} for a generic payload type. */
    public static <T, R, X extends Throwable> ReproitJob<T, R, X> job(
            String name, TypeRef<T> payload, ReproitJob.Handler<T, R, X> handler) {
        return ReproitJob.register(name, payload.type(), handler);
    }

    /** Runs {@code fn} as a job operation with no registration and no metadata. */
    public static <T, R, X extends Throwable> R runOp(
            String name, Class<T> type, T payload, ThrowingFunction<T, R, X> fn) throws X {
        Objects.requireNonNull(fn);
        return ReproitJob.runOnce(name, type, payload, Map.of(), (input, meta) -> fn.apply(input));
    }

    /**
     * Runs the replayed job, when this process is a job replay and the job is registered. See
     * {@link ReproitJob#replay}.
     */
    public static void replayJobs() {
        ReproitJob.replayRegistered();
    }

    // ---- The operation on other threads ----

    /** A {@code Runnable} that runs in the operation of the caller of {@code wrap}. */
    public static Runnable wrap(Runnable task) {
        Op op = Op.current();
        return () -> {
            Op.Scope scope = Op.attach(op);
            try {
                task.run();
            } finally {
                scope.close();
            }
        };
    }

    /** {@link #wrap(Runnable)} for a {@code Callable}. */
    public static <T> Callable<T> wrapCallable(Callable<T> task) {
        Op op = Op.current();
        return () -> {
            Op.Scope scope = Op.attach(op);
            try {
                return task.call();
            } finally {
                scope.close();
            }
        };
    }

    /** {@link #wrap(Runnable)} for {@code CompletableFuture.supplyAsync}. */
    public static <T> Supplier<T> wrapSupplier(Supplier<T> task) {
        Op op = Op.current();
        return () -> {
            Op.Scope scope = Op.attach(op);
            try {
                return task.get();
            } finally {
                scope.close();
            }
        };
    }

    /** {@link #wrap(Runnable)} for a stage such as {@code thenApplyAsync}. */
    public static <T, R> Function<T, R> wrapFunction(Function<T, R> task) {
        Op op = Op.current();
        return argument -> {
            Op.Scope scope = Op.attach(op);
            try {
                return task.apply(argument);
            } finally {
                scope.close();
            }
        };
    }

    /**
     * An executor whose tasks run in the operation of the thread that gives them to it, for
     * example as the second argument of {@code CompletableFuture.supplyAsync}.
     */
    public static Executor executor(Executor executor) {
        return task -> executor.execute(wrap(task));
    }

    /** {@link #executor} for an {@code ExecutorService}. */
    public static ExecutorService executorService(ExecutorService executor) {
        return new AbstractExecutorService() {
            @Override
            public void execute(Runnable task) {
                executor.execute(wrap(task));
            }

            @Override
            public void shutdown() {
                executor.shutdown();
            }

            @Override
            public List<Runnable> shutdownNow() {
                return executor.shutdownNow();
            }

            @Override
            public boolean isShutdown() {
                return executor.isShutdown();
            }

            @Override
            public boolean isTerminated() {
                return executor.isTerminated();
            }

            @Override
            public boolean awaitTermination(long timeout, TimeUnit unit)
                    throws InterruptedException {
                return executor.awaitTermination(timeout, unit);
            }
        };
    }
}
