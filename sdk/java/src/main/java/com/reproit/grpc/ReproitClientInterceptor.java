package com.reproit.grpc;

import com.reproit.Reproit;
import io.grpc.CallOptions;
import io.grpc.Channel;
import io.grpc.ClientCall;
import io.grpc.ClientInterceptor;
import io.grpc.ForwardingClientCall;
import io.grpc.Metadata;
import io.grpc.MethodDescriptor;
import java.net.URI;
import java.util.Map;

/**
 * Adds the Repro It headers to each outbound call of an operation: {@code x-reproit-op}, and the
 * trace headers for a channel whose authority is in {@code REPROIT_INTERNAL_HOSTS}.
 */
public final class ReproitClientInterceptor implements ClientInterceptor {
    @Override
    public <Q, A> ClientCall<Q, A> interceptCall(
            MethodDescriptor<Q, A> method, CallOptions options, Channel next) {
        Map<String, String> headers = headers(next.authority());
        ClientCall<Q, A> call = next.newCall(method, options);
        if (headers.isEmpty()) {
            return call;
        }
        return new ForwardingClientCall.SimpleForwardingClientCall<>(call) {
            @Override
            public void start(Listener<A> listener, Metadata metadata) {
                headers.forEach((name, value) -> {
                    Metadata.Key<String> key =
                            Metadata.Key.of(name, Metadata.ASCII_STRING_MARSHALLER);
                    metadata.discardAll(key);
                    metadata.put(key, value);
                });
                super.start(listener, metadata);
            }
        };
    }

    private static Map<String, String> headers(String authority) {
        URI uri;
        try {
            uri = URI.create("http://" + authority);
        } catch (IllegalArgumentException | NullPointerException e) {
            uri = URI.create("http://unknown.invalid");
        }
        return Reproit.outboundHeaders(uri);
    }
}
