package com.reproit.servlet;

import com.reproit.internal.Op;
import jakarta.servlet.AsyncContext;
import jakarta.servlet.AsyncListener;
import jakarta.servlet.ServletContext;
import jakarta.servlet.ServletException;
import jakarta.servlet.ServletRequest;
import jakarta.servlet.ServletResponse;

// The work of an async request runs in its op, and `end` goes out before the response ends.
final class OpAsyncContext implements AsyncContext {
    private final AsyncContext inner;
    private final Exchange exchange;

    OpAsyncContext(AsyncContext inner, Exchange exchange) {
        this.inner = inner;
        this.exchange = exchange;
    }

    @Override
    public void start(Runnable run) {
        inner.start(() -> {
            Op.Scope scope = exchange.attach();
            try {
                run.run();
            } finally {
                scope.close();
            }
        });
    }

    @Override
    public void complete() {
        exchange.finish();
        inner.complete();
    }

    @Override
    public ServletRequest getRequest() {
        return inner.getRequest();
    }

    @Override
    public ServletResponse getResponse() {
        return inner.getResponse();
    }

    @Override
    public boolean hasOriginalRequestAndResponse() {
        return inner.hasOriginalRequestAndResponse();
    }

    @Override
    public void dispatch() {
        inner.dispatch();
    }

    @Override
    public void dispatch(String path) {
        inner.dispatch(path);
    }

    @Override
    public void dispatch(ServletContext context, String path) {
        inner.dispatch(context, path);
    }

    @Override
    public void addListener(AsyncListener listener) {
        inner.addListener(listener);
    }

    @Override
    public void addListener(AsyncListener listener, ServletRequest request,
            ServletResponse response) {
        inner.addListener(listener, request, response);
    }

    @Override
    public <T extends AsyncListener> T createListener(Class<T> type) throws ServletException {
        return inner.createListener(type);
    }

    @Override
    public void setTimeout(long timeout) {
        inner.setTimeout(timeout);
    }

    @Override
    public long getTimeout() {
        return inner.getTimeout();
    }
}
