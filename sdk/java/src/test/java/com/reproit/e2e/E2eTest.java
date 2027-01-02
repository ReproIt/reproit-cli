package com.reproit.e2e;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.reproit.internal.Json;
import com.sun.net.httpserver.HttpServer;
import java.io.File;
import java.io.IOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.net.http.HttpResponse.BodyHandlers;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Comparator;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.Executors;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.TimeUnit;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import java.util.stream.IntStream;
import java.util.stream.Stream;
import javax.tools.ToolProvider;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Tag;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;

/**
 * The golden flow with the real {@code reproit} binary, a real Postgres and Redis, and the app of
 * {@code src/test/resources/e2e}: record, stop every dependency, replay offline, fix, keep, check.
 * A missing binary or tool is a failure. A run without them leaves out the tag {@code e2e}.
 */
@Tag("e2e")
@Timeout(value = 8, unit = TimeUnit.MINUTES)
class E2eTest {
    private static final int OVERLAPPING = 10;
    private static final int RACE_REQUESTS = 120;
    // Every order of the race test has this offset, and each fifth one has no price.
    private static final int RACE_ID = 1000;
    private static final String FIX_FROM = "int cents = price;";
    private static final String FIX_TO = "int cents = price == null ? 0 : price;";

    private final Path repo = Path.of(System.getProperty("reproit.repo"));
    private final String reproit = System.getProperty("reproit.bin");
    private final String java = System.getProperty("java.home") + "/bin/java";
    private Path tmp;
    private Path project;
    private Map<String, String> urls;
    private String source;
    private HttpServer mock;
    private Process proxy;
    private volatile CountDownLatch arrived;

    private record Result(int code, String out) {}

    private Process start(Path cwd, Map<String, String> env, Path out, String... command)
            throws IOException {
        ProcessBuilder builder = new ProcessBuilder(command).directory(cwd.toFile())
                .redirectOutput(out.toFile())
                .redirectError(ProcessBuilder.Redirect.appendTo(tmp.resolve("stderr").toFile()));
        env.forEach((name, value) -> {
            if (value == null) {
                builder.environment().remove(name);
            } else {
                builder.environment().put(name, value);
            }
        });
        return builder.start();
    }

    private Result run(Path cwd, Map<String, String> env, String... command) throws Exception {
        Path out = Files.createTempFile(tmp, "out", ".txt");
        Process process = start(cwd, env, out, command);
        if (!process.waitFor(120, TimeUnit.SECONDS)) {
            process.destroyForcibly();
            throw new AssertionError("timed out: " + String.join(" ", command));
        }
        return new Result(process.exitValue(), Files.readString(out));
    }

    private String ok(Path cwd, Map<String, String> env, String... command) throws Exception {
        Result result = run(cwd, env, command);
        assertEquals(0, result.code(), String.join(" ", command) + "\n" + result.out()
                + Files.readString(tmp.resolve("stderr"), StandardCharsets.ISO_8859_1));
        return result.out();
    }

    private void services(String action) throws Exception {
        Result result = run(tmp, Map.of(), "bash",
                repo.resolve("scripts/e2e-services.sh").toString(), action,
                tmp.resolve("svc").toString());
        assertEquals(0, result.code(), result.out()
                + Files.readString(tmp.resolve("stderr"), StandardCharsets.ISO_8859_1));
        if (action.equals("start")) {
            urls = new HashMap<>();
            Pattern.compile("(?m)^(\\w+)=(\\S+)$").matcher(result.out()).results()
                    .forEach(m -> urls.put(m.group(1), m.group(2)));
        }
    }

    private static int freePort() {
        for (int tries = 0; tries < 200; tries++) {
            int port = ThreadLocalRandom.current().nextInt(2000, 10000);
            try (ServerSocket probe =
                    new ServerSocket(port, 1, InetAddress.getLoopbackAddress())) {
                return probe.getLocalPort();
            } catch (IOException e) {
                // In use, so try another one.
            }
        }
        throw new AssertionError("no free port from 2000 to 9999");
    }

    private void build(String code) throws IOException {
        Path file = project.resolve("E2eApp.java");
        Files.writeString(file, code);
        int result = ToolProvider.getSystemJavaCompiler().run(null, null, null, "--release", "17",
                "-proc:none", "-classpath", System.getProperty("java.class.path"), "-d",
                project.resolve("out").toString(), file.toString());
        assertEquals(0, result, "javac");
    }

    private String[] app(String... args) {
        String classpath = project.resolve("out") + File.pathSeparator
                + System.getProperty("java.class.path");
        return Stream.concat(Stream.of(java, "-cp", classpath, "E2eApp"), Arrays.stream(args))
                .toArray(String[]::new);
    }

    private static String[] with(String[] tail, String... head) {
        return Stream.concat(Arrays.stream(head), Arrays.stream(tail)).toArray(String[]::new);
    }

    @BeforeEach
    void setUp() throws Exception {
        assertTrue(Files.isExecutable(Path.of(reproit)),
                "no reproit binary at " + reproit + ": run cargo build -p reproit-cli");
        // Short, because the Postgres socket path in it has a limit of about 100 bytes.
        tmp = Files.createTempDirectory("rj").toRealPath();
        project = Files.createDirectory(tmp.resolve("proj"));
        services("start");
        // The app reads a JDBC URL, which is what a Java app has in its settings.
        URI database = URI.create(urls.get("DATABASE_URL"));
        ok(tmp, Map.of(), "psql", database.toString(), "-v", "ON_ERROR_STOP=1", "-c",
                "CREATE TABLE orders (id int primary key, item text not null, price_cents int);"
                        + " INSERT INTO orders VALUES (7,'lamp',NULL),(8,'desk',4900);"
                        + " INSERT INTO orders SELECT i, 'item', CASE WHEN i % 5 > 0 THEN i END"
                        + " FROM generate_series(" + RACE_ID + ", "
                        + (RACE_ID + RACE_REQUESTS - 1) + ") i");
        ok(tmp, Map.of(), "redis-cli", "-u", urls.get("REDIS_URL"), "SET", "discount:7", "10");
        String[] login = database.getUserInfo().split(":");
        urls.put("DATABASE_URL", "jdbc:postgresql://127.0.0.1:" + database.getPort()
                + database.getPath() + "?user=" + login[0] + "&password=" + login[1]);
        // Holds each request until all of them are in flight. They overlap, and each capture
        // still has only its own calls. The job test sends one request, so it opens the latch.
        arrived = new CountDownLatch(OVERLAPPING);
        mock = HttpServer.create(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 200);
        mock.setExecutor(Executors.newCachedThreadPool());
        mock.createContext("/rates", exchange -> {
            arrived.countDown();
            try {
                arrived.await(20, TimeUnit.SECONDS);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
            byte[] body = "{\"rate\":1.5}".getBytes(StandardCharsets.UTF_8);
            exchange.sendResponseHeaders(200, body.length);
            exchange.getResponseBody().write(body);
            exchange.close();
        });
        mock.start();
        urls.put("MOCK_URL", "http://127.0.0.1:" + mock.getAddress().getPort());
        source = Files.readString(Path.of("src/test/resources/e2e/E2eApp.java"));
        assertNotEquals(source, source.replace(FIX_FROM, FIX_TO));
        build(source);
    }

    @AfterEach
    void tearDown() throws Exception {
        if (proxy != null && proxy.isAlive()) {
            proxy.descendants().forEach(ProcessHandle::destroyForcibly);
            proxy.destroyForcibly();
        }
        if (mock != null) {
            mock.stop(0);
        }
        if (tmp != null) {
            services("stop");
            try (Stream<Path> paths = Files.walk(tmp)) {
                paths.sorted(Comparator.reverseOrder()).forEach(path -> path.toFile().delete());
            }
        }
    }

    private void init(String... command) throws Exception {
        ok(project, Map.of(), with(command, reproit, "init", "--"));
        Path config = project.resolve(".reproit/config.toml");
        Files.writeString(config, Files.readString(config).replaceAll(
                "(?m)^(control|http|postgres|redis) = \"127\\.0\\.0\\.1:\\d+\"",
                "$1 = \"127.0.0.1:0\""));
    }

    // Replay, fix, keep, check, and the regression, with no dependency running.
    private void goldenFlow() throws Exception {
        services("stop");
        mock.stop(0);
        Map<String, String> offline = new HashMap<>();
        offline.put("DATABASE_URL", null);
        offline.put("REDIS_URL", null);
        offline.put("MOCK_URL", urls.get("MOCK_URL"));
        List<?> bugs = (List<?>) ((Map<?, ?>) Json.parse(
                ok(project, offline, reproit, "bugs", "--json"))).get("bugs");
        assertEquals(1, bugs.size(), bugs + "\n"
                + Files.readString(tmp.resolve("stderr"), StandardCharsets.ISO_8859_1));
        String id = (String) ((Map<?, ?>) bugs.get(0)).get("id");
        String failing = run(project, offline, reproit, id, "--json").out();
        Map<?, ?> replay = (Map<?, ?>) Json.parse(failing);
        assertEquals("still_fails", replay.get("result"), failing);
        assertEquals(0L, replay.get("upstream_sockets"), failing);
        assertEquals("java.lang.NullPointerException",
                ((Map<?, ?>) replay.get("error")).get("kind"), failing);
        build(source.replace(FIX_FROM, FIX_TO));
        String fixed = run(project, offline, reproit, id, "--json").out();
        assertEquals("fixed", ((Map<?, ?>) Json.parse(fixed)).get("result"), fixed);
        ok(project, offline, reproit, "keep", id);
        Result pass = run(project, offline, reproit, "check");
        assertTrue(pass.code() == 0 && pass.out().contains("PASS"), pass.out());
        build(source);
        Result regression = run(project, offline, reproit, "check");
        assertTrue(regression.code() == 1 && regression.out().contains("REGRESSION"),
                regression.out());
    }

    private void stopProxy() throws Exception {
        proxy.destroy();
        assertTrue(proxy.waitFor(30, TimeUnit.SECONDS), "reproit proxy did not exit on SIGTERM");
    }

    // Starts the app under the proxy and returns its port.
    private int serve() throws Exception {
        int port = freePort();
        urls.put("PORT", String.valueOf(port));
        proxy = start(project, urls, tmp.resolve("proxy.out"),
                with(app(), reproit, "proxy", "--"));
        for (int i = 0; ; i++) {
            try (Socket probe = new Socket("127.0.0.1", port)) {
                break;
            } catch (IOException e) {
                assertTrue(i < 300 && proxy.isAlive(), "the app did not start\n"
                        + Files.readString(tmp.resolve("stderr"), StandardCharsets.ISO_8859_1));
                Thread.sleep(200);
            }
        }
        return port;
    }

    private static List<CompletableFuture<HttpResponse<String>>> get(int port, int... ids) {
        HttpClient client = HttpClient.newBuilder().version(HttpClient.Version.HTTP_1_1).build();
        List<CompletableFuture<HttpResponse<String>>> sent = new ArrayList<>();
        for (int id : ids) {
            sent.add(client.sendAsync(HttpRequest.newBuilder(
                    URI.create("http://127.0.0.1:" + port + "/orders/" + id)).build(),
                    BodyHandlers.ofString()));
        }
        return sent;
    }

    @Test
    void recordReplayFixKeepCheck() throws Exception {
        init(app());
        List<CompletableFuture<HttpResponse<String>>> sent = get(serve(),
                IntStream.range(0, OVERLAPPING).map(i -> i == 5 ? 7 : 8).toArray());
        for (int i = 0; i < OVERLAPPING; i++) {
            assertEquals(i == 5 ? 500 : 200, sent.get(i).get().statusCode());
        }
        stopProxy();
        goldenFlow();
    }

    // The engine lets the shim run handlers before their start arrives, and the calls of each
    // request must still go to its own capture.
    @Test
    void overlappingRequestsKeepTheirOwnCalls() throws Exception {
        init(app());
        Files.writeString(project.resolve(".reproit/config.toml"),
                "\n[record]\ncooldown_secs = 0\n", StandardOpenOption.APPEND);
        int[] ids = IntStream.range(RACE_ID, RACE_ID + RACE_REQUESTS).toArray();
        int port = serve();
        // The engine gives the permission after it saw tagged calls, so a first wave makes some.
        List<CompletableFuture<HttpResponse<String>>> sent =
                get(port, Arrays.copyOf(ids, OVERLAPPING));
        sent.forEach(CompletableFuture::join);
        sent.addAll(get(port, Arrays.copyOfRange(ids, OVERLAPPING, ids.length)));
        for (int i = 0; i < ids.length; i++) {
            assertEquals(ids[i] % 5 == 0 ? 500 : 200, sent.get(i).get().statusCode());
        }
        stopProxy();
        Map<?, ?> list = (Map<?, ?>) Json.parse(ok(project, urls, reproit, "list", "--json"));
        List<?> bugs = (List<?>) list.get("bugs");
        assertEquals(RACE_REQUESTS / 5, bugs.size(),
                Files.readString(tmp.resolve("stderr"), StandardCharsets.ISO_8859_1));
        assertEquals(0L, list.get("dropped_ambiguous"), list.toString());
        Set<String> seen = new HashSet<>();
        for (Object bug : bugs) {
            String shown = ok(project, urls, reproit, "show",
                    (String) ((Map<?, ?>) bug).get("id"), "--full", "--json");
            Map<?, ?> capture = (Map<?, ?>) Json.parse(shown);
            Matcher target = Pattern.compile("/orders/(\\d+)").matcher(shown);
            assertTrue(target.find(), shown);
            assertTrue(seen.add(target.group(1)), shown);
            String calls = Json.write(capture.get("calls"), 1 << 20);
            // The statement, the discount, and the rate, each with this order only.
            assertEquals(3L, capture.get("call_count"), shown);
            assertTrue(calls.contains("discount:" + target.group(1)), shown);
            assertTrue(Pattern.compile("\\b1[01]\\d\\d\\b").matcher(calls).results()
                    .allMatch(m -> m.group().equals(target.group(1))), shown);
        }
        String log = Files.readString(tmp.resolve("stderr"), StandardCharsets.ISO_8859_1);
        assertFalse(Pattern.compile("dropped_\\w+\\W+[1-9]").matcher(log).find(), log);
    }

    @Test
    void aQueueJobRecordReplayFixKeepCheck() throws Exception {
        arrived = new CountDownLatch(1);
        init(app("worker"));
        ok(tmp, Map.of(), "redis-cli", "-u", urls.get("REDIS_URL"), "RPUSH", "jobs", "7");
        proxy = start(project, urls, tmp.resolve("proxy.out"),
                with(app("worker"), reproit, "proxy", "--"));
        assertTrue(proxy.waitFor(60, TimeUnit.SECONDS), "the worker did not end");
        goldenFlow();
    }
}
