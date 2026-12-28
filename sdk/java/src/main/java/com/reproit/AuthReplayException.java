package com.reproit;

/** The recorded auth check failed, or replay has no recorded claims for it. */
public final class AuthReplayException extends RuntimeException {
    private static final long serialVersionUID = 1L;

    AuthReplayException(String message) {
        super(message);
    }
}
