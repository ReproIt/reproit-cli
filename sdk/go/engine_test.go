package reproit

import (
	"bufio"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"sync"
	"testing"
	"time"
)

func TestMain(m *testing.M) {
	// The list is read once, so it is set before the first test.
	os.Setenv("REPROIT_INTERNAL_HOSTS", "orders.internal, pay:8001,[::1]:9000")
	os.Exit(m.Run())
}

type obj = map[string]any

// fakeEngine speaks the engine side of the NDJSON control protocol.
type fakeEngine struct {
	listener net.Listener
	mode     Mode

	mu       sync.Mutex
	frames   []obj
	lines    []string
	conns    []net.Conn
	ticks    obj
	payload  string
	metadata [][2]string
	capture  bool
	garbage  string
	silent   map[string]bool
	noRead   bool // read nothing after the hello
}

// startEngine starts an engine and points the SDK at it.
func startEngine(t *testing.T, mode Mode, set ...func(*fakeEngine)) *fakeEngine {
	t.Helper()
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	e := &fakeEngine{listener: l, mode: mode, ticks: obj{}, silent: map[string]bool{}}
	for _, f := range set {
		f(e)
	}
	go e.accept()
	Configure(l.Addr().String(), mode)
	t.Cleanup(func() {
		Configure("", Record)
		e.close()
	})
	return e
}

func (e *fakeEngine) close() {
	_ = e.listener.Close()
	e.mu.Lock()
	defer e.mu.Unlock()
	for _, c := range e.conns {
		_ = c.Close()
	}
}

func (e *fakeEngine) accept() {
	for {
		c, err := e.listener.Accept()
		if err != nil {
			return
		}
		e.mu.Lock()
		e.conns = append(e.conns, c)
		e.mu.Unlock()
		go e.serve(c)
	}
}

func (e *fakeEngine) serve(c net.Conn) {
	r := bufio.NewReader(c)
	for {
		line, err := r.ReadString('\n')
		if err != nil {
			return
		}
		var f obj
		if err := json.Unmarshal([]byte(line), &f); err != nil {
			return
		}
		e.mu.Lock()
		e.frames = append(e.frames, f)
		e.lines = append(e.lines, line)
		kind, _ := f["t"].(string)
		reply := obj{"id": f["id"], "t": "ok", "capture_response": e.capture}
		switch {
		case kind == "hello":
			reply["t"], reply["mode"] = "hello", "record"
		case kind == "start" && e.mode == Replay:
			reply["t"], reply["ticks"] = "ticks", e.ticks
			if e.payload != "" {
				reply["payload"] = obj{"text": e.payload}
				reply["metadata"] = e.metadata
			}
		}
		out, _ := json.Marshal(reply)
		if e.garbage != "" && kind != "hello" {
			out = []byte(e.garbage)
		}
		silent, stop := e.silent[kind], e.noRead
		e.mu.Unlock()
		if !silent {
			_, _ = c.Write(append(out, '\n'))
		}
		if stop && kind == "hello" {
			return // keep the connection open and read nothing more
		}
	}
}

func (e *fakeEngine) of(kind string) []obj {
	e.mu.Lock()
	defer e.mu.Unlock()
	var out []obj
	for _, f := range e.frames {
		if f["t"] == kind {
			out = append(out, f)
		}
	}
	return out
}

// ends waits for n `end` frames. They come after the response.
func (e *fakeEngine) ends(t *testing.T, n int) []obj {
	t.Helper()
	for deadline := time.Now().Add(5 * time.Second); ; time.Sleep(5 * time.Millisecond) {
		if got := e.of("end"); len(got) >= n {
			return got
		} else if time.Now().After(deadline) {
			t.Fatalf("got %d end frames, want %d", len(got), n)
		}
	}
}

func (e *fakeEngine) end(t *testing.T) obj { t.Helper(); return e.ends(t, 1)[0] }

// at walks a frame: at(f, "outcome", "error", "kind").
func at(v any, path ...any) any {
	for _, p := range path {
		switch key := p.(type) {
		case string:
			m, _ := v.(obj)
			v = m[key]
		case int:
			l, _ := v.([]any)
			if key >= len(l) {
				return nil
			}
			v = l[key]
		}
	}
	return v
}

func serve(t *testing.T, h http.HandlerFunc) *httptest.Server {
	t.Helper()
	s := httptest.NewUnstartedServer(Middleware(h))
	s.Config.ErrorLog = discardLog()
	s.Start()
	t.Cleanup(s.Close)
	return s
}

// send does one request and returns the status and the body.
func send(
	t *testing.T, s *httptest.Server, method, path, body string, headers ...string,
) (int, string) {
	t.Helper()
	req, err := http.NewRequest(method, s.URL+path, strings.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	for i := 0; i+1 < len(headers); i += 2 {
		req.Header.Set(headers[i], headers[i+1])
	}
	client := &http.Client{Timeout: 10 * time.Second}
	res, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer res.Body.Close()
	out, err := io.ReadAll(res.Body)
	if err != nil {
		t.Fatal(err)
	}
	return res.StatusCode, string(out)
}
