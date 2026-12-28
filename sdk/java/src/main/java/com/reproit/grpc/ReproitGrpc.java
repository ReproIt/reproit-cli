package com.reproit.grpc;

import com.reproit.Reproit;
import com.reproit.TypeRef;
import com.reproit.internal.Control;
import io.grpc.BindableService;
import io.grpc.HttpConnectProxiedSocketAddress;
import io.grpc.Metadata;
import io.grpc.MethodDescriptor;
import io.grpc.ProxyDetector;
import io.grpc.ServerCall;
import io.grpc.ServerMethodDefinition;
import io.grpc.Status;
import java.io.ByteArrayInputStream;
import java.net.InetSocketAddress;
import java.net.URI;
import java.util.Base64;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/** The replay of unary calls, and the recording proxy of a channel. */
public final class ReproitGrpc {
    private ReproitGrpc() {}

    /**
     * Makes each unary method replayable. Call it before {@link Reproit#replayJobs}, which then
     * runs a recorded call with no server and exits.
     */
    public static void register(BindableService... services) {
        for (BindableService service : services) {
            for (ServerMethodDefinition<?, ?> method : service.bindService().getMethods()) {
                if (method.getMethodDescriptor().getType() == MethodDescriptor.MethodType.UNARY) {
                    job(method);
                }
            }
        }
    }

    private static <Q, A> void job(ServerMethodDefinition<Q, A> method) {
        MethodDescriptor<Q, A> descriptor = method.getMethodDescriptor();
        Reproit.job("grpc/" + descriptor.getFullMethodName(),
                new TypeRef<Map<String, String>>() {},
                (payload, metadata) -> call(method, payload, metadata));
    }

    private static <Q, A> Object call(ServerMethodDefinition<Q, A> method,
            Map<String, String> payload, Map<String, String> metadata) throws Exception {
        MethodDescriptor<Q, A> descriptor = method.getMethodDescriptor();
        Q request = descriptor.parseRequest(new ByteArrayInputStream(
                Base64.getDecoder().decode(payload.get("message_b64"))));
        Metadata headers = new Metadata();
        metadata.forEach((name, value) -> headers.put(
                Metadata.Key.of(name, Metadata.ASCII_STRING_MARSHALLER), value));
        CompletableFuture<Status> closed = new CompletableFuture<>();
        ServerCall<Q, A> call = new ServerCall<>() {
            @Override
            public void request(int count) {
                // The one message is already here.
            }

            @Override
            public void sendHeaders(Metadata sent) {
                // No client reads them.
            }

            @Override
            public void sendMessage(A message) {
                // No client reads it.
            }

            @Override
            public void close(Status status, Metadata trailers) {
                closed.complete(status);
            }

            @Override
            public boolean isCancelled() {
                return false;
            }

            @Override
            public MethodDescriptor<Q, A> getMethodDescriptor() {
                return descriptor;
            }
        };
        ServerCall.Listener<Q> listener = method.getServerCallHandler().startCall(call, headers);
        listener.onMessage(request);
        listener.onHalfClose();
        Status status;
        try {
            status = closed.get(30, TimeUnit.SECONDS);
        } catch (ExecutionException | TimeoutException e) {
            throw new IllegalStateException("the replayed call did not close", e);
        }
        if (ReproitServerInterceptor.serverError(status)) {
            throw status.asRuntimeException();
        }
        return null;
    }

    /**
     * For {@code channelBuilder.proxyDetector(...)}: calls go through {@code HTTP_PROXY}, which
     * gRPC does not read by itself.
     */
    public static ProxyDetector proxyDetector() {
        String proxy = Control.get().enabled()
                ? Control.get().environment("HTTP_PROXY") : null;
        URI uri = proxy == null || proxy.isEmpty() ? null : URI.create(proxy);
        return target -> {
            if (uri == null || !(target instanceof InetSocketAddress address)) {
                return null;
            }
            return HttpConnectProxiedSocketAddress.newBuilder()
                    .setProxyAddress(new InetSocketAddress(uri.getHost(), uri.getPort()))
                    .setTargetAddress(address)
                    .build();
        };
    }
}
