package com.reproit.internal;

import java.util.Locale;
import java.util.Set;

/** The rules of {@code REPROIT.OP}. Not part of the public API. */
public final class Redis {
    public static final String TAG = "REPROIT.OP";

    // Setup of a connection and subscriptions, which belong to no operation.
    private static final Set<String> UNTAGGED = Set.of("AUTH", "HELLO", "CLIENT", "SELECT",
            "PING", "QUIT", "READONLY", "RESET", "SUBSCRIBE", "UNSUBSCRIBE", "PSUBSCRIBE",
            "PUNSUBSCRIBE", "SSUBSCRIBE", "SUNSUBSCRIBE", "MONITOR");

    private Redis() {}

    /**
     * Whether the tag can go to this server: a listener of {@code REPROIT_REDIS_PROXY}, or any
     * server when the variable is not set.
     */
    public static boolean proxied(String host, int port) {
        Control control = Control.get();
        if (!control.enabled()) {
            return false;
        }
        String listeners = control.environment("REPROIT_REDIS_PROXY");
        if (listeners == null) {
            return true;
        }
        for (String entry : listeners.split(",")) {
            if (entry.trim().equalsIgnoreCase(host + ":" + port)) {
                return true;
            }
        }
        return false;
    }

    /** The op ID to tag a command with, or null. */
    public static String tagFor(String command) {
        Op op = Op.current();
        return op == null || UNTAGGED.contains(command.toUpperCase(Locale.ROOT)) ? null : op.id();
    }
}
