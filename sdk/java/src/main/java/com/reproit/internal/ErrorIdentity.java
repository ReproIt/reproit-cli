package com.reproit.internal;

import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/** The type, message, and first app frame of an exception. Not part of the public API. */
public final class ErrorIdentity {
    // Frames of these packages are not the code of the app.
    private static final List<String> LIBRARIES = List.of(
            "java.", "javax.", "jakarta.", "jdk.", "sun.", "com.sun.", "com.reproit.internal.",
            "com.reproit.servlet.", "com.reproit.jdbc.", "org.springframework.", "org.apache.",
            "org.eclipse.", "io.undertow.", "org.xnio.", "org.jboss.", "org.postgresql.",
            "com.mysql.", "com.microsoft.sqlserver.", "com.zaxxer.", "org.hibernate.", "io.grpc.",
            "io.netty.", "io.lettuce.", "redis.clients.", "reactor.", "org.junit.",
            "kotlin.", "scala.");

    private ErrorIdentity() {}

    public static Map<String, Object> of(Throwable t) {
        Map<String, Object> error = new LinkedHashMap<>();
        error.put("kind", t.getClass().getName());
        error.put("message", message(t));
        error.put("frame", frame(t));
        return error;
    }

    // The message getter is app code, and its own error must not replace the error it describes.
    public static String message(Throwable t) {
        try {
            String message = t.getMessage();
            return message == null ? "" : cut(message);
        } catch (Throwable e) {
            Safe.check(e);
            return "the message of the error is not readable";
        }
    }

    private static String cut(String message) {
        return message.length() <= 4000 ? message : message.substring(0, 4000);
    }

    private static String frame(Throwable t) {
        try {
            for (StackTraceElement at : t.getStackTrace()) {
                String type = at.getClassName();
                if (at.getFileName() != null && at.getLineNumber() > 0
                        && LIBRARIES.stream().noneMatch(type::startsWith)) {
                    // The package gives the path below a source root, the same on each OS.
                    int dot = type.lastIndexOf('.');
                    String folder = dot < 0 ? "" : type.substring(0, dot + 1).replace('.', '/');
                    return folder + at.getFileName() + ":" + at.getLineNumber();
                }
            }
        } catch (Throwable e) {
            Safe.check(e);
        }
        return null;
    }
}
