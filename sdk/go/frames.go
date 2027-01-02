package reproit

import (
	"encoding/base64"
	"strings"
	"time"
	"unicode/utf8"
)

// refusedReason is longer than the engine takes, so that it drops the capture and counts it as
// too large. A capture without its ticks would replay wrong.
const refusedReason = 4001

// noReplayData is what the app or the job gets when the engine has nothing to replay.
const noReplayData = `replay has no recorded data for this request. Run it with "reproit <id>".`

// bodyJSON is {"text"} for UTF-8, else {"b64"}.
func bodyJSON(b []byte) map[string]any {
	if utf8.Valid(b) {
		return map[string]any{"text": string(b)}
	}
	return map[string]any{"b64": base64.StdEncoding.EncodeToString(b)}
}

func skipFrame(target, reason string) map[string]any {
	return map[string]any{"t": "skip", "target": target, "reason": reason}
}

// identity of an op: its ID, the trace, and the calling op.
type identity struct{ id, trace, parent string }

// begin sends a `start` or `skip` frame and makes the op from the reply. It returns false when the
// engine gave no usable reply, and then the request or job runs without Repro It.
func (c *client) begin(p permit, ids identity, msg map[string]any) (*op, reply, bool) {
	msg["op"] = ids.id
	if msg["t"] == "start" {
		msg["trace"] = ids.trace
		if ids.parent != "" {
			msg["parent"] = ids.parent
		}
	}
	id := c.nextID.Add(1)
	line, fits := c.encode(msg, id)
	start := msg["t"] == "start"
	if !fits || (start && len(line) > maxLine-noWaitRoom) {
		// The engine refuses the line. Its op must still open, or its calls go to other ops.
		target, _ := msg["target"].(string)
		if req, ok := msg["req"].(map[string]any); ok {
			target, _ = req["target"].(string)
		}
		skip := skipFrame(cutBytes(target, maxMessageBytes), tooLarge)
		skip["op"] = ids.id
		if line, fits = c.encode(skip, id); !fits {
			p.settle(false)
			return nil, reply{}, false
		}
		start = false
	}
	f := newFrame(id, line, true, time.Now().Add(min(c.wait(), 5*time.Second)))
	f.start = start
	if !start {
		c.push(f) // a `skip` always waits
	} else if c.queueStart(f, p.probe) {
		return newOp(ids.id, ids.trace, Record, nil), reply{T: "ok"}, true
	}
	got, result := c.await(f)
	p.settle(c.mode == Record && (result == hungUnsent || result == hungSent))
	if result == hungSent && c.mode == Record {
		// The engine can still read the `start` later. Without an `end`, the op would stay open
		// there and make later calls ambiguous.
		c.endStatus(ids.id, 499)
	}
	if result != answered {
		return nil, reply{}, false
	}
	switch {
	case c.mode == Record && got.T == "ok":
		return newOp(ids.id, ids.trace, Record, nil), got, true
	case c.mode == Replay && got.T == "ticks" && got.Ticks != nil:
		return newOp(ids.id, ids.trace, Replay, got.Ticks), got, true
	}
	return nil, got, false
}

// endStatus queues an `end` with only a status.
func (c *client) endStatus(op string, status int) {
	id := c.nextID.Add(1)
	msg := map[string]any{"t": "end", "op": op, "ticks": ticks{},
		"outcome": map[string]any{"status": status, "error": nil}}
	if line, ok := c.encode(msg, id); ok {
		c.send(line, id)
	}
}

// result is what `end` says about an op.
type result struct {
	status   int
	failed   *failure
	response map[string]any
}

// endLine encodes the `end` frame. A frame that does not fit loses its response first, and then
// its ticks, which makes the engine drop the capture. Without an end the op would stay open.
func (c *client) endLine(o *op, r result, id uint64) ([]byte, bool) {
	o.mu.Lock()
	defer o.mu.Unlock()
	outcome := map[string]any{"status": min(max(r.status, 0), 65535), "error": r.failed}
	if o.reason != nil {
		outcome["capture_reason"] = *o.reason
	}
	if o.unrecorded != "" {
		outcome["unrecorded"] = o.unrecorded
	}
	if r.response != nil {
		outcome["response"] = r.response
	}
	// Replay reads nothing new, so its seen ticks are empty.
	msg := map[string]any{"t": "end", "op": o.id, "outcome": outcome, "ticks": o.seen}
	if line, ok := c.encode(msg, id); ok {
		return line, true
	}
	delete(outcome, "response")
	if line, ok := c.encode(msg, id); ok {
		return line, true
	}
	bare := map[string]any{"status": outcome["status"], "error": nil}
	if c.mode == Record {
		bare["capture_reason"] = strings.Repeat("x", refusedReason)
	}
	return c.encode(map[string]any{"t": "end", "op": o.id, "outcome": bare}, id)
}

// end sends `end`. With ack, it waits for the reply and returns false when the engine gave none.
func (c *client) end(o *op, r result, ack bool) bool {
	id := c.nextID.Add(1)
	line, ok := c.endLine(o, r, id)
	if !ok {
		return false
	}
	if ack {
		got, state := c.request(newFrame(id, line, true, time.Time{}))
		return state == answered && got.T == "ok"
	}
	c.sendEnd(line, id)
	return true
}
