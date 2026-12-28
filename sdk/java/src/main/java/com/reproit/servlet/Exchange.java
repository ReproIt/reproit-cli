package com.reproit.servlet;

import com.reproit.internal.ActiveOp;
import com.reproit.internal.ErrorIdentity;
import com.reproit.internal.Op;
import com.reproit.internal.Safe;
import jakarta.servlet.AsyncEvent;
import jakarta.servlet.AsyncListener;
import jakarta.servlet.ServletException;
import jakarta.servlet.ServletRequest;
import jakarta.servlet.http.HttpServletRequest;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.util.Map;

// One request from its start frame to its end frame, also across async dispatches.
final class Exchange implements AsyncListener {
    // Where Spring Boot keeps the exception that it turned into a response. It moved in Boot 4.
    private static final String[] ERROR_ATTRIBUTES = {
        ReproitFilter.ERROR_ATTRIBUTE,
        "org.springframework.boot.web.servlet.error.DefaultErrorAttributes.ERROR",
        "org.springframework.boot.webmvc.error.DefaultErrorAttributes.ERROR",
        "jakarta.servlet.error.exception",
    };

    private ActiveOp active;
    private HttpServletRequest request;
    private TeeResponse response;
    private volatile Throwable failure;
    private boolean finished;

    void started(ActiveOp op, HttpServletRequest source, TeeResponse tee) {
        this.active = op;
        this.request = source;
        this.response = tee;
    }

    Op.Scope attach() {
        // After the end, the op takes no more calls.
        return active == null || active.ended() ? () -> { } : Op.attach(active.op());
    }

    void failed(Throwable t) {
        failure = t;
    }

    // Sends `end` one time, before the server ends the response.
    synchronized void finish() {
        if (active == null || finished) {
            return;
        }
        finished = true;
        try {
            end();
        } catch (RuntimeException | StackOverflowError e) {
            Safe.warn("a request was not ended: " + e.getClass().getName());
            active.end(response.getStatus(), null, null, false);
        }
    }

    private void end() {
        Throwable thrown = failure;
        // The error that tells the app of a lost client is no failure of the app.
        if (thrown != null && response.clientGone() && isIo(thrown)) {
            thrown = null;
        }
        int status = response.getStatus();
        Map<String, Object> error = null;
        if (thrown != null) {
            status = 500;
            error = ErrorIdentity.of(root(thrown));
        } else if (status >= 500) {
            Throwable handled = handled();
            error = handled == null ? null : ErrorIdentity.of(root(handled));
        }
        boolean cut = error == null && response.clientGone()
                && !response.whole(request.getMethod());
        if (!cut) {
            active.end(status, error, error == null ? response.capture() : null, false);
        } else if (!active.op().replaying()) {
            // A 499 is no failure and no success. Replay sends nothing: it got no answer.
            active.end(status >= 500 ? status : 499, null, null, false);
        }
    }

    private Throwable handled() {
        for (String name : ERROR_ATTRIBUTES) {
            if (request.getAttribute(name) instanceof Throwable t) {
                return t;
            }
        }
        return null;
    }

    private static boolean isIo(Throwable t) {
        for (int depth = 0; t != null && depth < 16; depth++, t = t.getCause()) {
            if (t instanceof IOException || t instanceof UncheckedIOException) {
                return true;
            }
        }
        return false;
    }

    // Spring and the server wrap the exception of a handler in a ServletException.
    private static Throwable root(Throwable t) {
        for (int depth = 0; depth < 16 && t instanceof ServletException && t.getCause() != null;
                depth++) {
            t = t.getCause();
        }
        return t;
    }

    void watch(ServletRequest source) {
        source.getAsyncContext().addListener(this);
    }

    @Override
    public void onComplete(AsyncEvent event) {
        finish();
    }

    @Override
    public void onTimeout(AsyncEvent event) {
        // The server completes the request, and onComplete sends the end.
    }

    @Override
    public void onError(AsyncEvent event) {
        if (event.getThrowable() != null) {
            failure = event.getThrowable();
        }
    }

    @Override
    public void onStartAsync(AsyncEvent event) {
        event.getAsyncContext().addListener(this);
    }
}
