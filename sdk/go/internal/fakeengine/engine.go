// Package fakeengine speaks the engine side of the NDJSON control protocol, for the tests of the
// SDK and of its nested modules.
package fakeengine

import (
	"bufio"
	"encoding/json"
	"net"
	"sync"
	"testing"
	"time"
)

// Frame is one line that the SDK sent.
type Frame = map[string]any

// Engine answers each frame. Set its fields before the first frame, or with Set.
type Engine struct {
	Replay   bool
	Ticks    Frame
	Payload  string
	Metadata [][2]string
	Capture  bool          // ask for the response in each record `start` reply
	Garbage  string        // answer each frame but the hello with this line
	NoWait   bool          // allow `no_wait` in each record `start` reply
	Delay    time.Duration // hold each `start` and `skip` reply for this long
	Silent   map[string]bool
	NoRead   bool // read nothing after the hello

	listener net.Listener
	mu       sync.Mutex
	frames   []Frame
	conns    []net.Conn
}

// Start listens on a loopback port until the test ends.
func Start(t testing.TB, set ...func(*Engine)) *Engine {
	t.Helper()
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	e := &Engine{listener: l, Ticks: Frame{}, Silent: map[string]bool{}}
	for _, f := range set {
		f(e)
	}
	go e.accept()
	t.Cleanup(e.close)
	return e
}

// Addr is the value of REPROIT_CONTROL.
func (e *Engine) Addr() string { return e.listener.Addr().String() }

// Set changes a field of a running engine.
func (e *Engine) Set(change func(*Engine)) {
	e.mu.Lock()
	defer e.mu.Unlock()
	change(e)
}

func (e *Engine) close() {
	_ = e.listener.Close()
	e.mu.Lock()
	defer e.mu.Unlock()
	for _, c := range e.conns {
		_ = c.Close()
	}
}

func (e *Engine) accept() {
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

func (e *Engine) serve(c net.Conn) {
	r := bufio.NewReader(c)
	for {
		line, err := r.ReadBytes('\n')
		if err != nil {
			return
		}
		var f Frame
		if err := json.Unmarshal(line, &f); err != nil {
			return
		}
		e.mu.Lock()
		e.frames = append(e.frames, f)
		kind, _ := f["t"].(string)
		reply := Frame{"id": f["id"], "t": "ok", "capture_response": e.Capture}
		var delay time.Duration
		if kind == "start" || kind == "skip" {
			delay = e.Delay
			if e.NoWait && !e.Replay && kind == "start" {
				reply["no_wait"] = true
			}
		}
		switch {
		case kind == "hello":
			reply["t"], reply["mode"] = "hello", "record"
		case kind == "start" && e.Replay:
			reply["t"], reply["ticks"] = "ticks", e.Ticks
			if e.Payload != "" {
				reply["payload"] = Frame{"text": e.Payload}
				reply["metadata"] = e.Metadata
			}
		}
		out, _ := json.Marshal(reply)
		if e.Garbage != "" && kind != "hello" {
			out = []byte(e.Garbage)
		}
		silent, stop := e.Silent[kind], e.NoRead
		e.mu.Unlock()
		time.Sleep(delay)
		if !silent {
			_, _ = c.Write(append(out, '\n'))
		}
		if stop && kind == "hello" {
			return // the connection stays open, and nothing reads it
		}
	}
}

// Of is the frames of one type, in order.
func (e *Engine) Of(kind string) []Frame {
	e.mu.Lock()
	defer e.mu.Unlock()
	var out []Frame
	for _, f := range e.frames {
		if f["t"] == kind {
			out = append(out, f)
		}
	}
	return out
}

// Ends waits for n `end` frames. They can come after the response.
func (e *Engine) Ends(t testing.TB, n int) []Frame {
	t.Helper()
	for deadline := time.Now().Add(5 * time.Second); ; time.Sleep(5 * time.Millisecond) {
		if got := e.Of("end"); len(got) >= n {
			return got
		} else if time.Now().After(deadline) {
			t.Fatalf("got %d end frames, want %d", len(got), n)
		}
	}
}

// At walks a frame: At(f, "outcome", "error", "kind").
func At(v any, path ...any) any {
	for _, p := range path {
		switch key := p.(type) {
		case string:
			m, _ := v.(Frame)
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

// Order is the type of each frame, in the order of arrival.
func (e *Engine) Order() []any {
	e.mu.Lock()
	defer e.mu.Unlock()
	var out []any
	for _, f := range e.frames {
		out = append(out, f["t"])
	}
	return out
}
