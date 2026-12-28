package reproit

import (
	"context"
	"errors"
	"io"
	"net/http"
	"slices"
	"strconv"
	"strings"
)

// pairs is the header list of a frame, with lowercase names in a stable order.
func pairs(h http.Header) [][2]string {
	names := make([]string, 0, len(h))
	for name := range h {
		names = append(names, name)
	}
	slices.Sort(names)
	out := [][2]string{}
	for _, name := range names {
		for _, v := range h[name] {
			out = append(out, [2]string{strings.ToLower(name), v})
		}
	}
	return out
}

// requestHeaders adds back the headers that net/http moves out of the header map, because replay
// frames the request body with them.
func requestHeaders(r *http.Request) [][2]string {
	h := r.Header.Clone()
	if h == nil {
		h = http.Header{}
	}
	if len(r.TransferEncoding) > 0 {
		h.Set("Transfer-Encoding", strings.Join(r.TransferEncoding, ", "))
	} else if r.ProtoMajor == 1 && r.ContentLength > 0 && h.Get("Content-Length") == "" {
		h.Set("Content-Length", strconv.FormatInt(r.ContentLength, 10))
	}
	out := pairs(h)
	if r.Host != "" {
		out = append([][2]string{{"host", r.Host}}, out...)
	}
	return out
}

func targetOf(r *http.Request) string {
	if strings.HasPrefix(r.RequestURI, "/") {
		return r.RequestURI
	}
	return r.URL.RequestURI()
}

// Middleware records each request as one operation, and replays its recorded values. It works
// with every router that takes an http.Handler. It does nothing when REPROIT_CONTROL is unset.
//
// Put it outside the recovery middleware of the app, or inside it: a panic is recorded and then
// raised again with the same value. A recovery inside Middleware hides the panic from it, so call
// ObservePanic there.
func Middleware(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		c := active()
		if c == nil || r.Method == http.MethodConnect || opFrom(r.Context()) != nil {
			next.ServeHTTP(w, r)
			return
		}
		p, ok := c.breaker.admit()
		if !ok {
			next.ServeHTTP(w, r)
			return
		}
		c.serve(p, next, w, r)
	})
}

// start reads the body ahead and opens the op. The returned request has the same body.
func (c *client) start(p permit, r *http.Request) (*op, reply, *http.Request) {
	var (
		body   []byte
		reason string
	)
	if r.Body != nil && r.Body != http.NoBody && r.ContentLength != 0 {
		wait := recordPatience
		if c.mode == Replay {
			wait = replayPatience
		}
		var out io.ReadCloser
		out, body, reason = readAhead(r.Body, r.ContentLength, wait)
		copied := *r
		copied.Body = out
		r = &copied
	}
	ids := identity{id: r.Header.Get(OpHeader)}
	ok := validID(ids.id)
	if c.mode == Record {
		ids.id, ok = newID(8)
	}
	if t := r.Header.Get(TraceHeader); validID(t) {
		ids.trace = t
	} else if t, made := newID(16); made {
		ids.trace = t
	} else {
		ok = false
	}
	if parent := r.Header.Get(ParentHeader); validID(parent) {
		ids.parent = parent
	}
	// In replay, a request with no whole body is not the recorded one.
	if !ok || (c.mode == Replay && reason != "") {
		p.release()
		return nil, reply{}, r
	}
	var msg map[string]any
	if reason != "" {
		msg = skipFrame(cutBytes(targetOf(r), maxMessageBytes), reason)
	} else {
		msg = map[string]any{"t": "start", "req": map[string]any{
			"method": r.Method, "target": targetOf(r),
			"headers": requestHeaders(r), "body": bodyJSON(body),
		}}
	}
	o, got, _ := c.begin(p, ids, msg)
	return o, got, r
}

func (c *client) serve(p permit, next http.Handler, w http.ResponseWriter, r *http.Request) {
	o, got, r := c.start(p, r)
	if o == nil {
		if c.mode == Replay {
			w.Header().Set("Content-Type", "text/plain; charset=utf-8")
			w.WriteHeader(http.StatusInternalServerError)
			_, _ = io.WriteString(w, "reproit: "+noReplayData)
			return
		}
		next.ServeHTTP(w, r)
		return
	}
	// Replay always captures. Record captures only when the engine asked for this op.
	rec := &recorder{ResponseWriter: w, head: r.Method == http.MethodHead,
		capture: c.mode == Replay || got.CaptureResponse}
	ended := false
	end := func(res result) {
		if !ended {
			ended = true
			c.end(o, res, false)
		}
	}
	// A hijacked connection, such as a websocket, can live for hours. Its op must not stay in
	// flight, because it would make the calls of other ops ambiguous.
	rec.onHijack = func() {
		if r.Header.Get("Upgrade") != "" {
			end(result{status: http.StatusSwitchingProtocols})
		}
	}
	r = r.WithContext(withOp(r.Context(), o))
	returned := false
	defer func() {
		if returned {
			return
		}
		v := recover()
		if v == nil { // runtime.Goexit
			end(result{status: 500, failed: &failure{Kind: "goexit",
				Message: "the handler ended its goroutine"}})
			return
		}
		failed := panicIdentity(v)
		if seen := o.error(); seen != nil {
			failed = *seen
		}
		err, _ := v.(error)
		lost := errors.Is(err, http.ErrAbortHandler) || errors.Is(err, context.Canceled)
		if lost && clientGone(r) {
			if c.mode == Record {
				end(result{status: 499})
			}
		} else {
			end(result{status: 500, failed: &failed})
		}
		panic(v)
	}()
	next.ServeHTTP(wrap(rec), r)
	returned = true
	c.finish(o, rec, r, end)
}

func clientGone(r *http.Request) bool {
	return errors.Is(r.Context().Err(), context.Canceled)
}

func (c *client) finish(o *op, rec *recorder, r *http.Request, end func(result)) {
	status := rec.status
	if status == 0 {
		status = http.StatusOK
	}
	failed := o.error()
	// A response under 500 is an answer of the app, also when it names an error.
	if status < 500 && !clientGone(r) {
		failed = nil
	}
	if clientGone(r) && !rec.whole() {
		// A 499 is no failure and no success. A failure that the app had stays one. Replay sends
		// nothing, because its request got no answer.
		if failed != nil && status < 500 {
			status = 500
		}
		if status < 500 {
			status = 499
		}
		if c.mode == Record || failed != nil || status >= 500 {
			end(result{status: status, failed: failed})
		}
		return
	}
	var response map[string]any
	if !rec.hijacked {
		response = rec.response()
	}
	end(result{status: status, failed: failed, response: response})
}
