package com.reproit.servlet;

import jakarta.servlet.AsyncContext;
import jakarta.servlet.ReadListener;
import jakarta.servlet.ServletInputStream;
import java.io.IOException;
import java.util.function.Supplier;

// The bytes that were read ahead, then the rest of the body from the server.
final class ReplayedStream extends ServletInputStream {
    private final ReadAhead ahead;
    private final Supplier<AsyncContext> async;
    private int served;
    private boolean registered;
    private boolean listening;

    ReplayedStream(ReadAhead ahead, Supplier<AsyncContext> async) {
        this.ahead = ahead;
        this.async = async;
    }

    private int left() {
        return ahead.prefix().length - served;
    }

    private boolean ended() throws IOException {
        if (left() > 0) {
            return false;
        }
        if (ahead.failure() != null) {
            // The app gets the same error from its own read.
            throw new IOException(ahead.failure().getMessage(), ahead.failure());
        }
        return ahead.complete();
    }

    @Override
    public int read() throws IOException {
        if (left() > 0) {
            return ahead.prefix()[served++] & 0xff;
        }
        return ended() ? -1 : ahead.rest().read();
    }

    @Override
    public int read(byte[] out, int offset, int length) throws IOException {
        if (length == 0) {
            return 0;
        }
        if (left() > 0) {
            int count = Math.min(length, left());
            System.arraycopy(ahead.prefix(), served, out, offset, count);
            served += count;
            return count;
        }
        return ended() ? -1 : ahead.rest().read(out, offset, length);
    }

    @Override
    public int available() throws IOException {
        if (left() > 0) {
            return left();
        }
        return ahead.complete() ? 0 : ahead.rest().available();
    }

    @Override
    public boolean isFinished() {
        return left() == 0 && (ahead.complete() || ahead.rest().isFinished());
    }

    @Override
    public boolean isReady() {
        if (left() > 0 || ahead.complete()) {
            return true;
        }
        // Before the listener of the server is there, "not ready" makes the reader return.
        return (registered || !listening) && ahead.rest().isReady();
    }

    // The server does not know about the bytes that are here, so the first calls come from a
    // thread of the server, and then the server takes over for the rest.
    @Override
    public void setReadListener(ReadListener listener) {
        if (listening) {
            throw new IllegalStateException("a read listener is already set");
        }
        AsyncContext context = async.get();
        listening = true;
        context.start(() -> {
            try {
                if (left() > 0) {
                    listener.onDataAvailable();
                }
                if (!ahead.complete()) {
                    registered = true;
                    ahead.rest().setReadListener(listener);
                } else if (left() == 0) {
                    listener.onAllDataRead();
                }
            } catch (IOException | RuntimeException e) {
                listener.onError(e);
            }
        });
    }
}
