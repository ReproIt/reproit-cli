package reproit

import (
	"context"
	"net/http"
	"reflect"
	"sync"
	"testing"
	"time"

	"github.com/ReproIt/reproit-cli/sdk/go/internal/fakeengine"
)

// grant sends the first request, whose reply gives the permission. It returns the engine and a
// function that sends one more request and reports how long it took.
func grant(t *testing.T) (*fakeengine.Engine, func() time.Duration) {
	t.Helper()
	e := startEngine(t, Record, func(e *fakeengine.Engine) { e.NoWait = true })
	s := serve(t, func(http.ResponseWriter, *http.Request) {})
	ask := func() time.Duration {
		started := time.Now()
		if status, _ := send(t, s, "GET", "/", ""); status != 200 {
			t.Fatal(status)
		}
		return time.Since(started)
	}
	ask()
	if _, field := e.Of("start")[0]["no_wait"]; field {
		t.Fatal("the first start has no field")
	}
	return e, ask
}

// age moves the last reply that allowed `no_wait` into the past.
func age(t *testing.T, by time.Duration) {
	t.Helper()
	live := active().live.Load()
	live.mu.Lock()
	defer live.mu.Unlock()
	live.allowedAt = live.allowedAt.Add(-by)
}

// expireUnwaited moves each deadline of an unwaited start into the past.
func expireUnwaited() {
	live := active().live.Load()
	live.mu.Lock()
	defer live.mu.Unlock()
	for i := range live.unwaited {
		live.unwaited[i].deadline = time.Now()
	}
}

func waitForPermission(t *testing.T, want permission) {
	t.Helper()
	live := active().live.Load()
	for deadline := time.Now().Add(5 * time.Second); ; time.Sleep(time.Millisecond) {
		live.mu.Lock()
		got := live.permission
		live.mu.Unlock()
		if got == want {
			return
		}
		if time.Now().After(deadline) {
			t.Fatal("permission", got, "want", want)
		}
	}
}

func TestAllowedHandlerDoesNotWaitForTheStartReply(t *testing.T) {
	e, ask := grant(t)
	waitForPermission(t, allowed)
	ask()
	waitForPermission(t, allowed)
	e.Set(func(e *fakeengine.Engine) { e.Silent["start"] = true })
	if took := ask(); took > time.Second {
		t.Fatal("the handler waited", took)
	}
	e.Ends(t, 3)
	want := []any{"hello", "start", "end", "start", "end", "start", "end"}
	if got := e.Order(); !reflect.DeepEqual(got, want) {
		t.Fatal(got)
	}
	if e.Of("start")[2]["no_wait"] != true {
		t.Fatal(e.Of("start"))
	}
}

func TestReplyWithoutPermissionTakesItBack(t *testing.T) {
	e, ask := grant(t)
	waitForPermission(t, allowed)
	e.Set(func(e *fakeengine.Engine) { e.NoWait = false })
	ask()
	waitForPermission(t, takenBack)
	e.Set(func(e *fakeengine.Engine) { e.Delay = 200 * time.Millisecond })
	if took := ask(); took < 200*time.Millisecond {
		t.Fatal("the handler did not wait", took)
	}
	if got := e.Of("start")[2]["no_wait"]; got != false {
		t.Fatal(got)
	}
}

// The engine takes a `false` to mean that no unwaited `start` is on its way. So no `true` can
// follow a `false` on the wire, also while many ops start as the permission is taken back.
func TestNoAllowedStartFollowsATakenBackOne(t *testing.T) {
	for range 20 {
		e, _ := grant(t)
		waitForPermission(t, allowed)
		job := NewJob("j", func(context.Context, int, JobMeta) (int, error) { return 1, nil })
		var wg sync.WaitGroup
		for i := range 64 {
			wg.Add(1)
			go func() {
				defer wg.Done()
				if i == 16 {
					e.Set(func(e *fakeengine.Engine) { e.NoWait = false })
				}
				_, _ = job.Run(context.Background(), i, nil)
			}()
		}
		wg.Wait()
		e.Ends(t, 65)
		taken := false
		for _, start := range e.Of("start") {
			switch start["no_wait"] {
			case false:
				taken = true
			case true:
				if taken {
					t.Fatal("an allowed start follows a taken back one", e.Of("start"))
				}
			}
		}
	}
}

func TestSilentEngineIsFoundAfterTheLease(t *testing.T) {
	e, ask := grant(t)
	waitForPermission(t, allowed)
	e.Set(func(e *fakeengine.Engine) { e.Silent["start"] = true })
	age(t, lease)
	if took := ask(); took < recordWait {
		t.Fatal("the handler did not wait", took)
	}
	if active().breaker.isClosed() {
		t.Fatal("the breaker must be open")
	}
}

func TestLateReplyToAnUnwaitedStartOpensTheBreaker(t *testing.T) {
	e, ask := grant(t)
	waitForPermission(t, allowed)
	e.Set(func(e *fakeengine.Engine) { e.Silent["start"] = true })
	ask()
	e.Ends(t, 2)
	if !active().breaker.isClosed() {
		t.Fatal("the reply is not late yet")
	}
	expireUnwaited()
	ask() // runs without Repro It
	live := active().live.Load()
	live.mu.Lock()
	defer live.mu.Unlock()
	if active().breaker.isClosed() || len(live.pending) != 0 || len(live.unwaited) != 0 {
		t.Fatal("breaker", active().breaker.isClosed(), live.pending, live.unwaited)
	}
	if len(e.Of("start")) != 2 {
		t.Fatal(e.Of("start"))
	}
}

func TestAllowedJobAndOversizedStart(t *testing.T) {
	e, _ := grant(t)
	waitForPermission(t, allowed)
	e.Set(func(e *fakeengine.Engine) { e.Silent["start"] = true })
	started := time.Now()
	job := NewJob("j", func(context.Context, int, JobMeta) (int, error) { return 1, nil })
	if _, err := job.Run(t.Context(), 1, nil); err != nil || time.Since(started) > time.Second {
		t.Fatal("the job waited", err, time.Since(started))
	}
	e.Ends(t, 2)
	if e.Of("start")[1]["no_wait"] != true {
		t.Fatal(e.Of("start"))
	}
	// A `skip` has no field and always waits.
	e.Set(func(e *fakeengine.Engine) {
		e.Silent["start"], e.Delay = false, 200*time.Millisecond
	})
	started = time.Now()
	_, done := SkipOp(t.Context(), "stream")
	done(nil)
	if took := time.Since(started); took < 200*time.Millisecond {
		t.Fatal("skip did not wait", took)
	}
	if _, field := e.Of("skip")[0]["no_wait"]; field {
		t.Fatal(e.Of("skip"))
	}
	// The reply to a `skip` says nothing of the permission.
	waitForPermission(t, allowed)
}

func TestReplayHasNoField(t *testing.T) {
	e := startEngine(t, Replay, func(e *fakeengine.Engine) { e.NoWait = true })
	s := serve(t, func(http.ResponseWriter, *http.Request) {})
	for range 2 {
		send(t, s, "GET", "/", "", OpHeader, "op1")
	}
	for _, start := range e.Of("start") {
		if _, field := start["no_wait"]; field {
			t.Fatal(start)
		}
	}
}
