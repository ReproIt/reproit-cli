package com.reproit.servlet;

import com.reproit.internal.ActiveOp;
import com.reproit.internal.Safe;
import jakarta.servlet.ServletOutputStream;
import jakarta.servlet.WriteListener;
import jakarta.servlet.http.HttpServletResponse;
import jakarta.servlet.http.HttpServletResponseWrapper;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.PrintWriter;
import java.io.Writer;
import java.nio.charset.Charset;
import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.Locale;
import java.util.Map;

// Copies the response body while the handler writes it, and sees a client that goes away. Each
// call goes to the server, which keeps its buffer, its framing, and its flushes.
final class TeeResponse extends HttpServletResponseWrapper {
    private ServletOutputStream stream;
    private PrintWriter writer;
    private ByteArrayOutputStream bytes;
    private StringBuilder chars;
    private boolean dropped;
    private long written;
    private long declared = -1;
    private volatile boolean clientGone;

    TeeResponse(HttpServletResponse response, boolean capture) {
        super(response);
        if (capture) {
            bytes = new ByteArrayOutputStream();
            chars = new StringBuilder();
        }
        dropped = !capture;
    }

    boolean clientGone() {
        return clientGone;
    }

    // Whether the client can have all of the response, so that it can close before the end.
    boolean whole(String method) {
        int status = getStatus();
        return isCommitted() && ("HEAD".equals(method) || status == 204 || status == 304
                || (declared >= 0 && written >= declared));
    }

    private synchronized void copy(byte[] data, int offset, int length) {
        written += length;
        if (dropped) {
            return;
        }
        if (bytes.size() + (long) length > ActiveOp.MAX_BODY_BYTES) {
            drop();
        } else {
            bytes.write(data, offset, length);
        }
    }

    private synchronized void copy(char[] data, int offset, int length) {
        written += length;
        if (dropped) {
            return;
        }
        if (chars.length() + (long) length > ActiveOp.MAX_BODY_BYTES) {
            drop();
        } else {
            chars.append(data, offset, length);
        }
    }

    // Past the limit the engine gets no response, never a cut one.
    private void drop() {
        dropped = true;
        bytes = null;
        chars = null;
    }

    private synchronized void clear() {
        written = 0;
        if (!dropped) {
            bytes.reset();
            chars.setLength(0);
        }
    }

    // The response of the outcome, or null when it is over the limit or cannot be read.
    synchronized Map<String, Object> capture() {
        if (dropped) {
            return null;
        }
        try {
            byte[] body = bytes.toByteArray();
            if (chars.length() > 0) {
                byte[] text = chars.toString().getBytes(charset());
                if (body.length + (long) text.length > ActiveOp.MAX_BODY_BYTES) {
                    return null;
                }
                bytes.writeBytes(text);
                body = bytes.toByteArray();
            }
            return ActiveOp.response(getStatus(), headerPairs(), ActiveOp.body(body));
        } catch (RuntimeException e) {
            Safe.warn("a response was not captured: " + e.getClass().getName());
            return null;
        }
    }

    private Charset charset() {
        try {
            return Charset.forName(getCharacterEncoding());
        } catch (IllegalArgumentException e) {
            return StandardCharsets.ISO_8859_1;
        }
    }

    private List<List<String>> headerPairs() {
        List<List<String>> headers = ActiveOp.headers();
        boolean typed = false;
        for (String name : getHeaderNames()) {
            String lower = name.toLowerCase(Locale.ROOT);
            if (headers.stream().anyMatch(h -> h.get(0).equals(lower))) {
                continue;
            }
            typed |= lower.equals("content-type");
            for (String value : getHeaders(name)) {
                headers.add(List.of(lower, value));
            }
        }
        if (!typed && getContentType() != null) {
            headers.add(List.of("content-type", getContentType()));
        }
        return headers;
    }

    @Override
    public ServletOutputStream getOutputStream() throws IOException {
        if (stream == null) {
            stream = new Tee(super.getOutputStream());
        }
        return stream;
    }

    @Override
    public PrintWriter getWriter() throws IOException {
        if (writer == null) {
            PrintWriter server = super.getWriter();
            writer = new PrintWriter(new CharTee(server)) {
                @Override
                public boolean checkError() {
                    return server.checkError() || super.checkError();
                }
            };
        }
        return writer;
    }

    @Override
    public void setContentLength(int length) {
        declared = length;
        super.setContentLength(length);
    }

    @Override
    public void setContentLengthLong(long length) {
        declared = length;
        super.setContentLengthLong(length);
    }

    @Override
    public void reset() {
        super.reset();
        clear();
        declared = -1;
    }

    @Override
    public void resetBuffer() {
        super.resetBuffer();
        clear();
    }

    // The server writes these bodies itself, past the copy.
    @Override
    public void sendError(int status) throws IOException {
        super.sendError(status);
        synchronized (this) {
            drop();
        }
    }

    @Override
    public void sendError(int status, String message) throws IOException {
        super.sendError(status, message);
        synchronized (this) {
            drop();
        }
    }

    @Override
    public void sendRedirect(String location) throws IOException {
        super.sendRedirect(location);
        clear();
    }

    private final class Tee extends ServletOutputStream {
        private final ServletOutputStream inner;

        Tee(ServletOutputStream inner) {
            this.inner = inner;
        }

        @Override
        public void write(int b) throws IOException {
            try {
                inner.write(b);
            } catch (IOException e) {
                clientGone = true;
                throw e;
            }
            copy(new byte[] {(byte) b}, 0, 1);
        }

        @Override
        public void write(byte[] data, int offset, int length) throws IOException {
            try {
                inner.write(data, offset, length);
            } catch (IOException e) {
                clientGone = true;
                throw e;
            }
            copy(data, offset, length);
        }

        @Override
        public void flush() throws IOException {
            try {
                inner.flush();
            } catch (IOException e) {
                clientGone = true;
                throw e;
            }
        }

        @Override
        public void close() throws IOException {
            try {
                inner.close();
            } catch (IOException e) {
                clientGone = true;
                throw e;
            }
        }

        @Override
        public boolean isReady() {
            return inner.isReady();
        }

        @Override
        public void setWriteListener(WriteListener listener) {
            inner.setWriteListener(listener);
        }
    }

    private final class CharTee extends Writer {
        private final PrintWriter server;

        CharTee(PrintWriter server) {
            this.server = server;
        }

        @Override
        public void write(char[] data, int offset, int length) {
            server.write(data, offset, length);
            copy(data, offset, length);
        }

        @Override
        public void flush() {
            server.flush();
            // The writer of the server keeps its error to itself. It flushed just now.
            if (server.checkError()) {
                clientGone = true;
            }
        }

        @Override
        public void close() {
            server.close();
        }
    }
}
