package com.reproit.servlet;

import jakarta.servlet.ServletContext;
import jakarta.servlet.ServletInputStream;
import jakarta.servlet.http.HttpServletRequest;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.ByteBuffer;

/**
 * The bytes of a request body that are here now. A live request must not wait for the SDK, and a
 * blocking read of a servlet stream has no limit of its own, so the read ahead only takes what a
 * server can give without a wait.
 */
interface BodySource {
    /**
     * Adds the bytes that are here to {@code into} and returns their count, 0 when none are here
     * yet, or -1 at the end of the body. It never waits for the client.
     */
    int take(ByteArrayOutputStream into) throws IOException;

    static BodySource of(HttpServletRequest request, ServletInputStream in) {
        String stream = in.getClass().getName();
        try {
            if (stream.startsWith("org.apache.catalina.")) {
                return Tomcat.of(in);
            }
            if (stream.startsWith("org.eclipse.jetty.ee")) {
                return Jetty.of(request, in.getClass());
            }
        } catch (ReflectiveOperationException | RuntimeException e) {
            // Another version of the server. The servlet API alone still cannot make a request
            // wait, but it may not see the whole body, and then the request has no capture.
        }
        return servlet(in);
    }

    // Undertow reads from the socket in available(). Another server may show less, which costs
    // the capture and nothing else.
    static BodySource servlet(ServletInputStream in) {
        byte[] chunk = new byte[8192];
        return into -> {
            int ready = in.available();
            if (ready <= 0) {
                return in.isFinished() ? -1 : 0;
            }
            int read = in.read(chunk, 0, Math.min(ready, chunk.length));
            if (read > 0) {
                into.write(chunk, 0, read);
            }
            return read;
        };
    }

    /**
     * Whether the server can lose its place in a chunked body that is read without a wait. Tomcat
     * before 10.1.35 and 11.0.3 does (bug 69545), and then the handler gets an error for a good
     * upload. Such a body must stay untouched.
     */
    static boolean breaksChunks(ServletContext context) {
        // The library of Tomcat can be on the class path of an app that another server runs.
        boolean tomcat = context.getClass().getName().startsWith("org.apache.catalina.")
                || String.valueOf(context.getServerInfo()).contains("Tomcat");
        if (!tomcat) {
            return false;
        }
        try {
            Object number = Class.forName("org.apache.catalina.util.ServerInfo", true,
                    context.getClass().getClassLoader())
                    .getMethod("getServerNumber")
                    .invoke(null);
            return !chunksRead(String.valueOf(number));
        } catch (ReflectiveOperationException | RuntimeException | LinkageError e) {
            return true;
        }
    }

    /** Whether this Tomcat version number, such as 10.1.34.0, has the fix. Unknown is no. */
    static boolean chunksRead(String number) {
        String[] parts = number.split("\\.");
        try {
            int major = Integer.parseInt(parts[0]);
            int minor = Integer.parseInt(parts[1]);
            int patch = Integer.parseInt(parts[2]);
            if (major == 10) {
                return minor > 1 || (minor == 1 && patch >= 35);
            }
            return major > 11 || (major == 11 && (minor > 0 || patch >= 3));
        } catch (NumberFormatException | ArrayIndexOutOfBoundsException e) {
            return false;
        }
    }

    /**
     * The available() of Tomcat only looks at its own buffer unless a read listener is set. The
     * action behind {@code isReady} fills the buffer from the socket without a wait.
     */
    final class Tomcat {
        private Tomcat() {}

        static BodySource of(ServletInputStream in) throws ReflectiveOperationException {
            Object buffer = field(in.getClass(), "ib").get(in);
            Object request = field(buffer.getClass(), "coyoteRequest").get(buffer);
            ClassLoader loader = in.getClass().getClassLoader();
            Class<?> codes = Class.forName("org.apache.coyote.ActionCode", false, loader);
            Object available = codes.getField("AVAILABLE").get(null);
            Method action = request.getClass().getMethod("action", codes, Object.class);
            Method count = request.getClass().getMethod("getAvailable");
            byte[] chunk = new byte[8192];
            return into -> {
                int ready = in.available();
                if (ready <= 0) {
                    call(action, request, available, Boolean.TRUE);
                    ready = (Integer) call(count, request);
                }
                if (ready <= 0) {
                    return in.isFinished() ? -1 : 0;
                }
                // The count of a chunked body can be 1 for bytes that are not parsed yet.
                int read = in.read(chunk, 0, chunk.length);
                if (read > 0) {
                    into.write(chunk, 0, read);
                }
                return read;
            };
        }

        private static Field field(Class<?> type, String name) throws NoSuchFieldException {
            for (Class<?> c = type; c != null; c = c.getSuperclass()) {
                for (Field field : c.getDeclaredFields()) {
                    if (field.getName().equals(name)) {
                        field.setAccessible(true);
                        return field;
                    }
                }
            }
            throw new NoSuchFieldException(name);
        }
    }

    /**
     * The read of a Jetty request below its servlet layer returns what is there, or null. The
     * servlet stream has read nothing yet, so it goes on after what this takes.
     */
    final class Jetty {
        private Jetty() {}

        static BodySource of(HttpServletRequest request, Class<?> stream)
                throws ReflectiveOperationException {
            ClassLoader loader = stream.getClassLoader();
            String servlet = stream.getPackageName();
            Object core = Class.forName(servlet + ".ServletContextRequest", false, loader)
                    .getMethod("getServletContextRequest", jakarta.servlet.ServletRequest.class)
                    .invoke(null, request);
            Method read = Class.forName("org.eclipse.jetty.server.Request", false, loader)
                    .getMethod("read");
            Class<?> chunk =
                    Class.forName("org.eclipse.jetty.io.Content$Chunk", false, loader);
            Method failure = chunk.getMethod("getFailure");
            Method buffer = chunk.getMethod("getByteBuffer");
            Method last = chunk.getMethod("isLast");
            Method release = chunk.getMethod("release");
            boolean[] ended = new boolean[1];
            return into -> {
                if (ended[0]) {
                    return -1;
                }
                Object next = call(read, core);
                if (next == null) {
                    return 0;
                }
                Throwable failed = (Throwable) call(failure, next);
                if (failed != null) {
                    throw new IOException(failed);
                }
                ByteBuffer bytes = (ByteBuffer) call(buffer, next);
                byte[] copy = new byte[bytes.remaining()];
                bytes.get(copy);
                ended[0] = (Boolean) call(last, next);
                call(release, next);
                into.writeBytes(copy);
                return copy.length > 0 ? copy.length : ended[0] ? -1 : 0;
            };
        }
    }

    private static Object call(Method method, Object target, Object... args) throws IOException {
        try {
            return method.invoke(target, args);
        } catch (InvocationTargetException e) {
            throw new IOException(e.getCause());
        } catch (IllegalAccessException | IllegalArgumentException e) {
            throw new IOException(e);
        }
    }
}
