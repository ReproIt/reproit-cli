package com.reproit.internal;

import java.net.URI;
import java.util.LinkedHashMap;
import java.util.Map;

/** The headers of an outbound call. Not part of the public API. */
public final class Hosts {
    public static final String OP_HEADER = "x-reproit-op";
    public static final String TRACE_HEADER = "x-reproit-trace";
    public static final String PARENT_HEADER = "x-reproit-parent";

    private Hosts() {}

    /** {@code x-reproit-op} inside an op, and the trace headers for an internal host. */
    public static Map<String, String> headers(URI uri) {
        Map<String, String> headers = new LinkedHashMap<>();
        Op op = Op.current();
        if (op == null) {
            return headers;
        }
        headers.put(OP_HEADER, op.id());
        if (internal(uri, Control.get().environment("REPROIT_INTERNAL_HOSTS"))) {
            headers.put(TRACE_HEADER, op.trace());
            headers.put(PARENT_HEADER, op.id());
        }
        return headers;
    }

    // An entry without a port matches every port. A URL without one uses 80 or 443, and
    // URI keeps the brackets of an IPv6 host.
    static boolean internal(URI uri, String hosts) {
        if (hosts == null || uri == null || uri.getHost() == null) {
            return false;
        }
        String host = uri.getHost();
        int port = uri.getPort() >= 0 ? uri.getPort()
                : "https".equalsIgnoreCase(uri.getScheme()) ? 443 : 80;
        for (String entry : hosts.split(",")) {
            String e = entry.trim();
            boolean withPort = e.lastIndexOf(':') > e.lastIndexOf(']');
            if (e.equalsIgnoreCase(withPort ? host + ":" + port : host)) {
                return true;
            }
        }
        return false;
    }
}
