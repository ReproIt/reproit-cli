package com.reproit.grpc;

import com.reproit.internal.ActiveOp;
import com.reproit.internal.Control;
import com.reproit.internal.ErrorIdentity;
import com.reproit.internal.Hosts;
import com.reproit.internal.Json;
import com.reproit.internal.Op;
import com.reproit.internal.Safe;
import io.grpc.ForwardingServerCall;
import io.grpc.ForwardingServerCallListener;
import io.grpc.Metadata;
import io.grpc.MethodDescriptor;
import io.grpc.ServerCall;
import io.grpc.ServerCallHandler;
import io.grpc.ServerInterceptor;
import io.grpc.Status;
import java.io.IOException;
import java.io.InputStream;
import java.util.Base64;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;

/**
 * Records each unary call as one operation, in the form of a job: the request message is its
 * payload. Register the same services with {@link ReproitGrpc#register} to replay them.
 * Streaming calls pass through unrecorded. In replay mode the interceptor does nothing.
 */
public final class ReproitServerInterceptor implements ServerInterceptor {
    @Override
    public <Q, A> ServerCall.Listener<Q> interceptCall(
            ServerCall<Q, A> call, Metadata headers, ServerCallHandler<Q, A> next) {
        Control control = Control.get();
        if (!control.enabled() || control.replay() || control.skipping()
                || call.getMethodDescriptor().getType() != MethodDescriptor.MethodType.UNARY) {
            return next.startCall(call, headers);
        }
        Recorded<Q, A> recorded = new Recorded<>(control, call, headers);
        return recorded.new Listener(next.startCall(recorded.call, headers));
    }

    private static final class Recorded<Q, A> {
        private final Control control;
        private final MethodDescriptor<Q, A> method;
        private final Metadata headers;
        private final ServerCall<Q, A> call;
        private volatile ActiveOp active;
        private volatile Q message;
        private volatile Object reply;

        Recorded(Control control, ServerCall<Q, A> server, Metadata headers) {
            this.control = control;
            this.method = server.getMethodDescriptor();
            this.headers = headers;
            this.call = new ForwardingServerCall.SimpleForwardingServerCall<>(server) {
                @Override
                public void sendMessage(A answer) {
                    reply = encode(method.getResponseMarshaller(), answer);
                    super.sendMessage(answer);
                }

                @Override
                public void close(Status status, Metadata trailers) {
                    // Before the answer goes out, because the client can end the process then.
                    end(status, null);
                    super.close(status, trailers);
                }
            };
        }

        private static <T> Object encode(MethodDescriptor.Marshaller<T> marshaller, T value) {
            try (InputStream in = marshaller.stream(value)) {
                byte[] bytes = in.readNBytes(ActiveOp.MAX_BODY_BYTES * 3 / 4 + 1);
                if (bytes.length > ActiveOp.MAX_BODY_BYTES * 3 / 4) {
                    return null;
                }
                Map<String, Object> payload = new LinkedHashMap<>();
                payload.put("message_b64", Base64.getEncoder().encodeToString(bytes));
                return payload;
            } catch (IOException | RuntimeException e) {
                return null;
            }
        }

        private void start() {
            try {
                String target = "/grpc/" + method.getFullMethodName();
                Object payload = encode(method.getRequestMarshaller(), message);
                Map<String, Object> start = payload == null
                        ? ActiveOp.skipFrame(target, Control.TOO_LARGE)
                        : ActiveOp.startFrame("JOB", target, metadata(),
                                ActiveOp.textBody(Json.write(payload, ActiveOp.MAX_BODY_BYTES)));
                String trace = header(Hosts.TRACE_HEADER);
                String parent = header(Hosts.PARENT_HEADER);
                active = ActiveOp.begin(control, null,
                        Op.validId(trace) ? trace : Op.newId(16),
                        Op.validId(parent) ? parent : null, start);
            } catch (RuntimeException e) {
                Safe.warn("a gRPC call runs without Repro It: " + e.getClass().getName());
            }
        }

        private String header(String name) {
            return headers.get(Metadata.Key.of(name, Metadata.ASCII_STRING_MARSHALLER));
        }

        private List<List<String>> metadata() {
            List<List<String>> pairs = ActiveOp.headers();
            for (String name : headers.keys()) {
                String lower = name.toLowerCase(Locale.ROOT);
                if (!lower.endsWith(Metadata.BINARY_HEADER_SUFFIX)) {
                    String value = header(lower);
                    if (value != null) {
                        pairs.add(List.of(lower, value));
                    }
                }
            }
            return pairs;
        }

        private void end(Status status, Throwable thrown) {
            ActiveOp op = active;
            if (op == null || op.ended()) {
                return;
            }
            boolean failed = thrown != null || serverError(status);
            Map<String, Object> error = null;
            if (thrown != null) {
                error = ErrorIdentity.of(thrown);
            } else if (failed && status.getCause() != null) {
                error = ErrorIdentity.of(status.getCause());
            } else if (failed) {
                error = new LinkedHashMap<>();
                error.put("kind", "grpc." + status.getCode());
                error.put("message", String.valueOf(status.getDescription()));
                error.put("frame", null);
            }
            Map<String, Object> response = null;
            if (!failed && op.captureResponse() && reply != null) {
                response = ActiveOp.response(200, ActiveOp.headers(), ActiveOp.textBody(
                        Json.write(reply, 2 * ActiveOp.MAX_BODY_BYTES)));
            }
            op.end(failed ? 500 : 200, error, response, false);
        }

        private Op.Scope attach() {
            ActiveOp op = active;
            return op == null || op.ended() ? () -> { } : Op.attach(op.op());
        }

        private final class Listener
                extends ForwardingServerCallListener.SimpleForwardingServerCallListener<Q> {
            Listener(ServerCall.Listener<Q> inner) {
                super(inner);
            }

            private void in(Runnable callback) {
                Op.Scope scope = attach();
                try {
                    callback.run();
                } catch (Throwable t) {
                    end(Status.UNKNOWN, t);
                    throw t;
                } finally {
                    scope.close();
                }
            }

            @Override
            public void onMessage(Q received) {
                message = received;
                in(() -> super.onMessage(received));
            }

            // The handler of a unary call runs here.
            @Override
            public void onHalfClose() {
                if (message != null) {
                    start();
                }
                in(super::onHalfClose);
            }

            @Override
            public void onReady() {
                in(super::onReady);
            }

            @Override
            public void onComplete() {
                in(super::onComplete);
            }

            @Override
            public void onCancel() {
                in(super::onCancel);
                ActiveOp op = active;
                // The client left before an answer: no success and no failure.
                if (op != null) {
                    op.end(499, null, null, false);
                }
            }
        }
    }

    static boolean serverError(Status status) {
        return switch (status.getCode()) {
            case UNKNOWN, INTERNAL, DATA_LOSS, UNAVAILABLE, DEADLINE_EXCEEDED -> true;
            default -> false;
        };
    }
}
