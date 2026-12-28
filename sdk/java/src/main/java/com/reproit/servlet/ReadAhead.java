package com.reproit.servlet;

import com.reproit.internal.ActiveOp;
import com.reproit.internal.Control;
import jakarta.servlet.ServletInputStream;
import jakarta.servlet.http.HttpServletRequest;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.util.Locale;
import java.util.concurrent.Semaphore;

/**
 * The part of a request body that was read before the handler, because the start frame holds it.
 * The read never goes past the capture limit, and in record mode it takes only what is there, for
 * at most 250 ms with nothing new and 2 s in all. The handler reads the rest from the server.
 * A wait holds a request thread of the server, so only {@value #MAX_WAITS} requests may wait at
 * one time. A request over that runs at once.
 *
 * @param prefix the bytes that were read, or null when the body was not touched
 * @param rest the stream of the server, for what comes after the prefix
 * @param complete whether the prefix is the whole body
 * @param failure the error of the read, which the handler gets after the prefix
 * @param skip why the body has no capture, or null
 */
record ReadAhead(byte[] prefix, ServletInputStream rest, boolean complete, IOException failure,
        String skip) {
    // The longest pause with no new bytes in record mode, and the longest wait in all.
    private static final long IDLE_NANOS = 250_000_000L;
    private static final long TOTAL_NANOS = 2_000_000_000L;
    // Half of the smallest default pool of request threads, which is that of Undertow.
    static final int MAX_WAITS = 8;
    private static final Semaphore WAITS = new Semaphore(MAX_WAITS);

    private static ReadAhead untouched(String skip) {
        return new ReadAhead(null, null, false, null, skip);
    }

    static ReadAhead of(HttpServletRequest request, boolean replay) {
        long length = request.getContentLengthLong();
        boolean chunked = request.getHeader("transfer-encoding") != null;
        boolean unframed = request.getProtocol() != null
                && request.getProtocol().startsWith("HTTP/2");
        if (length == 0 || (length < 0 && !chunked && !unframed)) {
            return new ReadAhead(null, null, true, null, null);
        }
        // The server or the handler refuses or streams such a body with its own rules.
        if (length > ActiveOp.MAX_BODY_BYTES) {
            return untouched(Control.TOO_LARGE);
        }
        // The server parses the parts of an upload from its own stream.
        String type = request.getContentType();
        if (type != null && type.toLowerCase(Locale.ROOT).startsWith("multipart/")) {
            return untouched(Control.UNREADABLE);
        }
        // The first read sends "100 Continue". A handler that refuses the request before it reads
        // must still be able to, so the SDK does not read such a body in record.
        if (!replay && request.getHeader("expect") != null) {
            return untouched(Control.UNREADABLE);
        }
        // A body with no length is chunked, or comes in HTTP/2 frames.
        if (!replay && length < 0 && BodySource.breaksChunks(request.getServletContext())) {
            return untouched(Control.UNREADABLE);
        }
        ServletInputStream in;
        try {
            in = request.getInputStream();
        } catch (IOException | IllegalStateException e) {
            // A filter before this one already reads the body.
            return untouched(Control.UNREADABLE);
        }
        return fill(request, in, length, replay);
    }

    private static ReadAhead fill(HttpServletRequest request, ServletInputStream in, long length,
            boolean replay) {
        ByteArrayOutputStream copy = new ByteArrayOutputStream();
        boolean complete = false;
        IOException failure = null;
        boolean waits = false;
        try {
            // A replay sends the whole body at once, so there a read may wait for it.
            BodySource source = replay ? blocking(in) : BodySource.of(request, in);
            long start = System.nanoTime();
            long last = start;
            while (copy.size() <= ActiveOp.MAX_BODY_BYTES) {
                if (length >= 0 && copy.size() >= length) {
                    complete = true;
                    break;
                }
                int read = source.take(copy);
                if (read < 0) {
                    complete = true;
                    break;
                }
                long now = System.nanoTime();
                last = read > 0 ? now : last;
                if (!replay && (now - last > IDLE_NANOS || now - start > TOTAL_NANOS)) {
                    break;
                }
                if (read == 0) {
                    // Only a body that is not here yet needs one of the places to wait.
                    waits = waits || WAITS.tryAcquire();
                    if (!waits || !pause()) {
                        break;
                    }
                }
            }
        } catch (IOException e) {
            failure = e;
        } finally {
            if (waits) {
                WAITS.release();
            }
        }
        // A body that ends short of its length is not the body that the client meant to send.
        complete = complete && (length < 0 || copy.size() == length);
        String skip = null;
        if (copy.size() > ActiveOp.MAX_BODY_BYTES) {
            skip = Control.TOO_LARGE;
        } else if (!complete) {
            skip = Control.UNREADABLE;
        }
        return new ReadAhead(copy.toByteArray(), in, complete, failure, skip);
    }

    private static BodySource blocking(ServletInputStream in) {
        byte[] chunk = new byte[8192];
        return into -> {
            int read = in.read(chunk);
            if (read > 0) {
                into.write(chunk, 0, read);
            }
            return read;
        };
    }

    private static boolean pause() {
        try {
            Thread.sleep(1);
            return true;
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            return false;
        }
    }
}
