package com.reproit.servlet;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.reproit.FakeEngine;
import com.reproit.Ops;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpRequest.BodyPublishers;
import java.net.http.HttpResponse;
import java.net.http.HttpResponse.BodyHandlers;
import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.springframework.boot.SpringApplication;
import org.springframework.context.ConfigurableApplicationContext;
import shop.SpringApp;

/** Spring Boot turns a handler exception into a response. The capture still names it. */
@Timeout(60)
class SpringTest {
    private final HttpClient client = HttpClient.newBuilder()
            .version(HttpClient.Version.HTTP_1_1).build();

    private HttpResponse<String> send(int port, String path, String json) throws Exception {
        HttpRequest.Builder request = HttpRequest.newBuilder(
                URI.create("http://127.0.0.1:" + port + path));
        if (json != null) {
            request.header("content-type", "application/json")
                    .POST(BodyPublishers.ofString(json));
        }
        return client.send(request.build(), BodyHandlers.ofString());
    }

    @Test
    void springBootRecordsBodiesErrorsAndAsyncHandlers() throws Exception {
        try (FakeEngine engine = new FakeEngine();
                ConfigurableApplicationContext app = SpringApplication.run(SpringApp.class,
                        "--server.port=0", "--server.address=127.0.0.1",
                        "--spring.main.banner-mode=off", "--logging.level.root=off")) {
            engine.captureResponse = true;
            int port = app.getEnvironment().getProperty("local.server.port", Integer.class);
            String order = "{\"id\":1,\"total\":5}";
            assertEquals(order, send(port, "/orders", order).body());
            assertEquals(500, send(port, "/broken", null).statusCode());
            assertEquals("own", send(port, "/handled", null).body());
            String later = send(port, "/later", null).body();
            List<Map<String, Object>> ends = engine.ends(4);
            assertEquals(Map.of("text", order),
                    Ops.map(engine.frames("start").get(0).get("req")).get("body"));
            Map<String, Object> broken = Ops.map(Ops.outcome(ends.get(1)).get("error"));
            assertEquals("java.lang.IllegalStateException", broken.get("kind"));
            assertEquals("no price", broken.get("message"));
            assertTrue(((String) broken.get("frame")).startsWith("shop/SpringApp.java:"),
                    broken.toString());
            assertEquals("java.lang.UnsupportedOperationException",
                    Ops.map(Ops.outcome(ends.get(2)).get("error")).get("kind"));
            assertEquals(ends.get(3).get("op"), later);
            assertEquals(4, engine.frames("end").size());
        }
    }
}
