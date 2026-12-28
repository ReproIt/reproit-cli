package com.reproit.grpc;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.reproit.FakeEngine;
import com.reproit.Ops;
import com.reproit.Reproit;
import com.reproit.internal.Hosts;
import io.grpc.BindableService;
import io.grpc.CallOptions;
import io.grpc.ManagedChannel;
import io.grpc.Metadata;
import io.grpc.MethodDescriptor;
import io.grpc.Server;
import io.grpc.ServerCall;
import io.grpc.ServerCallHandler;
import io.grpc.ServerInterceptor;
import io.grpc.ServerInterceptors;
import io.grpc.ServerServiceDefinition;
import io.grpc.StatusRuntimeException;
import io.grpc.inprocess.InProcessChannelBuilder;
import io.grpc.inprocess.InProcessServerBuilder;
import io.grpc.stub.ClientCalls;
import io.grpc.stub.ServerCalls;
import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.util.Base64;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;

/** Unary calls through real interceptors and an in-process channel. */
@Timeout(30)
class GrpcTest {
    private static final MethodDescriptor.Marshaller<String> TEXT =
            new MethodDescriptor.Marshaller<>() {
                @Override
                public InputStream stream(String value) {
                    return new ByteArrayInputStream(value.getBytes(StandardCharsets.UTF_8));
                }

                @Override
                public String parse(InputStream stream) {
                    try {
                        return new String(stream.readAllBytes(), StandardCharsets.UTF_8);
                    } catch (IOException e) {
                        throw new IllegalStateException(e);
                    }
                }
            };

    private static final MethodDescriptor<String, String> METHOD = MethodDescriptor
            .<String, String>newBuilder(TEXT, TEXT)
            .setType(MethodDescriptor.MethodType.UNARY)
            .setFullMethodName("shop.Orders/Get")
            .build();

    private static BindableService service() {
        return () -> ServerServiceDefinition.builder("shop.Orders")
                .addMethod(METHOD, ServerCalls.asyncUnaryCall((request, answer) -> {
                    if (request.equals("boom")) {
                        throw new IllegalStateException("bug");
                    }
                    answer.onNext(request + " " + (Reproit.currentOp() != null));
                    answer.onCompleted();
                }))
                .build();
    }

    @Test
    void aUnaryCallIsOneOpAndTheClientSendsItsHeaders() throws Exception {
        AtomicReference<Metadata> seen = new AtomicReference<>();
        ServerInterceptor spy = new ServerInterceptor() {
            @Override
            public <Q, A> ServerCall.Listener<Q> interceptCall(
                    ServerCall<Q, A> call, Metadata headers, ServerCallHandler<Q, A> next) {
                seen.set(headers);
                return next.startCall(call, headers);
            }
        };
        String name = InProcessServerBuilder.generateName();
        try (FakeEngine engine = new FakeEngine()) {
            engine.captureResponse = true;
            Server server = InProcessServerBuilder.forName(name)
                    .addService(ServerInterceptors.intercept(
                            service(), new ReproitServerInterceptor(), spy))
                    .build().start();
            ManagedChannel channel = InProcessChannelBuilder.forName(name)
                    .intercept(new ReproitClientInterceptor()).build();
            try {
                String op = Ops.inOp(() -> {
                    assertEquals("7 true", ClientCalls.blockingUnaryCall(
                            channel, METHOD, CallOptions.DEFAULT, "7"));
                    return Reproit.currentOp();
                });
                assertEquals(op, seen.get().get(Metadata.Key.of(
                        Hosts.OP_HEADER, Metadata.ASCII_STRING_MARSHALLER)));
                assertThrows(StatusRuntimeException.class, () -> ClientCalls.blockingUnaryCall(
                        channel, METHOD, CallOptions.DEFAULT, "boom"));
                List<Map<String, Object>> ends = engine.ends(3);
                Map<String, Object> start = Ops.map(engine.frames("start").stream()
                        .filter(f -> "/grpc/shop.Orders/Get".equals(
                                Ops.map(f.get("req")).get("target")))
                        .findFirst().orElseThrow().get("req"));
                assertEquals("JOB", start.get("method"));
                assertEquals(3, ends.size());
                assertTrue(ends.stream().anyMatch(end ->
                        Long.valueOf(500).equals(Ops.outcome(end).get("status"))));
            } finally {
                channel.shutdownNow();
                server.shutdownNow();
            }
        }
    }

    /** A server process as in replay: register, then replayJobs, which exits. */
    public static final class ReplayMain {
        public static void main(String[] args) {
            ReproitGrpc.register(service());
            Reproit.replayJobs();
            throw new IllegalStateException("replayJobs did not exit");
        }
    }

    private static int replay(FakeEngine engine) throws Exception {
        ProcessBuilder builder = new ProcessBuilder(System.getProperty("java.home") + "/bin/java",
                "-cp", System.getProperty("java.class.path"), ReplayMain.class.getName());
        builder.environment().putAll(engine.environment);
        builder.environment().put("REPROIT_REPLAY_JOB", "grpc/shop.Orders/Get");
        builder.environment().put("REPROIT_REPLAY_OP", "op-1");
        Process process = builder.inheritIO().start();
        assertTrue(process.waitFor(20, TimeUnit.SECONDS));
        return process.exitValue();
    }

    @Test
    void aRecordedCallReplaysWithNoServer() throws Exception {
        try (FakeEngine engine = new FakeEngine("replay")) {
            engine.payload = "{\"message_b64\":\""
                    + Base64.getEncoder().encodeToString("boom".getBytes(StandardCharsets.UTF_8))
                    + "\"}";
            assertEquals(0, replay(engine));
            assertEquals(500L, Ops.outcome(engine.end()).get("status"));
        }
    }
}
