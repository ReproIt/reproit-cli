package com.reproit.internal;

import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.Map;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.atomic.AtomicLong;

/**
 * One loopback TCP connection to the engine. A thread of its own writes the frames in call order,
 * so an engine that stops reading cannot hold the threads of the app, and an interrupt of a caller
 * cannot close the connection. Not part of the public API.
 */
final class Link {
    private static final int MAX_REPLY_CHARS = 64 * 1024 * 1024;

    private record Line(byte[] bytes, CompletableFuture<Boolean> written) {}

    private final Socket socket = new Socket();
    private final BlockingQueue<Line> queue = new LinkedBlockingQueue<>();
    private final Map<Long, CompletableFuture<Map<?, ?>>> pending = new ConcurrentHashMap<>();
    private final AtomicLong backlogBytes = new AtomicLong();
    private final AtomicLong unwritten = new AtomicLong();
    private volatile boolean dead;
    private Thread writer;

    static Link connect(String host, int port, int timeoutMillis) throws IOException {
        Link link = new Link();
        try {
            // Without TCP_NODELAY the kernel can hold back a small `end`, which a signal loses.
            link.socket.setTcpNoDelay(true);
            link.socket.connect(new InetSocketAddress(host, port), timeoutMillis);
            link.writer = start("reproit-write", link::writeLoop);
            start("reproit-read", link::readLoop);
        } catch (IOException | RuntimeException e) {
            link.close();
            throw e;
        }
        return link;
    }

    private static Thread start(String name, Runnable body) {
        Thread thread = new Thread(null, body, name, 0, false);
        thread.setDaemon(true);
        thread.setContextClassLoader(null);
        thread.start();
        return thread;
    }

    boolean dead() {
        return dead;
    }

    long backlogBytes() {
        return backlogBytes.get();
    }

    boolean writing() {
        return unwritten.get() > 0;
    }

    /** Queues one line. False in the result means that the connection is lost. */
    CompletableFuture<Boolean> send(byte[] bytes) {
        CompletableFuture<Boolean> written = new CompletableFuture<>();
        backlogBytes.addAndGet(bytes.length);
        unwritten.incrementAndGet();
        queue.add(new Line(bytes, written));
        if (dead) {
            drain();
        }
        return written;
    }

    /** Queues one frame and returns its reply. The caller forgets it with {@link #forget}. */
    CompletableFuture<Map<?, ?>> request(byte[] bytes, long id) {
        CompletableFuture<Map<?, ?>> reply = new CompletableFuture<>();
        pending.put(id, reply);
        send(bytes);
        // The connection can be lost before the waiter was added, and then nobody else fails it.
        if (dead) {
            reply.completeExceptionally(closed());
        }
        return reply;
    }

    void forget(long id) {
        pending.remove(id);
    }

    private void writeLoop() {
        try {
            OutputStream out = socket.getOutputStream();
            while (!dead) {
                Line line = queue.take();
                try {
                    out.write(line.bytes());
                    line.written().complete(true);
                } finally {
                    done(line);
                }
            }
        } catch (IOException | InterruptedException e) {
            // The socket is lost. Pending callers fail and the next request connects again.
            close();
        }
        drain();
    }

    private void done(Line line) {
        line.written().complete(false);
        backlogBytes.addAndGet(-line.bytes().length);
        unwritten.decrementAndGet();
    }

    private void drain() {
        for (Line line = queue.poll(); line != null; line = queue.poll()) {
            done(line);
        }
    }

    private void readLoop() {
        try (BufferedReader reader = new BufferedReader(
                new InputStreamReader(socket.getInputStream(), StandardCharsets.UTF_8))) {
            StringBuilder line = new StringBuilder();
            char[] chunk = new char[8192];
            for (int n = reader.read(chunk); n >= 0; n = reader.read(chunk)) {
                for (int i = 0; i < n; i++) {
                    if (chunk[i] != '\n') {
                        line.append(chunk[i]);
                    } else {
                        deliver(line.toString());
                        line.setLength(0);
                    }
                }
                if (line.length() > MAX_REPLY_CHARS) {
                    break;
                }
            }
        } catch (IOException e) {
            // The socket dropped: pending callers fail below and the next request reconnects.
        }
        close();
    }

    private void deliver(String line) {
        try {
            if (Json.parse(line) instanceof Map<?, ?> frame && frame.get("id") instanceof Long id) {
                CompletableFuture<Map<?, ?>> waiter = pending.get(id);
                if (waiter != null) {
                    waiter.complete(frame);
                }
            }
        } catch (IllegalArgumentException e) {
            // A garbage line has no id to answer, so its caller times out and fails open.
        }
    }

    private static IOException closed() {
        return new IOException("control connection closed");
    }

    void close() {
        dead = true;
        try {
            socket.close();
        } catch (IOException e) {
            // It is closed for us in each case.
        }
        for (CompletableFuture<Map<?, ?>> waiter : pending.values()) {
            waiter.completeExceptionally(closed());
        }
        if (writer != null) {
            writer.interrupt();
        }
    }
}
