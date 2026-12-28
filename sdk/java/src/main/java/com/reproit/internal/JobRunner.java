package com.reproit.internal;

import java.lang.reflect.Type;
import java.util.List;
import java.util.Map;
import java.util.LinkedHashMap;

/** One job as an operation. Not part of the public API. */
public final class JobRunner {
    private JobRunner() {}

    /** The handler of a job. */
    public interface Body<T, R> {
        R run(T payload, Map<String, String> metadata) throws Throwable;
    }

    /** What happened to a run. {@code acknowledged} is true when the engine has the outcome. */
    public record Ran<R>(R result, boolean acknowledged) {}

    private static boolean replays(Control control, String name) {
        return control.enabled() && control.replay()
                && name.equals(control.environment("REPROIT_REPLAY_JOB"));
    }

    /** Whether this process must replay the job {@code name}, and has not done it yet. */
    public static boolean pending(String name) {
        Control control = Control.get();
        return replays(control, name) && !control.jobReplayed();
    }

    public static <T, R> Ran<R> run(String name, Type type, T payload,
            Map<String, String> metadata, Body<T, R> body) throws Throwable {
        Control control = Control.get();
        boolean replay = control.replay();
        // Replay runs only the first call of the recorded job as the op.
        if (!control.enabled() || control.skipping()
                || (replay && (!replays(control, name) || !control.takeJobReplay()))) {
            return new Ran<>(body.run(payload, metadata), false);
        }
        Op outer = Op.current();
        ActiveOp active;
        T input = payload;
        Map<String, String> meta = metadata;
        Map<String, Object> start = startFrame(name, payload, metadata);
        // The op around a job that cannot be recorded keeps its calls.
        if (outer != null && "skip".equals(start.get("t"))) {
            return new Ran<>(body.run(payload, metadata), false);
        }
        active = ActiveOp.begin(control,
                replay ? control.environment("REPROIT_REPLAY_OP") : null,
                outer != null ? outer.trace() : Op.newId(16),
                outer != null ? outer.id() : null, start);
        if (active == null) {
            // Record fails open. Replay fails closed: a live payload would prove nothing.
            if (control.replay()) {
                throw new IllegalStateException(ActiveOp.NO_REPLAY_DATA);
            }
            return new Ran<>(body.run(payload, metadata), false);
        }
        if (control.replay()) {
            input = recordedPayload(active, type);
            meta = recordedMetadata(active);
        }
        return invoke(active, input, meta, body);
    }

    private static <T, R> Ran<R> invoke(ActiveOp active, T input, Map<String, String> meta,
            Body<T, R> body) throws Throwable {
        boolean replay = active.op().replaying();
        Map<String, Object> error = null;
        Map<String, Object> response = null;
        R result = null;
        boolean acknowledged = false;
        Op.Scope scope = Op.attach(active.op());
        try {
            result = body.run(input, meta);
            if (active.captureResponse()) {
                response = response(result);
            }
        } catch (Throwable t) {
            error = ErrorIdentity.of(t);
            throw t;
        } finally {
            scope.close();
            // Replay waits for the reply, because the process can exit right after the job.
            acknowledged = active.end(error == null ? 200 : 500, error, response, replay);
        }
        return new Ran<>(result, acknowledged);
    }

    @SuppressWarnings("unchecked")
    private static <T> T recordedPayload(ActiveOp active, Type type) {
        if (!(active.reply().get("payload") instanceof Map<?, ?> payload
                && payload.get("text") instanceof String text)) {
            throw new IllegalStateException("replay has no job payload");
        }
        try {
            return (T) Decode.value(Json.parse(text), type);
        } catch (Decode.Unfit | IllegalArgumentException e) {
            throw new IllegalStateException(
                    "the recorded job payload does not fit " + type.getTypeName(), e);
        }
    }

    private static Map<String, String> recordedMetadata(ActiveOp active) {
        Map<String, String> metadata = new LinkedHashMap<>();
        if (active.reply().get("metadata") instanceof List<?> pairs) {
            for (Object pair : pairs) {
                List<?> entry = (List<?>) pair;
                metadata.put((String) entry.get(0), (String) entry.get(1));
            }
        }
        return metadata;
    }

    // The start frame, or the skip frame when the payload is not JSON or is over the limit.
    private static Map<String, Object> startFrame(String name, Object payload,
            Map<String, String> metadata) {
        String target = "/" + name;
        List<List<String>> headers = ActiveOp.headers();
        long size = 0;
        for (Map.Entry<String, String> e : metadata.entrySet()) {
            String key = String.valueOf(e.getKey());
            String value = String.valueOf(e.getValue());
            headers.add(List.of(key, value));
            size += Json.utf8Length(key) + Json.utf8Length(value);
        }
        String text = text(payload);
        if (text == null) {
            return ActiveOp.skipFrame(target, Control.UNREADABLE);
        }
        if (size + Json.utf8Length(text) > ActiveOp.MAX_BODY_BYTES) {
            return ActiveOp.skipFrame(target, Control.TOO_LARGE);
        }
        return ActiveOp.startFrame("JOB", target, headers, ActiveOp.textBody(text));
    }

    private static String text(Object value) {
        try {
            return Json.write(Values.copy(value), 2 * ActiveOp.MAX_BODY_BYTES);
        } catch (Values.Refused | RuntimeException e) {
            return null;
        }
    }

    // A result that is not JSON or is over the limit is left out. The job does not fail.
    private static Map<String, Object> response(Object result) {
        String text = text(result);
        if (text == null || Json.utf8Length(text) > ActiveOp.MAX_BODY_BYTES) {
            return null;
        }
        return ActiveOp.response(200, ActiveOp.headers(), ActiveOp.textBody(text));
    }
}
