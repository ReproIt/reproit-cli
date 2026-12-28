package com.reproit.servlet;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.reproit.FakeEngine;
import com.reproit.Ops;
import java.io.IOException;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.Executors;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.CsvSource;
import org.junit.jupiter.params.provider.EnumSource;
import shop.TestServlet;

/**
 * A client that pauses, stops, or leaves in the middle of a body. The SDK waits for it for at most
 * 250 ms, and then the request runs as it does without the SDK.
 */
@Timeout(60)
class StallTest {
    private static final Pattern LENGTH = Pattern.compile("(?i)content-length: (\\d+)");

    /** One connection that sends raw bytes and reads whole responses. */
    private static final class Client implements AutoCloseable {
        private final Socket socket;
        private String held = "";

        Client(int port) throws IOException {
            socket = new Socket("127.0.0.1", port);
            socket.setSoTimeout(5_000);
        }

        Client send(String text) throws IOException {
            socket.getOutputStream().write(text.getBytes(StandardCharsets.ISO_8859_1));
            socket.getOutputStream().flush();
            return this;
        }

        Client post(String path, String headers, String body) throws IOException {
            return send("POST " + path + " HTTP/1.1\r\nhost: x\r\n" + headers + "\r\n" + body);
        }

        // The head and the body of the next response, with a chunked body put together.
        String response() throws IOException {
            String head = until("\r\n\r\n");
            Matcher length = LENGTH.matcher(head);
            if (length.find()) {
                return head + take(Integer.parseInt(length.group(1)));
            }
            if (!head.toLowerCase(Locale.ROOT).contains("transfer-encoding: chunked")) {
                return head;
            }
            StringBuilder body = new StringBuilder();
            while (true) {
                int size = Integer.parseInt(until("\r\n").strip(), 16);
                body.append(take(size));
                until("\r\n");
                if (size == 0) {
                    return head + body;
                }
            }
        }

        private String until(String end) throws IOException {
            while (held.indexOf(end) < 0) {
                more();
            }
            return take(held.indexOf(end) + end.length());
        }

        private String take(int count) throws IOException {
            while (held.length() < count) {
                more();
            }
            String out = held.substring(0, count);
            held = held.substring(count);
            return out;
        }

        private void more() throws IOException {
            byte[] chunk = new byte[65536];
            int read = socket.getInputStream().read(chunk);
            if (read < 0) {
                throw new IOException("closed after: " + held);
            }
            held += new String(chunk, 0, read, StandardCharsets.ISO_8859_1);
        }

        @Override
        public void close() throws IOException {
            socket.close();
        }
    }

    private interface Body {
        void run(FakeEngine engine, int port) throws Exception;
    }

    private static void with(Container container, Body body) throws Exception {
        try (FakeEngine engine = new FakeEngine();
                Container.Running server = container.start(new TestServlet())) {
            body.run(engine, server.port());
        }
    }

    private static long millis(long from) {
        return (System.nanoTime() - from) / 1_000_000;
    }

    // What a client sees when it sends part of a body to a handler that answers without it.
    private static String seen(int port, String path, String headers, boolean sendRest)
            throws Exception {
        try (Client client = new Client(port)) {
            long start = System.nanoTime();
            String answer = client.post(path, headers, sendRest ? "ab" : "").response();
            while (answer.startsWith("HTTP/1.1 100")) {
                answer = "after 100: " + client.response();
            }
            assertTrue(millis(start) < 1500, "waited " + millis(start));
            String status = answer.substring(0, answer.indexOf('\r'));
            if (!sendRest) {
                return status;
            }
            try {
                client.send("cdefghij");
                usedAgain(client);
                return status + ", then used again";
            } catch (IOException e) {
                return status + ", then closed";
            }
        }
    }

    // The same request with the SDK off, which is what it must do with the SDK on.
    private static String withoutSdk(FakeEngine engine, int port, String path, String headers,
            boolean sendRest) throws Exception {
        engine.environment.remove("REPROIT_CONTROL");
        engine.use();
        try {
            return seen(port, path, headers, sendRest);
        } finally {
            engine.environment.put("REPROIT_CONTROL", engine.address());
            engine.use();
        }
    }

    private static void usedAgain(Client client) throws IOException {
        String next = client.post("/echo", "content-length: 5\r\n", "again").response();
        assertTrue(next.contains(" 200") && next.endsWith("again"), next);
    }

    private static List<Object> skips(FakeEngine engine) {
        return engine.frames("skip").stream().map(s -> s.get("reason")).toList();
    }

    @ParameterizedTest
    @CsvSource({
        "TOMCAT,/reject,401", "JETTY,/reject,401", "UNDERTOW,/reject,401",
        "TOMCAT,/reject-status,401", "JETTY,/reject-status,401", "UNDERTOW,/reject-status,401",
        "TOMCAT,/ignore,200", "JETTY,/ignore,200", "UNDERTOW,/ignore,200",
    })
    void anEarlyAnswerDoesNotWaitForTheBody(Container container, String path, int status)
            throws Exception {
        with(container, (engine, port) -> {
            String headers = "content-length: 10\r\n";
            String without = withoutSdk(engine, port, path, headers, true);
            assertTrue(without.startsWith("HTTP/1.1 " + status), without);
            String with = seen(port, path, headers, true);
            if (container == Container.JETTY) {
                // Jetty closes a connection with an unread body, except when the rest of the
                // body wins a race against that. So only the answer is the same every time.
                assertEquals(without.split(",")[0], with.split(",")[0]);
            } else {
                assertEquals(without, with);
            }
            engine.ends(1);
            assertEquals("unreadable", skips(engine).get(0));
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void aRefusalBeforeContinueStaysARefusal(Container container) throws Exception {
        with(container, (engine, port) -> {
            String headers = "content-length: 10\r\nexpect: 100-continue\r\n";
            String without = withoutSdk(engine, port, "/reject-status", headers, false);
            // Tomcat sends "100 Continue" by itself, before any filter runs.
            assertEquals(without, seen(port, "/reject-status", headers, false));
            engine.ends(1);
            assertEquals(List.of("unreadable"), skips(engine));
        });
    }

    @ParameterizedTest
    @CsvSource({
        "TOMCAT,false", "JETTY,false", "UNDERTOW,false",
        "TOMCAT,true", "JETTY,true", "UNDERTOW,true",
    })
    void aSlowBodyArrivesWholeAndTheConnectionGoesOn(Container container, boolean chunked)
            throws Exception {
        with(container, (engine, port) -> {
            engine.use();
            // A stop between the parts, inside a chunk size line, and before the last chunk.
            String[] parts = chunked
                    ? new String[] {"3\r\nab", "c\r\n1", "\r\nd\r\n", "0\r\n", "\r\n"}
                    : new String[] {"ab", "c", "d"};
            String header = chunked ? "transfer-encoding: chunked\r\n" : "content-length: 4\r\n";
            try (Client client = new Client(port)) {
                client.post("/echo", header, parts[0]);
                for (int i = 1; i < parts.length; i++) {
                    Thread.sleep(400);
                    client.send(parts[i]);
                }
                String answer = client.response();
                assertTrue(answer.startsWith("HTTP/1.1 200") && answer.contains("abcd"), answer);
                usedAgain(client);
            }
            engine.ends(2);
            assertEquals(List.of("unreadable"), skips(engine));
        });
    }

    // Each byte comes alone, so the server stops at every place of the chunk framing.
    @ParameterizedTest
    @EnumSource(Container.class)
    void aChunkedBodySentByteByByteArrivesWhole(Container container) throws Exception {
        with(container, (engine, port) -> {
            String framed = "3\r\nabc\r\n1;x=y\r\nd\r\nb\r\nefghijklmno\r\n0\r\nt: v\r\n\r\n";
            try (Client client = new Client(port)) {
                client.post("/echo", "transfer-encoding: chunked\r\n", "");
                for (char one : framed.toCharArray()) {
                    Thread.sleep(5);
                    client.send(String.valueOf(one));
                }
                String answer = client.response();
                assertTrue(answer.startsWith("HTTP/1.1 200") && answer.contains("abcdefghijklmno"),
                        answer);
                usedAgain(client);
            }
            engine.ends(2);
        });
    }

    @Test
    void onlyATomcatWithTheFixReadsAChunkedBodyWithoutAWait() {
        for (String number : List.of("10.1.35.0", "10.1.63.0", "10.2.0.0", "11.0.3.0",
                "11.1.0.0", "12.0.0.0")) {
            assertTrue(BodySource.chunksRead(number), number);
        }
        for (String number : List.of("10.1.34.0", "10.0.27.0", "11.0.2.0", "9.0.99.0", "", "x.y.z",
                "10.1")) {
            assertFalse(BodySource.chunksRead(number), number);
        }
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void aLargeBodyThatIsOnItsWayIsCaptured(Container container) throws Exception {
        with(container, (engine, port) -> {
            String body = "x".repeat(2 << 20);
            try (Client client = new Client(port)) {
                String answer = client.post("/echo",
                        "content-length: " + body.length() + "\r\n", body).response();
                assertTrue(answer.endsWith(body), "the body changed");
                usedAgain(client);
            }
            engine.ends(2);
            assertEquals(List.of(), skips(engine));
            Map<String, Object> first = Ops.map(engine.frames("start").get(0).get("req"));
            assertEquals(Map.of("text", body), first.get("body"));
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void aClientThatLeavesDuringTheStallCostsNothing(Container container) throws Exception {
        with(container, (engine, port) -> {
            for (String path : List.of("/echo", "/reject", "/async-io")) {
                try (Client client = new Client(port)) {
                    client.post(path, "content-length: 10\r\n", "ab");
                    Thread.sleep(400);
                }
            }
            try (Client client = new Client(port)) {
                usedAgain(client);
            }
            engine.ends(4);
            assertEquals(4, engine.frames("end").size(), engine.lines.toString());
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void anAsyncServletReadsASlowBody(Container container) throws Exception {
        with(container, (engine, port) -> {
            try (Client client = new Client(port)) {
                client.post("/async-io", "content-length: 4\r\n", "ab");
                Thread.sleep(700);
                String answer = client.send("cd").response();
                assertTrue(answer.startsWith("HTTP/1.1 200") && answer.contains("abcd"), answer);
                usedAgain(client);
            }
            engine.ends(2);
            assertEquals(List.of("unreadable"), skips(engine));
        });
    }

    // Fewer request threads than stalled requests, on a machine with any number of cores.
    private static final int WORKERS = 16;

    // How many of 100 stalled requests get their answer in 3 s. Tomcat and Undertow read the rest
    // of a body after the answer, on the request thread, so there a stalled client holds one.
    private static int answered(Container container, boolean filtered) throws Exception {
        try (Container.Running server =
                container.start(new TestServlet(), new Container.Setup(WORKERS, filtered))) {
            List<Client> clients = new ArrayList<>();
            int answered = 0;
            try {
                for (int i = 0; i < 100; i++) {
                    clients.add(new Client(server.port())
                            .post("/reject-status", "content-length: 10\r\n", "ab"));
                }
                long start = System.nanoTime();
                for (Client client : clients) {
                    client.socket.setSoTimeout((int) Math.max(1, 3_000 - millis(start)));
                    try {
                        assertTrue(client.response().startsWith("HTTP/1.1 401"));
                        answered++;
                    } catch (SocketTimeoutException e) {
                        // No answer. The caller compares the counts.
                    }
                }
            } finally {
                for (Client client : clients) {
                    client.close();
                }
            }
            // With the clients gone, the server takes requests again.
            try (Client other = new Client(server.port())) {
                usedAgain(other);
            }
            return answered;
        }
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void manyStalledRequestsGetAsManyAnswersAsWithoutTheSdk(Container container)
            throws Exception {
        try (FakeEngine engine = new FakeEngine()) {
            int without = answered(container, false);
            engine.use();
            int with = answered(container, true);
            assertTrue(without >= WORKERS, "only " + without + " without the SDK");
            assertTrue(with >= without, with + " answers, and " + without + " without the SDK");
        }
    }

    // Sends one byte of a body each 50 ms, so that no pause is long enough to end a wait.
    private static void trickle(List<Client> clients) {
        for (Client client : clients) {
            try {
                client.send("x");
            } catch (IOException e) {
                // The server closed this one.
            }
        }
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void aRequestOverTheLimitOfWaitsRunsAtOnce(Container container) throws Exception {
        try (FakeEngine engine = new FakeEngine();
                Container.Running server =
                        container.start(new TestServlet(), new Container.Setup(WORKERS, true))) {
            engine.use();
            // Java 17 has no close() for it.
            ScheduledExecutorService timer = Executors.newSingleThreadScheduledExecutor();
            List<Client> clients = new CopyOnWriteArrayList<>();
            try {
                for (int i = 0; i < ReadAhead.MAX_WAITS; i++) {
                    clients.add(new Client(server.port())
                            .post("/reject-status", "content-length: 1000\r\n", ""));
                }
                timer.scheduleAtFixedRate(() -> trickle(clients), 0, 50, TimeUnit.MILLISECONDS);
                Thread.sleep(300);
                long start = System.nanoTime();
                Client over = new Client(server.port())
                        .post("/reject-status", "content-length: 1000\r\n", "");
                clients.add(over);
                assertTrue(over.response().startsWith("HTTP/1.1 401"));
                // A request that waits gets its answer after 2 s.
                assertTrue(millis(start) < 1_200, "waited " + millis(start));
            } finally {
                timer.shutdownNow();
                for (Client client : clients) {
                    client.close();
                }
            }
        }
    }
}
