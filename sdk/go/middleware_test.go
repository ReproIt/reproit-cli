package reproit

import (
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"reflect"
	"strings"
	"testing"

	"github.com/ReproIt/reproit-cli/sdk/go/internal/fakeengine"
)

var errBoom = errors.New("boom")

func TestWireFrames(t *testing.T) {
	e := startEngine(t, Record, capture)
	s := serve(t, func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		w.Header().Set("X-Seen", CurrentOp(r.Context()))
		w.WriteHeader(201)
		_, _ = w.Write(body)
		Now(r.Context())
		Float64(r.Context())
		NewUUID(r.Context())
		Env(r.Context(), "REPROIT_NOT_SET")
	})
	status, body := send(t, s, "POST", "/x?a=1", `{"n":1}`, TraceHeader, "trace-1",
		ParentHeader, "parent-1")
	if status != 201 || body != `{"n":1}` {
		t.Fatal(status, body)
	}
	end := e.Ends(t, 1)[0]
	hello, start := e.Of("hello")[0], e.Of("start")[0]
	if hello["sdk"] != "go" || hello["version"] != Version || hello["id"] != 0.0 {
		t.Fatal("hello", hello)
	}
	op, _ := start["op"].(string)
	if len(op) != 16 || end["op"] != op || start["trace"] != "trace-1" ||
		start["parent"] != "parent-1" || at(start, "req", "method") != "POST" ||
		at(start, "req", "target") != "/x?a=1" ||
		at(start, "req", "body", "text") != `{"n":1}` {
		t.Fatal("start", start)
	}
	headers := map[any]any{}
	for _, h := range at(start, "req", "headers").([]any) {
		headers[at(h, 0)] = at(h, 1)
	}
	if headers["content-length"] != "7" || headers["host"] == nil {
		t.Fatal("headers", headers)
	}
	if at(end, "outcome", "status") != 201.0 || at(end, "outcome", "error") != nil ||
		at(end, "outcome", "response", "body", "text") != `{"n":1}` {
		t.Fatal("end", end)
	}
	ticks := end["ticks"].(obj)
	if len(ticks["clock"].([]any)) != 1 || len(ticks["rand"].([]any)) != 1 ||
		len(ticks["uuid"].([]any)) != 1 || at(ticks, "env", "REPROIT_NOT_SET") != nil {
		t.Fatal("ticks", ticks)
	}
}

func TestReplayServesTicks(t *testing.T) {
	e := startEngine(t, Replay, func(e *fakeengine.Engine) {
		e.Ticks = obj{"clock": []any{1765800000000.5}, "rand": []any{0.25},
			"uuid":   []any{"00000000-0000-4000-8000-000000000001"},
			"env":    obj{"A": "recorded", "HOME": nil},
			"values": obj{"flags": []any{obj{"beta": true}}, "gone": []any{marker(errNotJSON)}}}
	})
	s := serve(t, func(w http.ResponseWriter, r *http.Request) {
		ctx := r.Context()
		first, held := Now(ctx).UnixMicro(), Now(ctx).UnixMicro()
		a, _ := Env(ctx, "A")
		_, home := Env(ctx, "HOME")
		flags := RecordValue(ctx, "flags", func() map[string]bool { panic("called") })
		live := RecordValue(ctx, "gone", func() int { return 7 })
		spent := RecordValue(ctx, "flags", func() map[string]bool { return nil })
		rnd := []float64{Float64(ctx), Float64(ctx)}
		id := NewUUID(ctx)
		if first != 1765800000000500 || held != first || a != "recorded" || home ||
			!flags["beta"] || live != 7 || spent != nil || rnd[0] != 0.25 ||
			id != "00000000-0000-4000-8000-000000000001" || len(NewUUID(ctx)) != 36 {
			w.WriteHeader(500)
		}
		_, _ = io.WriteString(w, CurrentOp(ctx))
	})
	status, body := send(t, s, "GET", "/", "", OpHeader, "op-7")
	if status != 200 || body != "op-7" {
		t.Fatal(status, body)
	}
	end := e.Ends(t, 1)[0]
	if !reflect.DeepEqual(end["ticks"], obj{}) ||
		!strings.Contains(at(end, "outcome", "unrecorded").(string), `"gone"`) ||
		at(end, "outcome", "response", "body", "text") != "op-7" {
		t.Fatal("end", end)
	}
}

func TestReplayFailsClosed(t *testing.T) {
	startEngine(t, Replay, func(e *fakeengine.Engine) { e.Garbage = `{"id":1,"t":"error"}` })
	s := serve(t, func(http.ResponseWriter, *http.Request) { t.Error("the handler ran") })
	status, body := send(t, s, "GET", "/", "", OpHeader, "op-7")
	if status != 500 || !strings.Contains(body, "no recorded data") {
		t.Fatal(status, body)
	}
}

func TestPanicIsRecordedAndRaisedAgain(t *testing.T) {
	e := startEngine(t, Record)
	for i, value := range []any{"text", errBoom, http.ErrAbortHandler, 7} {
		var raised any
		h := Middleware(http.HandlerFunc(func(http.ResponseWriter, *http.Request) {
			panic(value)
		}))
		func() {
			defer func() { raised = recover() }()
			h.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest("GET", "/", nil))
		}()
		if raised != value {
			t.Fatalf("raised %v, want %v", raised, value)
		}
		end := e.Ends(t, i+1)[i]
		kind := []string{"panic", "*errors.errorString", "http.ErrAbortHandler", "panic"}[i]
		if at(end, "outcome", "status") != 500.0 || at(end, "outcome", "error", "kind") != kind {
			t.Fatal(end)
		}
		frame, _ := at(end, "outcome", "error", "frame").(string)
		if !strings.HasPrefix(frame, "middleware_test.go:") {
			t.Fatal("frame", frame)
		}
	}
}

func TestSelfHoldingPanicValueDoesNotOverflow(t *testing.T) {
	cycle := []any{nil}
	cycle[0] = cycle
	m := map[string]any{}
	m["m"] = m
	for _, v := range []any{cycle, m} {
		if got := panicIdentity(v).Message; !strings.HasPrefix(got, "a panic with a ") {
			t.Fatal(got)
		}
	}
}

func TestSetErrorAndObservePanic(t *testing.T) {
	e := startEngine(t, Record)
	s := serve(t, func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path == "/set" {
			SetError(r.Context(), errBoom)
			w.WriteHeader(500)
			return
		}
		defer func() { // the recovery of a framework inside the middleware
			if recover() != nil {
				w.WriteHeader(500)
			}
		}()
		defer ObservePanic(r.Context())
		var m map[string]int
		//lint:ignore SA5000 The test needs a runtime panic.
		m["x"] = 1
	})
	send(t, s, "GET", "/set", "")
	first := e.Ends(t, 1)[0]
	send(t, s, "GET", "/observe", "")
	second := e.Ends(t, 2)[1]
	if at(first, "outcome", "error", "message") != "boom" {
		t.Fatal(first)
	}
	if at(second, "outcome", "error", "kind") != "runtime.plainError" ||
		at(second, "outcome", "error", "frame") == nil {
		t.Fatal(second)
	}
}

// The wrapper has exactly the optional interfaces of the writer of the server.
func TestOptionalInterfaces(t *testing.T) {
	startEngine(t, Record, capture)
	check := func(w http.ResponseWriter) (out [4]bool) {
		_, out[0] = w.(http.Flusher)
		_, out[1] = w.(http.Hijacker)
		_, out[2] = w.(io.ReaderFrom)
		_, out[3] = w.(http.Pusher)
		return out
	}
	for _, http2 := range []bool{false, true} {
		var seen, bare [4]bool
		h := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path == "/bare" {
				bare = check(w)
				return
			}
			Middleware(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				seen = check(w)
			})).ServeHTTP(w, r)
		})
		s := httptest.NewUnstartedServer(h)
		s.EnableHTTP2 = http2
		if http2 {
			s.StartTLS()
		} else {
			s.Start()
		}
		for _, path := range []string{"/bare", "/wrapped"} {
			res, err := s.Client().Get(s.URL + path)
			if err != nil {
				t.Fatal(err)
			}
			res.Body.Close()
		}
		s.Close()
		if seen != bare {
			t.Fatalf("http2=%v: got %v, the server writer has %v", http2, seen, bare)
		}
	}
}

func TestFlushReadFromControllerAndHijack(t *testing.T) {
	e := startEngine(t, Record, capture)
	s := serve(t, func(w http.ResponseWriter, r *http.Request) {
		control := http.NewResponseController(w)
		switch r.URL.Path {
		case "/flush":
			_, _ = io.WriteString(w, "a")
			if err := control.Flush(); err != nil {
				t.Error(err)
			}
			_, _ = w.(io.ReaderFrom).ReadFrom(strings.NewReader("bc"))
			if err := control.EnableFullDuplex(); err != nil {
				t.Error(err)
			}
		case "/ws":
			conn, buf, err := control.Hijack()
			if err != nil {
				t.Error(err)
				return
			}
			_, _ = buf.WriteString("HTTP/1.1 101 Switching Protocols\r\n\r\n")
			_ = buf.Flush()
			defer conn.Close()
			// The op has ended while the connection still lives.
			e.Ends(t, 2)
		}
	})
	if _, body := send(t, s, "GET", "/flush", ""); body != "abc" {
		t.Fatal(body)
	}
	if got := at(e.Ends(t, 1)[0], "outcome", "response", "body", "text"); got != "abc" {
		t.Fatal(got)
	}
	req, _ := http.NewRequest("GET", s.URL+"/ws", nil)
	req.Header.Set("Upgrade", "websocket")
	req.Header.Set("Connection", "Upgrade")
	res, err := http.DefaultTransport.RoundTrip(req)
	if err != nil {
		t.Fatal(err)
	}
	res.Body.Close()
	ends := e.Ends(t, 2)
	if at(ends[1], "outcome", "status") != 101.0 || at(ends[1], "outcome", "response") != nil {
		t.Fatal(ends[1])
	}
}

func TestInternalHostsAndTransport(t *testing.T) {
	hosts := []string{"orders.internal", "pay:8001", "[::1]:9000", "web:443"}
	for raw, want := range map[string]bool{
		"http://Orders.Internal:99/": true, "http://pay:8001/": true, "http://pay/": false,
		"http://[::1]:9000/": true, "http://[::1]:9001/": false, "https://web/": true,
		"http://web/": false, "http://other/": false,
	} {
		u, _ := url.Parse(raw)
		if isInternal(u, hosts) != want {
			t.Error(raw, want)
		}
	}
	e := startEngine(t, Record)
	got := make(chan http.Header, 2)
	target := httptest.NewServer(http.HandlerFunc(func(_ http.ResponseWriter, r *http.Request) {
		got <- r.Header.Clone()
	}))
	defer target.Close()
	client := &http.Client{Transport: Transport(nil)}
	s := serve(t, func(_ http.ResponseWriter, r *http.Request) {
		req, _ := http.NewRequestWithContext(r.Context(), "GET", target.URL, nil)
		res, err := client.Do(req)
		if err != nil {
			t.Error(err)
			return
		}
		res.Body.Close()
		if len(req.Header) != 0 {
			t.Error("the request of the caller changed", req.Header)
		}
	})
	send(t, s, "GET", "/", "", TraceHeader, "t1")
	inside := <-got
	if inside.Get(OpHeader) != e.Of("start")[0]["op"] || inside.Get(TraceHeader) != "" {
		t.Fatal(inside)
	}
	res, err := client.Get(target.URL)
	if err != nil {
		t.Fatal(err)
	}
	res.Body.Close()
	if outside := <-got; outside.Get(OpHeader) != "" {
		t.Fatal(outside)
	}
}

func TestProxyForLoopbackAndNoProxy(t *testing.T) {
	env := map[string]string{"HTTP_PROXY": "http://127.0.0.1:7000", "NO_PROXY": "skip.test,db:80"}
	proxy := proxyFor(func(n string) string { return env[n] })
	for raw, want := range map[string]bool{
		"http://localhost:8080/": true, "http://127.0.0.1:9/": true,
		"http://127.0.0.1:7000/": false, "http://a.skip.test/": false,
		"http://skip.test/": false, "http://db:80/": false, "http://db:81/": true,
		"https://x/": false,
	} {
		u, _ := url.Parse(raw)
		got, _ := proxy(&http.Request{URL: u})
		if (got != nil) != want {
			t.Error(raw, got)
		}
	}
}

func TestMessageHeaders(t *testing.T) {
	startEngine(t, Record)
	o := newOp("op1", "tr", Record, nil)
	ctx := withOp(t.Context(), o)
	nats := map[string][]string{"Reproit-Op": {"old"}, "a": {"1"}}
	got := TagHeader(ctx, nats)
	if !reflect.DeepEqual(got, map[string][]string{"a": {"1"}, "reproit-op": {"op1"}}) ||
		nats["Reproit-Op"] == nil {
		t.Fatal(got, nats)
	}
	if TagTable(ctx, map[string]any(nil))["reproit-op"] != "op1" {
		t.Fatal("table")
	}
	type header struct {
		Key   string
		Value []byte
	}
	kafka := KafkaHeaders(ctx, []header{{"x-reproit-op", []byte("old")}, {"k", nil}})
	if len(kafka) != 2 || string(kafka[1].Value) != "op1" {
		t.Fatal(kafka)
	}
	type sarama struct{ Key, Value []byte }
	if s := SaramaHeaders(ctx, []sarama(nil)); string(s[0].Key) != "reproit-op" {
		t.Fatal(s)
	}
	if TagHeader(t.Context(), nats)["Reproit-Op"] == nil ||
		KafkaHeaders(t.Context(), kafka)[0].Key != "k" {
		t.Fatal("outside an op nothing changes")
	}
}
