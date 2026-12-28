package com.reproit.servlet;

import com.reproit.internal.ActiveOp;
import com.reproit.internal.Control;
import jakarta.servlet.ServletInputStream;
import jakarta.servlet.http.HttpServletRequest;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.util.Locale;

/**
 * The part of a request body that was read before the handler, because the start frame holds it.
 * The read never goes past the capture limit. In record it also stops after a bounded wait, but on
 * Tomcat one read can wait as long as the read timeout of the server.
 *
 * @param prefix the bytes that were read, or null when the body was not touched
 * @param rest the stream of the server, for what comes after the prefix
 * @param complete whether the prefix is the whole body
 * @param failure the error of the read, which the handler gets after the prefix
 * @param skip why the body has no capture, or null
 */
record ReadAhead(byte[] prefix, ServletInputStream rest, boolean complete, IOException failure,
        String skip) {
    // The longest pause with no new bytes in record mode, and the longest wait in all. A client
    // that waits for an answer before it sends more would else wait for the SDK.
    private static final long IDLE_NANOS = 250_000_000L;
    private static final long TOTAL_NANOS = 2_000_000_000L;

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
        byte[] chunk = new byte[8192];
        long start = System.nanoTime();
        long last = start;
        // The server sends 100 Continue at the first read, and the client waits for it. Only
        // Undertow looks at the socket in available(). In Tomcat and Jetty only a read shows the
        // next bytes, or the end of a chunked body.
        boolean always = replay || !in.getClass().getName().startsWith("io.undertow.");
        boolean block = always || request.getHeader("expect") != null;
        boolean complete = false;
        IOException failure = null;
        try {
            while (copy.size() <= ActiveOp.MAX_BODY_BYTES) {
                if (length >= 0 && copy.size() >= length) {
                    complete = true;
                    break;
                }
                int ready = block ? chunk.length : in.available();
                if (ready > 0) {
                    int read = in.read(chunk, 0, Math.min(ready, chunk.length));
                    block = always;
                    if (read < 0) {
                        complete = true;
                        break;
                    }
                    copy.write(chunk, 0, read);
                    last = System.nanoTime();
                    // A blocking read cannot be cut short, so the limit applies between reads.
                    if (!replay && last - start > TOTAL_NANOS) {
                        break;
                    }
                    continue;
                }
                if (in.isFinished()) {
                    complete = true;
                    break;
                }
                long now = System.nanoTime();
                if (now - last > IDLE_NANOS || now - start > TOTAL_NANOS) {
                    break;
                }
                try {
                    Thread.sleep(1);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    break;
                }
            }
        } catch (IOException e) {
            failure = e;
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
}
