package com.reproit.servlet;

import com.reproit.internal.ActiveOp;
import com.reproit.internal.Control;
import com.reproit.internal.Hosts;
import com.reproit.internal.Op;
import com.reproit.internal.Safe;
import jakarta.servlet.DispatcherType;
import jakarta.servlet.Filter;
import jakarta.servlet.FilterChain;
import jakarta.servlet.ServletException;
import jakarta.servlet.ServletRequest;
import jakarta.servlet.ServletResponse;
import jakarta.servlet.http.HttpServletRequest;
import jakarta.servlet.http.HttpServletResponse;
import java.io.IOException;
import java.util.Enumeration;
import java.util.List;
import java.util.Locale;
import java.util.Map;

/**
 * Records and replays each request of a Jakarta Servlet app as one operation. Register it first,
 * for the {@code REQUEST} and {@code ASYNC} dispatcher types, with async support on. Without
 * {@code REPROIT_CONTROL} it only calls the chain.
 */
public final class ReproitFilter implements Filter {
    /**
     * An exception handler that turns an exception into a response of 500 or more can put it in
     * this request attribute, so that the capture has its type. Spring Boot needs no code.
     */
    public static final String ERROR_ATTRIBUTE = "com.reproit.error";

    private static final String EXCHANGE = "com.reproit.exchange";

    @Override
    public void doFilter(ServletRequest request, ServletResponse response, FilterChain chain)
            throws IOException, ServletException {
        Control control = Control.get();
        if (!control.enabled() || !(request instanceof HttpServletRequest http)
                || !(response instanceof HttpServletResponse out)) {
            chain.doFilter(request, response);
            return;
        }
        if (http.getAttribute(EXCHANGE) instanceof Exchange exchange) {
            boolean last = http.getDispatcherType() == DispatcherType.ASYNC;
            run(exchange, http, response, chain, last);
            return;
        }
        if (http.getDispatcherType() != DispatcherType.REQUEST || control.skipping()) {
            chain.doFilter(request, response);
            return;
        }
        begin(control, http, out, chain);
    }

    private void begin(Control control, HttpServletRequest http, HttpServletResponse out,
            FilterChain chain) throws IOException, ServletException {
        Exchange exchange = new Exchange();
        HttpServletRequest source = http;
        ActiveOp active = null;
        ReadAhead ahead = null;
        try {
            ahead = ReadAhead.of(http, control.replay());
            // In replay, a request with no whole body is not the recorded one.
            if (ahead.skip() == null || !control.replay()) {
                active = start(control, http, ahead);
            }
        } catch (RuntimeException e) {
            Safe.warn("a request runs without Repro It: " + e.getClass().getName());
        }
        if (active == null) {
            if (control.replay()) {
                // Replay fails closed: a run without the recorded ticks proves nothing.
                out.setStatus(500);
                out.setContentType("text/plain");
                out.getWriter().write("reproit: " + ActiveOp.NO_REPLAY_DATA);
                return;
            }
            chain.doFilter(ahead == null || ahead.prefix() == null
                    ? http : new BodyRequest(http, ahead, exchange, out), out);
            return;
        }
        TeeResponse tee = new TeeResponse(out, active.captureResponse());
        source = new BodyRequest(http, ahead, exchange, tee);
        exchange.started(active, http, tee);
        http.setAttribute(EXCHANGE, exchange);
        run(exchange, source, tee, chain, true);
    }

    // Runs the chain in the op. `last` says that this dispatch ends the request, unless it starts
    // async work.
    private void run(Exchange exchange, HttpServletRequest request, ServletResponse response,
            FilterChain chain, boolean last) throws IOException, ServletException {
        boolean returned = false;
        Op.Scope scope = exchange.attach();
        try {
            chain.doFilter(request, response);
            returned = true;
        } catch (Throwable t) {
            exchange.failed(t);
            // The same object goes on.
            throw t;
        } finally {
            scope.close();
            if (last) {
                if (returned && request.isAsyncStarted()) {
                    exchange.watch(request);
                } else {
                    exchange.finish();
                }
            }
        }
    }

    private static ActiveOp start(Control control, HttpServletRequest http, ReadAhead ahead) {
        String query = http.getQueryString();
        String target = query == null ? http.getRequestURI() : http.getRequestURI() + "?" + query;
        String trace = http.getHeader(Hosts.TRACE_HEADER);
        String parent = http.getHeader(Hosts.PARENT_HEADER);
        Map<String, Object> start;
        if (ahead.skip() != null) {
            start = ActiveOp.skipFrame(target, ahead.skip());
        } else {
            byte[] body = ahead.prefix() == null ? new byte[0] : ahead.prefix();
            start = ActiveOp.startFrame(http.getMethod(), target, headers(http),
                    ActiveOp.body(body));
        }
        return ActiveOp.begin(control, http.getHeader(Hosts.OP_HEADER),
                Op.validId(trace) ? trace : Op.newId(16),
                Op.validId(parent) ? parent : null, start);
    }

    private static List<List<String>> headers(HttpServletRequest http) {
        List<List<String>> headers = ActiveOp.headers();
        Enumeration<String> names = http.getHeaderNames();
        while (names != null && names.hasMoreElements()) {
            String name = names.nextElement();
            String lower = name.toLowerCase(Locale.ROOT);
            Enumeration<String> values = http.getHeaders(name);
            while (values.hasMoreElements()) {
                headers.add(List.of(lower, values.nextElement()));
            }
        }
        return headers;
    }
}
