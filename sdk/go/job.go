package reproit

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"slices"
	"sync/atomic"
)

// JobMeta is what the queue says about a message, such as its ID and attempt.
type JobMeta = map[string]string

// Job is a named job handler, for a queue message or a cron run. NewJob makes it. It is safe for
// concurrent use.
type Job[T, R any] struct {
	name     string
	handler  func(context.Context, T, JobMeta) (R, error)
	noResult bool
}

// NewJob registers handler as the job name. Keep the returned Job: it is the registration.
func NewJob[T, R any](
	name string, handler func(ctx context.Context, payload T, meta JobMeta) (R, error),
) *Job[T, R] {
	return &Job[T, R]{name: name, handler: handler}
}

// RunOp runs fn with payload as one job operation, with no registration. A job replay needs the
// registration of NewJob and a call to Replay, or a direct call of the job in a cron script.
func RunOp[T any](
	ctx context.Context, name string, payload T, fn func(context.Context, T) error,
) error {
	job := &Job[T, struct{}]{name: name, noResult: true,
		handler: func(ctx context.Context, p T, _ JobMeta) (struct{}, error) {
			return struct{}{}, fn(ctx, p)
		}}
	_, err := job.Run(ctx, payload, nil)
	return err
}

type remoteKey struct{}

// ContextWithRemoteParent keeps the trace and parent op that a message or an RPC carried, so that
// the next job in ctx joins that trace. Invalid IDs are ignored.
func ContextWithRemoteParent(ctx context.Context, trace, parent string) context.Context {
	if !validID(trace) {
		return ctx
	}
	if !validID(parent) {
		parent = ""
	}
	return context.WithValue(ctx, remoteKey{}, identity{trace: trace, parent: parent})
}

// jobRun is a job that has sent `start` or `skip`.
type jobRun struct {
	c     *client
	op    *op
	reply reply
}

var jobReplayed atomic.Pointer[client]

// openJob sends `start`. A nil run and a nil error mean that the handler runs without Repro It.
// The error says why the replayed job cannot run.
func openJob(
	ctx context.Context, name string, text []byte, textErr error, meta JobMeta,
) (*jobRun, error) {
	c := active()
	if c == nil {
		return nil, nil
	}
	outer := opFrom(ctx)
	ids, _ := ctx.Value(remoteKey{}).(identity)
	if outer != nil {
		ids = identity{trace: outer.trace, parent: outer.id}
	}
	var ok bool
	if ids.trace == "" {
		if ids.trace, ok = newID(16); !ok {
			return nil, nil
		}
	}
	if c.mode == Replay {
		// Only the first call of the recorded job runs as the op.
		if os.Getenv("REPROIT_REPLAY_JOB") != name || jobReplayed.Swap(c) == c {
			return nil, nil
		}
		ids.id = os.Getenv("REPROIT_REPLAY_OP")
		if !validID(ids.id) {
			return nil, fmt.Errorf("%s", noReplayData)
		}
	} else if ids.id, ok = newID(8); !ok {
		return nil, nil
	}
	p, ok := c.breaker.admit()
	if !ok {
		return nil, nil
	}
	msg, skip := jobFrame(c.mode, name, text, textErr, meta)
	if skip && outer != nil {
		p.release() // the op around a job that cannot be recorded keeps its calls
		return nil, nil
	}
	o, got, ok := c.begin(p, ids, msg)
	switch {
	case ok:
		return &jobRun{c: c, op: o, reply: got}, nil
	case c.mode == Replay:
		return nil, fmt.Errorf("%s", noReplayData)
	}
	return nil, nil
}

// jobFrame is the `start` frame of a job, or its `skip` frame when the payload is not JSON or is
// over the limit.
func jobFrame(
	mode Mode, name string, text []byte, textErr error, meta JobMeta,
) (map[string]any, bool) {
	target := "/" + name
	headers, size := [][2]string{}, len(text)
	for k, v := range meta {
		headers, size = append(headers, [2]string{k, v}), size+len(k)+len(v)
	}
	slices.SortFunc(headers, func(a, b [2]string) int { return slices.Compare(a[:], b[:]) })
	if mode == Replay {
		text, textErr, size = []byte("null"), nil, 0 // the engine has the recorded one
	}
	switch {
	case textErr != nil:
		warn(fmt.Sprintf("the payload of job %q", name), textErr)
		return skipFrame(target, unreadable), true
	case size > maxBody:
		return skipFrame(target, tooLarge), true
	}
	return map[string]any{"t": "start", "req": map[string]any{
		"method": "JOB", "target": target, "headers": headers,
		"body": map[string]any{"text": string(text)},
	}}, false
}

// recorded reads the payload and metadata of the `ticks` reply.
func recorded[T any](got reply) (payload T, meta JobMeta, err error) {
	if got.Payload == nil {
		return payload, nil, fmt.Errorf("the engine sent no job payload")
	}
	if !decode(json.RawMessage(got.Payload.Text), &payload) {
		return payload, nil, fmt.Errorf("the recorded payload does not fit %T", payload)
	}
	meta = JobMeta{}
	for _, p := range got.Metadata {
		meta[p[0]] = p[1]
	}
	return payload, meta, nil
}

// run calls the handler as the op and sends `end`. It reports whether the engine has the outcome,
// which only replay waits for. A panic of the handler is recorded and raised again.
func (j *Job[T, R]) run(
	ctx context.Context, run *jobRun, payload T, meta JobMeta,
) (out R, err error, acked bool) {
	replay := run.c.mode == Replay
	returned := false
	defer func() {
		if returned {
			return
		}
		v := recover()
		failed := failure{Kind: "goexit", Message: "the handler ended its goroutine"}
		if v != nil {
			failed = panicIdentity(v)
		}
		run.c.end(run.op, result{status: 500, failed: &failed}, replay)
		if v != nil {
			panic(v)
		}
	}()
	out, err = j.handler(withOp(ctx, run.op), payload, meta)
	returned = true
	res := result{status: 200}
	switch {
	case err != nil:
		res.status = 500
		res.failed = &failure{Kind: fmt.Sprintf("%T", err), Message: errorText(err)}
		if seen := run.op.error(); seen != nil {
			res.failed = seen
		}
	case !j.noResult && (replay || run.reply.CaptureResponse):
		// A result that does not serialize, or is too large, is left out. The job does not fail.
		if text, why := marshal(out, maxResultDepth); why == nil {
			res.response = map[string]any{"status": 200, "headers": [][2]string{},
				"body": map[string]any{"text": string(text)}}
		} else {
			warn("a job result", why)
		}
	}
	return out, err, run.c.end(run.op, res, replay)
}

// Run runs the handler as one operation with payload and metadata, and returns what it returns,
// so that the queue can retry. In the replay of this job, the handler gets the recorded payload
// and metadata, and Run returns an error when the engine has none.
func (j *Job[T, R]) Run(ctx context.Context, payload T, meta JobMeta) (R, error) {
	var zero R
	var text []byte
	var textErr error
	if active() != nil {
		text, textErr = marshal(payload, maxPayloadDepth)
	}
	run, err := openJob(ctx, j.name, text, textErr, meta)
	if err != nil {
		return zero, fmt.Errorf("reproit: replay of job %s: %w", j.name, err)
	}
	if run == nil {
		return j.handler(ctx, payload, meta)
	}
	if run.c.mode == Replay {
		if payload, meta, err = recorded[T](run.reply); err != nil {
			return zero, fmt.Errorf("reproit: replay of job %s: %w", j.name, err)
		}
	}
	out, err, _ := j.run(ctx, run, payload, meta)
	return out, err
}

// Replay runs the recorded job in the replay of this job, then exits the process: code 0 when the
// engine has the outcome, also a failed one, and code 1 when the replay cannot run. In every other
// case it does nothing. Call it once per job, before the queue consumer starts, because a queue
// has nothing to deliver offline.
func (j *Job[T, R]) Replay(ctx context.Context) {
	c := active()
	if c == nil || c.mode != Replay || os.Getenv("REPROIT_REPLAY_JOB") != j.name {
		return
	}
	run, err := openJob(ctx, j.name, nil, nil, nil)
	if run == nil && err == nil {
		return // an earlier Run of this job was the replay
	}
	fail := func(why any) {
		fmt.Fprintf(os.Stderr, "reproit: replay of job %s: %v\n", j.name, why)
		os.Exit(1)
	}
	if err != nil {
		fail(err)
	}
	payload, meta, err := recorded[T](run.reply)
	if err != nil {
		fail(err)
	}
	acked := false
	func() {
		// The panic of the job is its outcome, which run has sent.
		defer func() {
			if v := recover(); v != nil {
				fmt.Fprintf(os.Stderr, "reproit: the job panicked: %v\n", panicIdentity(v).Message)
				acked = true
			}
		}()
		_, _, acked = j.run(ctx, run, payload, meta)
	}()
	if !acked {
		fail("the engine did not acknowledge the end")
	}
	os.Exit(0)
}

// SkipOp opens an operation that writes no capture, for work that cannot be recorded, such as a
// streaming RPC. Its calls then never count for another operation. Call done with the error of the
// work. Inside an operation, or while replay runs, it changes nothing.
func SkipOp(ctx context.Context, name string) (_ context.Context, done func(error)) {
	none := func(error) {}
	c := active()
	if c == nil || c.mode == Replay || opFrom(ctx) != nil {
		return ctx, none
	}
	p, ok := c.breaker.admit()
	if !ok {
		return ctx, none
	}
	id, made := newID(8)
	trace, traced := newID(16)
	if !made || !traced {
		p.release()
		return ctx, none
	}
	o, _, ok := c.begin(p, identity{id: id, trace: trace}, skipFrame("/"+name, unreadable))
	if !ok {
		return ctx, none
	}
	return withOp(ctx, o), func(err error) {
		status := 200
		if err != nil {
			status = 500
		}
		c.end(o, result{status: status}, false)
	}
}
