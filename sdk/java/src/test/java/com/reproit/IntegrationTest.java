package com.reproit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.rabbitmq.client.AMQP;
import com.reproit.internal.Hosts;
import com.reproit.jedis.ReproitJedis;
import com.reproit.kafka.ReproitProducerInterceptor;
import com.reproit.lettuce.ReproitRedisClient;
import com.reproit.rabbit.ReproitRabbit;
import io.lettuce.core.RedisClient;
import io.lettuce.core.RedisURI;
import io.lettuce.core.api.StatefulRedisConnection;
import io.lettuce.core.protocol.ProtocolVersion;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.stream.Stream;
import org.apache.kafka.clients.producer.ProducerRecord;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import redis.clients.jedis.DefaultJedisClientConfig;
import redis.clients.jedis.HostAndPort;
import redis.clients.jedis.Jedis;
import redis.clients.jedis.Pipeline;

/** The Redis, Kafka, and RabbitMQ helpers, and the core without any optional library. */
@Timeout(30)
class IntegrationTest {
    // The commands after the setup of the connection.
    private static List<String> sent(FakeRedis redis) {
        return redis.connections.stream().flatMap(List::stream)
                .filter(c -> !c.startsWith("CLIENT") && !c.startsWith("HELLO")
                        && !c.startsWith("PING"))
                .toList();
    }

    @Test
    void jedisTagsEachCommandAndKeepsTheRepliesInStep() throws Exception {
        try (FakeEngine engine = new FakeEngine(); FakeRedis redis = new FakeRedis();
                Jedis jedis = new Jedis(ReproitJedis.connection(
                        new HostAndPort("127.0.0.1", redis.port()),
                        DefaultJedisClientConfig.builder().build()))) {
            assertEquals("a", jedis.get("a"));
            String op = Ops.inOp(() -> {
                assertEquals("b", jedis.get("b"));
                Pipeline pipeline = jedis.pipelined();
                var first = pipeline.get("c");
                var second = pipeline.get("d");
                pipeline.sync();
                assertEquals("cd", first.get() + second.get());
                var transaction = jedis.multi();
                transaction.set("k", "v");
                transaction.exec();
                return Reproit.currentOp();
            });
            assertEquals("e", jedis.get("e"));
            String tag = "REPROIT.OP " + op;
            assertEquals(List.of("GET a", tag, "GET b", tag, "GET c", tag, "GET d", tag,
                    "MULTI", "SET k v", "EXEC", "GET e"), sent(redis));
        }
    }

    @Test
    void aRefusedTagKeepsTheRepliesInStep() throws Exception {
        try (FakeEngine engine = new FakeEngine(); FakeRedis redis = new FakeRedis();
                Jedis jedis = new Jedis(ReproitJedis.connection(
                        new HostAndPort("127.0.0.1", redis.port()),
                        DefaultJedisClientConfig.builder().build()))) {
            redis.refuseTag = true;
            Ops.inOp(() -> {
                assertEquals("a", jedis.get("a"));
                assertEquals("b", jedis.get("b"));
                return null;
            });
        }
    }

    @Test
    void aServerThatIsNotAProxyGetsNoTag() throws Exception {
        try (FakeEngine engine = new FakeEngine(); FakeRedis redis = new FakeRedis()) {
            engine.environment.put("REPROIT_REDIS_PROXY", "127.0.0.1:1");
            engine.use();
            try (Jedis jedis = new Jedis(ReproitJedis.connection(
                    new HostAndPort("127.0.0.1", redis.port()),
                    DefaultJedisClientConfig.builder().build()))) {
                Ops.inOp(() -> jedis.get("a"));
            }
            assertEquals(List.of("GET a"), sent(redis));
        }
    }

    @Test
    void lettuceTagsSyncAndAsyncCommands() throws Exception {
        try (FakeEngine engine = new FakeEngine(); FakeRedis redis = new FakeRedis()) {
            RedisURI uri = RedisURI.create("127.0.0.1", redis.port());
            RedisClient client = ReproitRedisClient.create(uri);
            client.setOptions(io.lettuce.core.ClientOptions.builder()
                    .protocolVersion(ProtocolVersion.RESP2).build());
            try (StatefulRedisConnection<String, String> connection = client.connect()) {
                assertEquals("a", connection.sync().get("a"));
                String op = Ops.inOp(() -> {
                    assertEquals("b", connection.sync().get("b"));
                    assertEquals("c", connection.async().get("c").get());
                    return Reproit.currentOp();
                });
                assertEquals("d", connection.sync().get("d"));
                String tag = "REPROIT.OP " + op;
                assertEquals(List.of("GET a", tag, "GET b", tag, "GET c", "GET d"), sent(redis));
            } finally {
                client.shutdown();
            }
        }
    }

    @Test
    void kafkaAndRabbitMessagesCarryTheOp() throws Exception {
        try (FakeEngine engine = new FakeEngine();
                ReproitProducerInterceptor<String, String> kafka =
                        new ReproitProducerInterceptor<>()) {
            ProducerRecord<String, String> record = new ProducerRecord<>("t", "k", "v");
            AMQP.BasicProperties properties = new AMQP.BasicProperties.Builder()
                    .headers(Map.of("own", "1")).contentType("text/plain").build();
            assertSame(record, kafka.onSend(record));
            assertSame(properties, ReproitRabbit.tag(properties));
            Ops.inOp(() -> {
                String op = Reproit.currentOp();
                ProducerRecord<String, String> tagged = kafka.onSend(kafka.onSend(record));
                assertEquals(1, tagged.headers().toArray().length);
                assertEquals(op, new String(tagged.headers().lastHeader("reproit-op").value(),
                        StandardCharsets.US_ASCII));
                AMQP.BasicProperties rabbit = ReproitRabbit.tag(properties);
                assertEquals(Map.of("own", "1", "reproit-op", op), rabbit.getHeaders());
                assertEquals("text/plain", rabbit.getContentType());
                assertEquals(op, ReproitRabbit.tag(null).getHeaders().get("reproit-op"));
                return Hosts.OP_HEADER;
            });
        }
    }

    @Test
    void theCoreLoadsWithNoOptionalLibrary() throws Exception {
        Path classes = Path.of("target/classes");
        List<String> names = new ArrayList<>();
        try (Stream<Path> files = Files.walk(classes)) {
            files.map(file -> classes.relativize(file).toString())
                    .filter(file -> file.endsWith(".class"))
                    .filter(file -> !file.matches(
                            "com/reproit/(servlet|grpc|jedis|lettuce|kafka|rabbit)/.*"))
                    .forEach(file -> names.add(
                            file.substring(0, file.length() - 6).replace('/', '.')));
        }
        assertTrue(names.size() > 30, names.toString());
        try (URLClassLoader alone = new URLClassLoader(new URL[] {classes.toUri().toURL()},
                ClassLoader.getPlatformClassLoader())) {
            for (String name : names) {
                Class<?> loaded = Class.forName(name, true, alone);
                loaded.getDeclaredMethods();
                loaded.getDeclaredConstructors();
                loaded.getDeclaredFields();
            }
            Object value = Class.forName("com.reproit.Reproit", true, alone)
                    .getMethod("newUuid").invoke(null);
            assertTrue(value != null);
        }
    }
}
