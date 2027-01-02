package com.reproit;

import com.reproit.internal.Control;
import com.reproit.internal.Json;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CopyOnWriteArrayList;

/** A loopback listener that speaks the engine side of the NDJSON control protocol. */
public final class FakeEngine implements AutoCloseable {
    private final ServerSocket listener;
    private final List<Socket> clients = new CopyOnWriteArrayList<>();
    private final Control previous = Control.get();
    public final List<String> lines = new CopyOnWriteArrayList<>();
    public final String mode;
    /** The environment that the SDK sees. */
    public final Map<String, String> environment = new HashMap<>();
    /** The frame types that get no reply, as from an engine that hangs. */
    public volatile Set<String> silent = Set.of();
    public volatile Map<String, Object> ticks = new LinkedHashMap<>();
    public volatile String payload;
    public volatile List<Object> metadata;
    public volatile Boolean captureResponse;
    public volatile String garbage;
    /** While true, each record reply to a start allows the shim to not wait. */
    public volatile boolean noWait;
    /** While true, the engine reads nothing after the hello, so the socket fills up. */
    public volatile boolean deaf;

    public FakeEngine() throws IOException {
        this("record");
    }

    public FakeEngine(String mode) throws IOException {
        this.mode = mode;
        this.listener = new ServerSocket(0, 50, InetAddress.getLoopbackAddress());
        environment.put("REPROIT_CONTROL", address());
        environment.put("REPROIT_MODE", mode);
        Thread thread = new Thread(this::accept);
        thread.setDaemon(true);
        thread.start();
        use();
    }

    public String address() {
        return "127.0.0.1:" + listener.getLocalPort();
    }

    /** Points the SDK at this engine, with the normal deadlines. */
    public void use() {
        Control.set(Control.fromEnvironment(environment::get));
    }

    public void use(long recordMillis, long cooldownMillis) {
        Control.set(Control.withTimeouts(environment::get, recordMillis, 5_000, cooldownMillis));
    }

    @SuppressWarnings("unchecked")
    public List<Map<String, Object>> frames(String type) {
        List<Map<String, Object>> out = new ArrayList<>();
        for (String line : lines) {
            Map<String, Object> frame = (Map<String, Object>) Json.parse(line);
            if (type.equals(frame.get("t"))) {
                out.add(frame);
            }
        }
        return out;
    }

    /** The {@code end} frames once {@code count} have arrived. */
    public List<Map<String, Object>> ends(int count) throws InterruptedException {
        for (int i = 0; i < 250 && frames("end").size() < count; i++) {
            Thread.sleep(20);
        }
        return frames("end");
    }

    public Map<String, Object> end() throws InterruptedException {
        List<Map<String, Object>> ends = ends(1);
        if (ends.size() != 1) {
            throw new AssertionError("expected one end frame, got " + ends.size() + ": " + lines);
        }
        return ends.get(0);
    }

    /** Closes every open connection, as an engine restart would. */
    public void dropConnections() throws IOException {
        for (Socket client : clients) {
            client.close();
        }
    }

    @Override
    public void close() throws IOException {
        Control.set(previous);
        listener.close();
        dropConnections();
    }

    private void accept() {
        try {
            while (true) {
                Socket client = listener.accept();
                clients.add(client);
                Thread thread = new Thread(() -> serve(client));
                thread.setDaemon(true);
                thread.start();
            }
        } catch (IOException e) {
            // close() stopped the listener.
        }
    }

    private void serve(Socket client) {
        try {
            BufferedReader reader = new BufferedReader(
                    new InputStreamReader(client.getInputStream(), StandardCharsets.UTF_8));
            for (String line = reader.readLine(); line != null; line = reader.readLine()) {
                lines.add(line);
                Map<?, ?> frame = (Map<?, ?>) Json.parse(line);
                if (!silent.contains((String) frame.get("t"))) {
                    String reply = garbage != null ? garbage : Json.write(reply(frame), 1 << 26);
                    client.getOutputStream()
                            .write((reply + "\n").getBytes(StandardCharsets.UTF_8));
                }
                while (deaf && !client.isClosed()) {
                    Thread.sleep(10);
                }
            }
        } catch (IOException | InterruptedException e) {
            // The shim or the test closed the connection.
        }
    }

    private Map<String, Object> reply(Map<?, ?> frame) {
        Map<String, Object> reply = new LinkedHashMap<>();
        Object type = frame.get("t");
        reply.put("id", frame.get("id"));
        reply.put("t", "hello".equals(type) ? "hello"
                : "start".equals(type) && mode.equals("replay") ? "ticks" : "ok");
        reply.put("mode", mode);
        if (noWait && "start".equals(type)) {
            reply.put("no_wait", true);
        }
        if (captureResponse != null) {
            reply.put("capture_response", captureResponse);
        }
        reply.put("ticks", ticks);
        if (payload != null) {
            reply.put("payload", Map.of("text", payload));
        }
        if (metadata != null) {
            reply.put("metadata", metadata);
        }
        return reply;
    }
}
