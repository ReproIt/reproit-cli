package com.reproit.internal;

/** Rules for failures of code that is not ours. Not part of the public API. */
public final class Safe {
    private Safe() {}

    /**
     * Call it first in each catch of Throwable around code of the app. It throws again what must
     * not be hidden, and keeps the interrupt status of the thread.
     */
    public static void check(Throwable t) {
        // Reflection wraps what an accessor or a constructor of the app throws.
        if (t instanceof java.lang.reflect.InvocationTargetException wrapped
                && wrapped.getCause() != null) {
            t = wrapped.getCause();
        }
        // A StackOverflowError ends with the stack that caused it. Another VM error does not.
        if (t instanceof VirtualMachineError fatal && !(t instanceof StackOverflowError)) {
            throw fatal;
        }
        if (t instanceof InterruptedException) {
            Thread.currentThread().interrupt();
        }
    }

    /** A warning of the SDK, at most one in 10 seconds. */
    public static void warn(String message) {
        long now = System.nanoTime();
        synchronized (Safe.class) {
            if (lastWarning != 0 && now - lastWarning < 10_000_000_000L) {
                return;
            }
            lastWarning = now == 0 ? 1 : now;
        }
        System.err.println("reproit: " + message);
    }

    private static long lastWarning;
}
