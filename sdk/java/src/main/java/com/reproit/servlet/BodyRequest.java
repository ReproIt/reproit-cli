package com.reproit.servlet;

import com.reproit.internal.ActiveOp;
import jakarta.servlet.AsyncContext;
import jakarta.servlet.ServletInputStream;
import jakarta.servlet.ServletRequest;
import jakarta.servlet.ServletResponse;
import jakarta.servlet.http.HttpServletRequest;
import jakarta.servlet.http.HttpServletRequestWrapper;
import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.UnsupportedEncodingException;
import java.net.URLDecoder;
import java.nio.charset.Charset;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Enumeration;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;

// Gives the handler the same body after the SDK has read it, and keeps the op on async work.
final class BodyRequest extends HttpServletRequestWrapper {
    private final ReadAhead ahead;
    private final Exchange exchange;
    private final ServletResponse response;
    private ReplayedStream stream;
    private boolean streamTaken;
    private BufferedReader reader;
    private Map<String, String[]> parameters;
    private AsyncContext async;

    BodyRequest(HttpServletRequest request, ReadAhead ahead, Exchange exchange,
            ServletResponse response) {
        super(request);
        this.ahead = ahead;
        this.exchange = exchange;
        this.response = response;
    }

    // Whether the body of the server is used up, so that the server cannot read it again.
    private boolean consumed() {
        return ahead.prefix() != null;
    }

    private ReplayedStream stream() {
        if (stream == null) {
            stream = new ReplayedStream(ahead, this::getAsyncContext);
        }
        return stream;
    }

    @Override
    public ServletInputStream getInputStream() throws IOException {
        if (!consumed()) {
            return super.getInputStream();
        }
        if (reader != null) {
            throw new IllegalStateException("getReader() has already been called");
        }
        streamTaken = true;
        return stream();
    }

    @Override
    public BufferedReader getReader() throws IOException {
        if (!consumed()) {
            return super.getReader();
        }
        if (streamTaken) {
            throw new IllegalStateException("getInputStream() has already been called");
        }
        if (reader == null) {
            reader = new BufferedReader(new InputStreamReader(stream(), charset()));
        }
        return reader;
    }

    private Charset charset() throws UnsupportedEncodingException {
        String name = getCharacterEncoding();
        if (name == null) {
            return StandardCharsets.ISO_8859_1;
        }
        try {
            return Charset.forName(name);
        } catch (IllegalArgumentException e) {
            throw new UnsupportedEncodingException(name);
        }
    }

    // The server parses a form from the body, which the SDK has read, so parse it here.
    private boolean ownsParameters() {
        String type = getContentType();
        return consumed() && ahead.prefix().length > 0 && "POST".equals(getMethod())
                && type != null
                && type.toLowerCase(Locale.ROOT).startsWith("application/x-www-form-urlencoded");
    }

    private Map<String, String[]> form() {
        if (parameters != null) {
            return parameters;
        }
        Map<String, List<String>> found = new LinkedHashMap<>();
        parse(getQueryString(), StandardCharsets.UTF_8, found);
        if (!streamTaken && reader == null) {
            try {
                Charset charset = charset();
                byte[] body = stream().readNBytes(2 * ActiveOp.MAX_BODY_BYTES);
                parse(new String(body, StandardCharsets.ISO_8859_1), charset, found);
            } catch (IOException e) {
                // As the server: a body that cannot be read gives no parameters.
                found.clear();
                parse(getQueryString(), StandardCharsets.UTF_8, found);
            }
        }
        Map<String, String[]> out = new LinkedHashMap<>();
        found.forEach((name, values) -> out.put(name, values.toArray(String[]::new)));
        parameters = Collections.unmodifiableMap(out);
        return parameters;
    }

    private static void parse(String text, Charset charset, Map<String, List<String>> into) {
        if (text == null) {
            return;
        }
        for (String pair : text.split("&")) {
            if (pair.isEmpty()) {
                continue;
            }
            int equals = pair.indexOf('=');
            String name = equals < 0 ? pair : pair.substring(0, equals);
            String value = equals < 0 ? "" : pair.substring(equals + 1);
            try {
                into.computeIfAbsent(URLDecoder.decode(name, charset), n -> new ArrayList<>())
                        .add(URLDecoder.decode(value, charset));
            } catch (IllegalArgumentException e) {
                // A bad percent escape drops that parameter, as servers do.
            }
        }
    }

    @Override
    public String getParameter(String name) {
        if (!ownsParameters()) {
            return super.getParameter(name);
        }
        String[] values = form().get(name);
        return values == null ? null : values[0];
    }

    @Override
    public String[] getParameterValues(String name) {
        if (!ownsParameters()) {
            return super.getParameterValues(name);
        }
        String[] values = form().get(name);
        return values == null ? null : values.clone();
    }

    @Override
    public Enumeration<String> getParameterNames() {
        return ownsParameters()
                ? Collections.enumeration(form().keySet()) : super.getParameterNames();
    }

    @Override
    public Map<String, String[]> getParameterMap() {
        return ownsParameters() ? form() : super.getParameterMap();
    }

    // The plain form would hand the dispatch the request of the server, with its used up body.
    @Override
    public AsyncContext startAsync() {
        return startAsync(this, response);
    }

    @Override
    public AsyncContext startAsync(ServletRequest request, ServletResponse other) {
        async = new OpAsyncContext(super.startAsync(request, other), exchange);
        return async;
    }

    @Override
    public AsyncContext getAsyncContext() {
        AsyncContext current = super.getAsyncContext();
        return async != null ? async : current;
    }
}
