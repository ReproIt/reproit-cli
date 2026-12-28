package com.reproit;

import java.io.BufferedInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CopyOnWriteArrayList;

/** A RESP2 server that keeps the commands of each connection in their order. */
public final class FakeRedis implements AutoCloseable {
    private final ServerSocket listener;
    private final List<Socket> clients = new CopyOnWriteArrayList<>();
    public final List<List<String>> connections = new CopyOnWriteArrayList<>();
    /** While true, the server answers {@code REPROIT.OP} with an error, as a real Redis does. */
    public volatile boolean refuseTag;

    public FakeRedis() throws IOException {
        listener = new ServerSocket(0, 50, InetAddress.getLoopbackAddress());
        Thread thread = new Thread(() -> {
            try {
                while (true) {
                    Socket client = listener.accept();
                    clients.add(client);
                    List<String> commands = new CopyOnWriteArrayList<>();
                    connections.add(commands);
                    Thread serving = new Thread(() -> serve(client, commands));
                    serving.setDaemon(true);
                    serving.start();
                }
            } catch (IOException e) {
                // close() stopped the listener.
            }
        });
        thread.setDaemon(true);
        thread.start();
    }

    public int port() {
        return listener.getLocalPort();
    }

    @Override
    public void close() throws IOException {
        listener.close();
        for (Socket client : clients) {
            client.close();
        }
    }

    private static String line(InputStream in) throws IOException {
        StringBuilder line = new StringBuilder();
        for (int c = in.read(); c != '\n'; c = in.read()) {
            if (c < 0) {
                throw new IOException("closed");
            }
            if (c != '\r') {
                line.append((char) c);
            }
        }
        return line.toString();
    }

    private void serve(Socket client, List<String> commands) {
        try {
            InputStream in = new BufferedInputStream(client.getInputStream());
            OutputStream out = client.getOutputStream();
            while (true) {
                int count = Integer.parseInt(line(in).substring(1));
                List<String> words = new ArrayList<>();
                for (int i = 0; i < count; i++) {
                    int length = Integer.parseInt(line(in).substring(1));
                    words.add(new String(in.readNBytes(length), StandardCharsets.UTF_8));
                    line(in);
                }
                commands.add(String.join(" ", words));
                String name = words.get(0).toUpperCase(java.util.Locale.ROOT);
                // A GET answers with its key, so a reply that is out of step shows.
                String reply = switch (name) {
                    case "GET" -> "$" + words.get(1).length() + "\r\n" + words.get(1) + "\r\n";
                    case "HELLO" -> "-ERR unknown command 'HELLO'\r\n";
                    case "EXEC" -> "*1\r\n+OK\r\n";
                    case "REPROIT.OP" -> refuseTag ? "-ERR unknown command\r\n" : "+OK\r\n";
                    default -> "+OK\r\n";
                };
                out.write(reply.getBytes(StandardCharsets.UTF_8));
            }
        } catch (IOException e) {
            // The client or the test closed the connection.
        }
    }
}
