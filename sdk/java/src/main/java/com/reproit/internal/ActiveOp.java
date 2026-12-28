package com.reproit.internal;

import java.util.ArrayList;
import java.util.Base64;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicBoolean;
import java.nio.ByteBuffer;
import java.nio.charset.CharacterCodingException;
import java.nio.charset.StandardCharsets;

/**
 * An op that the engine has in flight. Requests, jobs, and gRPC calls share it. Not part of the
 * public API.
 */
public final class ActiveOp {
    /** The capture limit of one body. */
    public static final int MAX_BODY_BYTES = 4 * 1024 * 1024;
    /** What the app or the job gets when the engine has nothing to replay. */
    public static final String NO_REPLAY_DATA =
            "replay has no recorded data for this request. Run it with \"reproit <id>\".";

    private final Control control;
    private final Link link;
    private final Map<?, ?> reply;
    private final Op op;
    private final boolean captureResponse;
    private final AtomicBoolean ended = new AtomicBoolean();

    private ActiveOp(Control control, Control.Opened opened, Op op) {
        this.control = control;
        this.link = opened.link();
        this.reply = opened.reply();
        this.op = op;
        // Replay always captures. Record captures only when the engine asked for this op.
        this.captureResponse = control.replay()
                || Boolean.TRUE.equals(reply.get("capture_response"));
    }

    /**
     * Sends a start or skip frame. In replay {@code replayOp} is the op ID. Null means that the
     * request must run without Repro It in record, and must fail in replay.
     */
    public static ActiveOp begin(Control control, String replayOp, String trace, String parent,
            Map<String, Object> start) {
        String[] op = new String[1];
        try {
            Control.Opened opened = control.open(() -> {
                op[0] = control.replay() ? replayOp : Op.newId(8);
                if (!Op.validId(op[0])) {
                    throw new IllegalStateException("replay has no valid op ID");
                }
                start.put("op", op[0]);
                if ("start".equals(start.get("t"))) {
                    start.put("trace", trace);
                    if (parent != null) {
                        start.put("parent", parent);
                    }
                }
                return start;
            });
            Map<?, ?> ticks = null;
            if (control.replay()) {
                if (!(opened.reply().get("ticks") instanceof Map<?, ?> recorded)) {
                    return null;
                }
                ticks = recorded;
            }
            return new ActiveOp(control, opened, new Op(op[0], trace, ticks));
        } catch (Control.NoReply | RuntimeException e) {
            return null;
        }
    }

    public Op op() {
        return op;
    }

    /** The reply to the start frame. */
    public Map<?, ?> reply() {
        return reply;
    }

    public boolean captureResponse() {
        return captureResponse;
    }

    /** Whether {@code end} has been sent. */
    public boolean ended() {
        return ended.get();
    }

    /**
     * Sends {@code end} one time. With {@code acknowledged} it waits for the reply and returns
     * false when the engine gave none. A lost end frame loses one capture and never changes what
     * the app does.
     */
    public boolean end(int status, Map<String, Object> error, Map<String, Object> response,
            boolean acknowledged) {
        if (!ended.compareAndSet(false, true)) {
            return true;
        }
        try {
            Map<String, Object> outcome = new LinkedHashMap<>();
            // The engine reads the status as 16 bits.
            outcome.put("status", Math.max(0, Math.min(status, 0xffff)));
            outcome.put("error", error);
            if (response != null) {
                outcome.put("response", response);
            }
            if (op.reason() != null) {
                outcome.put("capture_reason", op.reason());
            }
            if (op.unrecorded() != null) {
                outcome.put("unrecorded", op.unrecorded());
            }
            Map<String, Object> end = new LinkedHashMap<>();
            end.put("t", "end");
            end.put("op", op.id());
            end.put("outcome", outcome);
            end.put("ticks", op.ticks());
            return control.end(link, end, acknowledged);
        } catch (RuntimeException | StackOverflowError e) {
            Safe.warn("an end frame was not sent: " + e.getClass().getName());
            return false;
        }
    }

    public static Map<String, Object> startFrame(String method, String target,
            List<List<String>> headers, Object body) {
        Map<String, Object> req = new LinkedHashMap<>();
        req.put("method", method);
        req.put("target", target);
        req.put("headers", headers);
        req.put("body", body);
        Map<String, Object> start = new LinkedHashMap<>();
        start.put("t", "start");
        start.put("req", req);
        return start;
    }

    /** The frame of a request or job that cannot be recorded. */
    public static Map<String, Object> skipFrame(String target, String reason) {
        Map<String, Object> skip = new LinkedHashMap<>();
        skip.put("t", "skip");
        skip.put("target", target);
        skip.put("reason", reason);
        return skip;
    }

    public static Map<String, Object> textBody(String text) {
        Map<String, Object> body = new LinkedHashMap<>();
        body.put("text", text);
        return body;
    }

    /** {@code {"text"}} for valid UTF-8, else {@code {"b64"}}. */
    public static Map<String, Object> body(byte[] bytes) {
        try {
            return textBody(StandardCharsets.UTF_8.newDecoder()
                    .decode(ByteBuffer.wrap(bytes)).toString());
        } catch (CharacterCodingException e) {
            Map<String, Object> body = new LinkedHashMap<>();
            body.put("b64", Base64.getEncoder().encodeToString(bytes));
            return body;
        }
    }

    /** The {@code response} of an outcome. */
    public static Map<String, Object> response(int status, List<List<String>> headers,
            Map<String, Object> body) {
        Map<String, Object> response = new LinkedHashMap<>();
        response.put("status", status);
        response.put("headers", headers);
        response.put("body", body);
        return response;
    }

    /** A new list of header pairs. */
    public static List<List<String>> headers() {
        return new ArrayList<>();
    }
}
