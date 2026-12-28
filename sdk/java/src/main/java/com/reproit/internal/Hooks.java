package com.reproit.internal;

import java.lang.reflect.Type;
import java.nio.charset.StandardCharsets;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionStage;
import java.util.concurrent.Future;

/** The record and replay rules of values and claims. Not part of the public API. */
public final class Hooks {
    // The engine refuses a capture whose value name is longer.
    private static final int MAX_NAME_BYTES = 256;

    private Hooks() {}

    /** Whether a name can be recorded. Names that start with {@code reproit:} are the SDK's. */
    public static boolean validName(String name) {
        return name != null && !name.isEmpty() && !name.startsWith("reproit:")
                && name.getBytes(StandardCharsets.UTF_8).length <= MAX_NAME_BYTES
                && name.chars().noneMatch(Character::isISOControl);
    }

    private static boolean isAsync(Type type) {
        Class<?> raw = Decode.raw(type);
        return raw == CompletableFuture.class || raw == CompletionStage.class
                || raw == Future.class;
    }

    /** A replayed value, or null when the app must run its own function. */
    public record Served(Object value) {}

    /** The replay of one recorded tree as a value of {@code type}. */
    public static Served serve(Object tree, Type type) {
        try {
            if (isAsync(type)) {
                Object value = Decode.value(tree, Decode.argument(type, 0));
                return new Served(CompletableFuture.completedFuture(value));
            }
            return new Served(Decode.value(tree, type));
        } catch (Decode.Unfit e) {
            return null;
        }
    }

    /** Puts a copy of {@code value} in the slot. Claims that have no copy are null. */
    public static void record(Object value, Op.Slot slot, String name) {
        boolean claims = name == null;
        if (value instanceof CompletableFuture<?> future) {
            // The result is copied when the op ends, if it is there then.
            slot.later(() -> future.isDone() && !future.isCompletedExceptionally()
                    ? copy(future.getNow(null), name)
                    : missing(claims, "its future had no result when the request ended"));
            return;
        }
        if (value instanceof Future<?> || value instanceof CompletionStage<?>) {
            slot.set(missing(claims, "it is not a CompletableFuture"));
            return;
        }
        slot.set(copy(value, name));
    }

    private static Object copy(Object value, String name) {
        try {
            return Values.copy(value);
        } catch (Values.Refused e) {
            Safe.warn((name == null ? "the auth claims" : "the value \"" + name + "\"")
                    + " is not recorded, because " + e.getMessage()
                    + ". The app keeps its value.");
            // A null record makes the replay of claims fail closed.
            return missing(name == null, e.getMessage());
        }
    }

    // The marker keeps the later reads of a name in order, and marks the replay.
    private static Map<String, Object> missing(boolean claims, String why) {
        return claims ? null : Values.marker(why);
    }
}
