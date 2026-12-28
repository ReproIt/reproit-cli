package com.reproit.servlet;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.reproit.FakeEngine;
import com.reproit.Ops;
import shop.TestServlet;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.Socket;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpRequest.BodyPublisher;
import java.net.http.HttpRequest.BodyPublishers;
import java.net.http.HttpResponse;
import java.net.http.HttpResponse.BodyHandlers;
import java.nio.charset.StandardCharsets;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Base64;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.EnumSource;

/** The filter in Tomcat, Jetty, and Undertow, against a fake engine. */
@Timeout(60)
class ServletTest {
    private final HttpClient client = HttpClient.newBuilder()
            .version(HttpClient.Version.HTTP_1_1).build();

    private interface Body {
        void run(FakeEngine engine, int port) throws Exception;
    }

    private static void with(Container container, String mode, Body body) throws Exception {
        try (FakeEngine engine = new FakeEngine(mode);
                Container.Running server = container.start(new TestServlet())) {
            body.run(engine, server.port());
        }
    }

    private HttpResponse<String> send(int port, String path, BodyPublisher body,
            String... headers) throws Exception {
        HttpRequest.Builder request = HttpRequest.newBuilder(
                URI.create("http://127.0.0.1:" + port + path))
                .timeout(Duration.ofSeconds(20))
                .method(body == null ? "GET" : "POST",
                        body == null ? BodyPublishers.noBody() : body);
        if (headers.length > 0) {
            request.headers(headers);
        }
        return client.send(request.build(), BodyHandlers.ofString());
    }

    // An old Tomcat loses its place in a chunked body, so there the SDK leaves it alone.
    private static boolean leavesChunks(Container container) {
        return container == Container.TOMCAT && !BodySource.chunksRead(
                org.apache.catalina.util.ServerInfo.getServerNumber());
    }

    private static Map<String, Object> request(FakeEngine engine, int at) {
        return Ops.map(engine.frames("start").get(at).get("req"));
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void theRequestIsRecordedAndReachesTheHandler(Container container) throws Exception {
        with(container, "record", (engine, port) -> {
            engine.captureResponse = true;
            HttpResponse<String> answer = send(port, "/echo?x=%201&y", BodyPublishers.ofString(
                    "hé"), "x-reproit-trace", "abc", "x-reproit-parent", "par", "X-Two", "1",
                    "X-Two", "2");
            assertEquals("hé", answer.body());
            Map<String, Object> end = engine.end();
            Map<String, Object> start = engine.frames("start").get(0);
            assertEquals("abc", start.get("trace"));
            assertEquals("par", start.get("parent"));
            Map<String, Object> req = request(engine, 0);
            assertEquals("POST", req.get("method"));
            assertEquals("/echo?x=%201&y", req.get("target"));
            assertEquals(Map.of("text", "hé"), req.get("body"));
            assertTrue(Ops.list(req.get("headers")).contains(List.of("x-two", "2")));
            assertEquals(start.get("op"), end.get("op"));
            assertEquals(200L, Ops.outcome(end).get("status"));
            Map<String, Object> response = Ops.map(Ops.outcome(end).get("response"));
            assertEquals(Map.of("text", "hé"), response.get("body"));
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void bytesChunkedAndContinueBodiesArrive(Container container) throws Exception {
        with(container, "record", (engine, port) -> {
            byte[] binary = new byte[100_000];
            Arrays.fill(binary, (byte) 0xff);
            assertEquals(new String(binary, StandardCharsets.UTF_8), send(port, "/echo",
                    BodyPublishers.ofInputStream(() -> new ByteArrayInputStream(binary))).body());
            assertEquals("ab\ncd", send(port, "/reader", BodyPublishers.ofString("ab\ncd"))
                    .body());
            HttpRequest expect = HttpRequest.newBuilder(
                    URI.create("http://127.0.0.1:" + port + "/echo"))
                    .expectContinue(true).POST(BodyPublishers.ofString("go")).build();
            assertEquals("go", client.send(expect, BodyHandlers.ofString()).body());
            engine.ends(3);
            boolean untouched = leavesChunks(container);
            if (!untouched) {
                assertEquals(Map.of("b64", Base64.getEncoder().encodeToString(binary)),
                        request(engine, 0).get("body"));
            }
            // With "Expect: 100-continue" the SDK leaves the body to the handler.
            assertEquals(untouched ? List.of("unreadable", "unreadable") : List.of("unreadable"),
                    engine.frames("skip").stream().map(f -> f.get("reason")).toList());
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void aFormKeepsItsParameters(Container container) throws Exception {
        with(container, "record", (engine, port) -> {
            HttpResponse<String> answer = send(port, "/form?q=%C3%A9",
                    BodyPublishers.ofString("a=x+y&b=1&b=2"),
                    "content-type", "application/x-www-form-urlencoded");
            assertEquals("x y,\u00e9,[1, 2],3,[q]", answer.body());
            engine.ends(1);
            assertEquals(Map.of("text", "a=x+y&b=1&b=2"), request(engine, 0).get("body"));
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void bodiesWithNoCaptureSkipAndStillArrive(Container container) throws Exception {
        with(container, "record", (engine, port) -> {
            byte[] big = new byte[5 * 1024 * 1024];
            Arrays.fill(big, (byte) 'a');
            assertEquals(big.length, send(port, "/echo", BodyPublishers.ofByteArray(big))
                    .body().length());
            assertEquals(big.length, send(port, "/echo", BodyPublishers.ofInputStream(
                    () -> new ByteArrayInputStream(big))).body().length());
            String parts = "--b\r\ncontent-disposition: form-data; name=\"f\"\r\n\r\n"
                    + "file\r\n--b--\r\n";
            assertEquals("file", send(port, "/multipart", BodyPublishers.ofString(parts),
                    "content-type", "multipart/form-data; boundary=b").body());
            engine.ends(3);
            String chunked = leavesChunks(container) ? "unreadable" : "too_large";
            assertEquals(List.of("too_large", chunked, "unreadable"),
                    engine.frames("skip").stream().map(s -> s.get("reason")).toList());
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void aPausedUploadSkipsAndStillArrives(Container container) throws Exception {
        with(container, "record", (engine, port) -> {
            try (Socket socket = new Socket("127.0.0.1", port)) {
                OutputStream out = socket.getOutputStream();
                out.write(("POST /echo HTTP/1.1\r\nhost: x\r\ncontent-length: 4\r\n"
                        + "connection: close\r\n\r\nab").getBytes(StandardCharsets.US_ASCII));
                out.flush();
                Thread.sleep(700);
                out.write("cd".getBytes(StandardCharsets.US_ASCII));
                out.flush();
                String answer = new String(socket.getInputStream().readAllBytes(),
                        StandardCharsets.UTF_8);
                assertTrue(answer.contains("abcd"), answer);
            }
            engine.ends(1);
            assertEquals("unreadable", engine.frames("skip").get(0).get("reason"));
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void aHandlerThatIgnoresTheBodyIsNotStalled(Container container) throws Exception {
        with(container, "record", (engine, port) -> {
            try (Socket socket = new Socket("127.0.0.1", port)) {
                socket.getOutputStream().write(("POST /ignore HTTP/1.1\r\nhost: x\r\n"
                        + "content-length: 4\r\n\r\n").getBytes(StandardCharsets.US_ASCII));
                long start = System.nanoTime();
                InputStream in = socket.getInputStream();
                ByteArrayOutputStream head = new ByteArrayOutputStream();
                byte[] chunk = new byte[512];
                while (!head.toString(StandardCharsets.UTF_8).contains("ignored")) {
                    int read = in.read(chunk);
                    assertTrue(read >= 0, head.toString(StandardCharsets.UTF_8));
                    head.write(chunk, 0, read);
                }
                assertTrue((System.nanoTime() - start) < 2_000_000_000L);
            }
            engine.ends(1);
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void failuresSendTheirStatusAndError(Container container) throws Exception {
        with(container, "record", (engine, port) -> {
            engine.captureResponse = true;
            assertEquals(500, send(port, "/boom", null).statusCode());
            assertEquals(503, send(port, "/error", null).statusCode());
            assertEquals(500, send(port, "/status", null).statusCode());
            List<Map<String, Object>> ends = engine.ends(3);
            Map<String, Object> thrown = Ops.map(Ops.outcome(ends.get(0)).get("error"));
            assertEquals("java.lang.IllegalStateException", thrown.get("kind"));
            assertEquals("bug", thrown.get("message"));
            assertTrue(((String) thrown.get("frame"))
                    .startsWith("shop/TestServlet.java:"), thrown.toString());
            assertEquals(503L, Ops.outcome(ends.get(1)).get("status"));
            assertEquals(null, Ops.outcome(ends.get(1)).get("response"));
            Map<String, Object> soft = Ops.map(Ops.outcome(ends.get(2)).get("response"));
            assertTrue(Ops.list(soft.get("headers")).contains(List.of("x-kind", "soft")));
            assertEquals(Map.of("text", "broken" + System.lineSeparator()), soft.get("body"));
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void theWriterAndALargeResponse(Container container) throws Exception {
        with(container, "record", (engine, port) -> {
            engine.captureResponse = true;
            String expected = "café" + System.lineSeparator() + "7 true \ud83d\ude00";
            assertEquals(expected, send(port, "/writer", null).body());
            assertEquals(5 << 20, send(port, "/big-response", null).body().length());
            List<Map<String, Object>> ends = engine.ends(2);
            Map<String, Object> first = Ops.map(Ops.outcome(ends.get(0)).get("response"));
            assertEquals(Map.of("text", expected), first.get("body"));
            assertEquals(null, Ops.outcome(ends.get(1)).get("response"));
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void asyncRequestsEndWhenTheirWorkEnds(Container container) throws Exception {
        with(container, "record", (engine, port) -> {
            engine.captureResponse = true;
            String answer = send(port, "/async", null).body();
            Map<String, Object> end = engine.end();
            assertEquals(end.get("op") + " 1", answer);
            assertEquals(Map.of("v", List.of(1L)), Ops.ticks(end).get("values"));
            assertEquals(Map.of("text", answer),
                    Ops.map(Ops.outcome(end).get("response")).get("body"));
            String again = send(port, "/dispatch", BodyPublishers.ofString("kept")).body();
            Map<String, Object> second = engine.ends(2).get(1);
            assertEquals(second.get("op") + " kept", again);
            assertEquals(500, send(port, "/dispatch?boom", BodyPublishers.ofString("z"))
                    .statusCode());
            assertEquals("java.lang.IllegalStateException", Ops.map(Ops.outcome(
                    engine.ends(3).get(2)).get("error")).get("kind"));
            assertEquals("io", send(port, "/async-io", BodyPublishers.ofString("io")).body());
            engine.ends(4);
            assertEquals(4, engine.frames("end").size());
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void aClientThatLeavesIsNoSuccess(Container container) throws Exception {
        with(container, "record", (engine, port) -> {
            try (Socket socket = new Socket("127.0.0.1", port)) {
                socket.setSoLinger(true, 0);
                socket.getOutputStream().write("GET /forever HTTP/1.1\r\nhost: x\r\n\r\n"
                        .getBytes(StandardCharsets.US_ASCII));
                socket.getInputStream().read(new byte[100]);
            }
            Map<String, Object> outcome = Ops.outcome(engine.end());
            assertEquals(499L, outcome.get("status"), outcome.toString());
            assertEquals(null, outcome.get("error"));
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void manyRequestsAtOnceKeepTheirOwnOps(Container container) throws Exception {
        with(container, "record", (engine, port) -> {
            List<CompletableFuture<HttpResponse<String>>> answers = new ArrayList<>();
            for (int i = 0; i < 100; i++) {
                answers.add(client.sendAsync(HttpRequest.newBuilder(
                        URI.create("http://127.0.0.1:" + port + "/op?" + i)).build(),
                        BodyHandlers.ofString()));
            }
            Set<String> seen = new java.util.HashSet<>();
            for (CompletableFuture<HttpResponse<String>> answer : answers) {
                seen.add(answer.get().body());
            }
            assertEquals(100, seen.size());
            engine.ends(100);
            assertEquals(seen, engine.frames("end").stream().map(e -> e.get("op"))
                    .collect(java.util.stream.Collectors.toSet()));
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void replayUsesTheOpHeaderAndFailsClosed(Container container) throws Exception {
        with(container, "replay", (engine, port) -> {
            assertEquals("op-7", send(port, "/op", null, "x-reproit-op", "op-7").body());
            assertEquals(Map.of(), Ops.ticks(engine.end()));
            HttpResponse<String> none = send(port, "/op", null);
            assertEquals(500, none.statusCode());
            assertTrue(none.body().startsWith("reproit: replay has no recorded data"));
        });
    }

    @ParameterizedTest
    @EnumSource(Container.class)
    void withNoEngineTheAppWorksAsBefore(Container container) throws Exception {
        with(container, "record", (engine, port) -> {
            engine.environment.put("REPROIT_CONTROL", "127.0.0.1:1");
            engine.use();
            assertEquals("body", send(port, "/echo", BodyPublishers.ofString("body")).body());
            assertEquals("null", send(port, "/op", null).body());
            assertEquals("io", send(port, "/async-io", BodyPublishers.ofString("io")).body());
            engine.environment.remove("REPROIT_CONTROL");
            engine.use();
            assertEquals("body", send(port, "/echo", BodyPublishers.ofString("body")).body());
        });
    }

}
