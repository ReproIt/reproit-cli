package reproit

import (
	"context"
	"reflect"
	"testing"

	"github.com/ReproIt/reproit-cli/sdk/go/internal/fakeengine"
)

type order struct {
	ID int `json:"id"`
}

func TestJobRecord(t *testing.T) {
	e := startEngine(t, Record, capture)
	job := NewJob("charge", func(ctx context.Context, o order, m JobMeta) (string, error) {
		switch o.ID {
		case 2:
			return "", errBoom
		case 3:
			panic("kaput")
		}
		return "ok " + m["id"] + " " + CurrentOp(ctx), nil
	})
	out, err := job.Run(ContextWithRemoteParent(t.Context(), "tr1", "par1"), order{1},
		JobMeta{"id": "7"})
	start := e.Of("start")[0]
	end := e.Ends(t, 1)[0]
	if err != nil || out != "ok 7 "+start["op"].(string) {
		t.Fatal(out, err)
	}
	if at(start, "req", "method") != "JOB" || at(start, "req", "target") != "/charge" ||
		at(start, "req", "body", "text") != `{"id":1}` || start["trace"] != "tr1" ||
		start["parent"] != "par1" || !reflect.DeepEqual(at(start, "req", "headers"),
		[]any{[]any{"id", "7"}}) {
		t.Fatal(start)
	}
	if at(end, "outcome", "status") != 200.0 ||
		at(end, "outcome", "response", "body", "text") != `"`+out+`"` {
		t.Fatal(end)
	}
	if _, err := job.Run(t.Context(), order{2}, nil); err != errBoom {
		t.Fatal(err)
	}
	if end := e.Ends(t, 2)[1]; at(end, "outcome", "status") != 500.0 ||
		at(end, "outcome", "error", "message") != "boom" {
		t.Fatal(end)
	}
	func() {
		defer func() {
			if recover() != "kaput" {
				t.Error("the panic did not reach the caller")
			}
		}()
		_, _ = job.Run(t.Context(), order{3}, nil)
	}()
	if end := e.Ends(t, 3)[2]; at(end, "outcome", "error", "kind") != "panic" {
		t.Fatal(end)
	}
}

func TestNestedJobsAndRunOp(t *testing.T) {
	e := startEngine(t, Record)
	err := RunOp(t.Context(), "outer", order{1}, func(ctx context.Context, _ order) error {
		if err := RunOp(ctx, "inner", order{2}, func(context.Context, order) error {
			return nil
		}); err != nil {
			return err
		}
		// A job that cannot be recorded inside an op leaves its calls with that op.
		return RunOp(ctx, "hidden", func() {}, func(inner context.Context, _ func()) error {
			if CurrentOp(inner) != CurrentOp(ctx) {
				t.Error("the op changed")
			}
			return nil
		})
	})
	if err != nil {
		t.Fatal(err)
	}
	starts := e.Of("start")
	if len(starts) != 2 || len(e.Of("skip")) != 0 || starts[1]["parent"] != starts[0]["op"] ||
		starts[1]["trace"] != starts[0]["trace"] {
		t.Fatal(starts)
	}
}

func TestJobReplayRunsTheRecordedPayloadOnce(t *testing.T) {
	e := startEngine(t, Replay, func(e *fakeengine.Engine) {
		e.Payload, e.Metadata = `{"id":42}`, [][2]string{{"id", "9"}}
	})
	t.Setenv("REPROIT_REPLAY_JOB", "charge")
	t.Setenv("REPROIT_REPLAY_OP", "op-9")
	var got []any
	job := NewJob("charge", func(ctx context.Context, o order, m JobMeta) (int, error) {
		got = append(got, o.ID, m["id"], CurrentOp(ctx))
		return o.ID, nil
	})
	for _, id := range []int{1, 2} {
		if _, err := job.Run(t.Context(), order{id}, nil); err != nil {
			t.Fatal(err)
		}
	}
	// Replay after the first Run does nothing, so the process does not exit.
	job.Replay(t.Context())
	if !reflect.DeepEqual(got, []any{42, "9", "op-9", 2, "", ""}) {
		t.Fatal(got)
	}
	if ends := e.Of("end"); len(ends) != 1 || !reflect.DeepEqual(ends[0]["ticks"], obj{}) ||
		at(ends[0], "outcome", "response", "body", "text") != "42" {
		t.Fatal(ends)
	}
}

func TestJobReplayFailsClosed(t *testing.T) {
	startEngine(t, Replay, func(e *fakeengine.Engine) { e.Payload = `"text"` })
	t.Setenv("REPROIT_REPLAY_JOB", "charge")
	t.Setenv("REPROIT_REPLAY_OP", "op-9")
	err := RunOp(t.Context(), "charge", order{1}, func(context.Context, order) error {
		t.Error("the handler ran with no recorded payload")
		return nil
	})
	if err == nil {
		t.Fatal("no error")
	}
}

func TestSkipOp(t *testing.T) {
	e := startEngine(t, Record)
	ctx, done := SkipOp(t.Context(), "stream")
	if CurrentOp(ctx) == "" {
		t.Fatal("no op")
	}
	done(errBoom)
	if end := e.Ends(t, 1)[0]; e.Of("skip")[0]["target"] != "/stream" ||
		at(end, "outcome", "status") != 500.0 {
		t.Fatal(end)
	}
}
