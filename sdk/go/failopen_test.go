package reproit

import (
	"context"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/ReproIt/reproit-cli/sdk/go/internal/fakeengine"
)

func echo(w http.ResponseWriter, r *http.Request) {
	body, err := io.ReadAll(r.Body)
	if err != nil {
		w.WriteHeader(400)
		return
	}
	_, _ = w.Write(body)
}

func quick(t *testing.T, s *httptest.Server, within time.Duration) {
	t.Helper()
	started := time.Now()
	if status, body := send(t, s, "POST", "/", "hi"); status != 200 || body != "hi" {
		t.Fatal(status, body)
	}
	if took := time.Since(started); took > within {
		t.Fatal("took", took)
	}
}

func TestAbsentEngineCostsNothing(t *testing.T) {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	addr := l.Addr().String()
	l.Close()
	Configure(addr, Record)
	defer Configure("", Record)
	s := serve(t, echo)
	quick(t, s, time.Second)
	quick(t, s, time.Second)
	if !active().breaker.isClosed() {
		t.Fatal("a refused connection must not open the breaker")
	}
}

func TestHungEngineOpensTheBreaker(t *testing.T) {
	e := startEngine(t, Record, func(e *fakeengine.Engine) { e.Silent["start"] = true })
	s := serve(t, echo)
	quick(t, s, 3*time.Second)
	// The op whose start timed out still gets an end, so it does not stay open.
	if end := e.Ends(t, 1)[0]; at(end, "outcome", "status") != 499.0 {
		t.Fatal(end)
	}
	for range 3 {
		quick(t, s, 500*time.Millisecond)
	}
	if len(e.Of("start")) != 1 {
		t.Fatal("the breaker is open", e.Of("start"))
	}
	// After the cooldown, one op probes the engine.
	breaker := active().breaker
	breaker.mu.Lock()
	breaker.until = time.Now()
	breaker.mu.Unlock()
	e.Set(func(e *fakeengine.Engine) { e.Silent["start"] = false })
	quick(t, s, time.Second)
	if len(e.Of("start")) != 2 || !breaker.isClosed() {
		t.Fatal("the probe closes the breaker")
	}
}

func TestStalledSocketNeverBlocksARequest(t *testing.T) {
	startEngine(t, Record, func(e *fakeengine.Engine) { e.NoRead = true })
	s := serve(t, echo)
	big := strings.Repeat("x", 3*1024*1024)
	var wg sync.WaitGroup
	for range 12 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			status, body := send(t, s, "POST", "/", big)
			if status != 200 || len(body) != len(big) {
				t.Error(status, len(body))
			}
		}()
	}
	started := time.Now()
	wg.Wait()
	if took := time.Since(started); took > 6*time.Second {
		t.Fatal("took", took)
	}
	quick(t, s, 500*time.Millisecond)
}

func TestBreakerOnlyTheProbeChangesAnOpenBreaker(t *testing.T) {
	now := time.Unix(0, 0)
	b := newBreaker()
	b.now = func() time.Time { return now }
	early, _ := b.admit()
	late, _ := b.admit()
	early.settle(true)
	now = now.Add(20 * time.Second)
	late.settle(true) // waited from before: no longer cooldown
	now = now.Add(10 * time.Second)
	probe, ok := b.admit()
	if !ok {
		t.Fatal("the cooldown is over")
	}
	if _, ok := b.admit(); ok {
		t.Fatal("one probe at a time")
	}
	probe.release()
	next, ok := b.admit()
	if !ok {
		t.Fatal("a released probe leaves the next op to probe")
	}
	next.settle(false)
	if !b.isClosed() {
		t.Fatal("closed")
	}
}

func TestBodyOverTheLimitRunsAsASkippedOp(t *testing.T) {
	e := startEngine(t, Record, capture)
	s := serve(t, echo)
	big := strings.Repeat("y", maxBody+1)
	if status, body := send(t, s, "POST", "/u?q=1", big); status != 200 || body != big {
		t.Fatal(status, len(body))
	}
	end := e.Ends(t, 1)[0]
	skip := e.Of("skip")[0]
	if skip["reason"] != tooLarge || skip["target"] != "/u?q=1" || skip["op"] != end["op"] ||
		at(end, "outcome", "response") != nil {
		t.Fatal(skip, end)
	}
}

// A body of unknown length that is over the limit, or that pauses, still reaches the handler.
func TestStreamedBodies(t *testing.T) {
	e := startEngine(t, Record)
	s := serve(t, echo)
	for i, c := range []struct {
		size   int
		pause  time.Duration
		reason string
	}{{maxBody + 70_000, 0, tooLarge}, {1000, 600 * time.Millisecond, unreadable}} {
		read, write := io.Pipe()
		go func() {
			part := strings.Repeat("z", c.size/2)
			_, _ = io.WriteString(write, part)
			time.Sleep(c.pause)
			_, _ = io.WriteString(write, part)
			write.Close()
		}()
		res, err := http.Post(s.URL, "text/plain", read)
		if err != nil {
			t.Fatal(err)
		}
		got, _ := io.ReadAll(res.Body)
		res.Body.Close()
		if len(got) != c.size/2*2 {
			t.Fatal(len(got))
		}
		e.Ends(t, i+1)
		if e.Of("skip")[i]["reason"] != c.reason {
			t.Fatal(e.Of("skip")[i])
		}
	}
}

func TestBodyReaderPanicStaysInTheRequest(t *testing.T) {
	startEngine(t, Record)
	h := Middleware(http.HandlerFunc(func(_ http.ResponseWriter, r *http.Request) {
		_, _ = io.ReadAll(r.Body)
	}))
	req := httptest.NewRequest("POST", "/", nil)
	req.Body, req.ContentLength = io.NopCloser(panicReader{}), -1
	defer func() {
		if recover() != "read" {
			t.Fatal("the panic of the reader did not reach the handler")
		}
	}()
	h.ServeHTTP(httptest.NewRecorder(), req)
}

type panicReader struct{}

func (panicReader) Read([]byte) (int, error) { panic("read") }

func TestClientThatGoesAwayIsNoFailure(t *testing.T) {
	e := startEngine(t, Record, capture)
	entered := make(chan struct{})
	s := serve(t, func(_ http.ResponseWriter, r *http.Request) {
		close(entered)
		<-r.Context().Done()
	})
	ctx, cancel := context.WithCancel(t.Context())
	req, _ := http.NewRequestWithContext(ctx, "GET", s.URL, nil)
	go func() {
		<-entered
		cancel()
	}()
	if _, err := http.DefaultClient.Do(req); err == nil {
		t.Fatal("canceled")
	}
	end := e.Ends(t, 1)[0]
	if at(end, "outcome", "status") != 499.0 || at(end, "outcome", "response") != nil {
		t.Fatal(end)
	}
}

func TestOffWhenUnconfigured(t *testing.T) {
	Configure("", Record)
	ran := false
	h := Middleware(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		ran = CurrentOp(r.Context()) == "" && TagSQL(r.Context(), "SELECT 1") == "SELECT 1"
		if _, ok := w.(*httptest.ResponseRecorder); !ok {
			t.Error("the writer changed")
		}
		Assert(r.Context(), false, "x")
	}))
	h.ServeHTTP(httptest.NewRecorder(), httptest.NewRequest("GET", "/", nil))
	if !ran {
		t.Fatal("not run")
	}
}

func TestOversizedEndStillEndsTheOp(t *testing.T) {
	e := startEngine(t, Record)
	s := serve(t, func(_ http.ResponseWriter, r *http.Request) {
		for range 3 {
			RecordValue(r.Context(), "big", func() string { return strings.Repeat("v", 3<<20) })
		}
	})
	send(t, s, "GET", "/", "")
	end := e.Ends(t, 1)[0]
	if reason, _ := at(end, "outcome", "capture_reason").(string); len(reason) != refusedReason ||
		end["ticks"] != nil {
		t.Fatal(end["ticks"])
	}
}
