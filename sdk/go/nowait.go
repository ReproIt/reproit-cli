package reproit

import (
	"strconv"
	"time"
)

// The engine can allow a shim to not wait for the reply to a `start`. The permission belongs to
// one connection. See "Handlers that do not wait" in docs/protocol.md.

// lease is how long a reply that allows `no_wait` lets handlers run at once. A silent engine is
// then found by a handler that waits.
const lease = time.Second

type permission int

const (
	// none: a `start` has no `no_wait` field.
	none permission = iota
	allowed
	takenBack
)

// waiter is what waits for the reply to one frame.
type waiter struct {
	reply chan reply // nil when no caller waits
	start bool
}

// expected is the deadline of a `start` whose handler did not wait.
type expected struct {
	id       uint64
	deadline time.Time
}

// settle takes the waiter of a reply from the pending map, and learns from the reply to a `start`.
func (c *conn) settle(got reply, missed *breaker) waiter {
	c.mu.Lock()
	late := c.sweep(time.Now())
	w := c.pending[got.ID]
	delete(c.pending, got.ID)
	if w.start && got.T == "ok" {
		c.heard(got)
	}
	c.mu.Unlock()
	if late {
		missed.trip()
	}
	return w
}

// heard applies an `ok` reply to a `start`. The caller holds the lock.
func (c *conn) heard(got reply) {
	switch {
	case got.NoWait:
		// time.Now has a monotonic reading, which no replay clock of the SDK changes.
		c.permission, c.allowedAt = allowed, time.Now()
	case c.permission == allowed:
		c.permission = takenBack
	}
}

// sweep forgets the unwaited starts that have a reply, and those that missed their deadline. It
// reports whether one missed it. The deadlines are in order, so no timer is necessary. The caller
// holds the lock.
func (c *conn) sweep(now time.Time) (hung bool) {
	for len(c.unwaited) > 0 {
		head := c.unwaited[0]
		_, open := c.pending[head.id]
		if open && now.Before(head.deadline) {
			break
		}
		if open {
			delete(c.pending, head.id)
			hung = true
		}
		c.unwaited = c.unwaited[1:]
	}
	return hung
}

// admit is breaker.admit after a check for late replies to unwaited starts.
func (c *client) admit() (permit, bool) {
	if live := c.live.Load(); live != nil {
		live.mu.Lock()
		hung := live.sweep(time.Now())
		live.mu.Unlock()
		if hung {
			c.breaker.trip()
		}
	}
	return c.breaker.admit()
}

// noWaitRoom is the length that the `no_wait` field adds to a line.
const noWaitRoom = len(`,"no_wait":false`)

// queueStart puts a `start` on the send queue, and reports true when the handler must not wait.
// The frame is in the queue on return, so the `end` of the op cannot pass it.
//
// The value of `no_wait` and the place in the queue come from one lock. So no `true` can follow a
// `false` on the wire after the permission is gone: the engine takes a `false` to mean that no
// unwaited `start` is on its way.
func (c *client) queueStart(f *frame, probe bool) (unwaited bool) {
	on := c.live.Load()
	if c.mode != Record || on == nil {
		c.push(f) // replay always waits, and has no field
		return false
	}
	on.mu.Lock()
	defer on.mu.Unlock()
	if on.dead || on.permission == none {
		c.push(f)
		return false
	}
	value := on.permission == allowed
	f.line, f.on = withNoWait(f.line, value), on
	unwaited = value && !probe && time.Since(on.allowedAt) <= lease
	if unwaited {
		f.reply, f.connectUntil = nil, time.Time{}
		on.pending[f.id] = waiter{start: true}
		on.unwaited = append(on.unwaited, expected{id: f.id, deadline: time.Now().Add(c.wait())})
	}
	c.push(f)
	return unwaited
}

// withNoWait adds the field to an encoded frame, which is an object and a newline.
func withNoWait(line []byte, value bool) []byte {
	line = append(line[:len(line)-len("}\n")], `,"no_wait":`...)
	line = strconv.AppendBool(line, value)
	return append(line, "}\n"...)
}
