package reproit

import (
	"sync"
	"time"
)

// cooldown is how long requests and jobs run without Repro It after the engine missed one
// deadline.
const cooldown = 30 * time.Second

type breakerState int

const (
	closed breakerState = iota
	// open: no op waits for the engine until `until`. The first op after it is the probe.
	open
	// probing: the probe waits for the engine. All other ops run without it.
	probing
)

// breaker is the circuit breaker for an engine that accepts frames and does not answer them.
type breaker struct {
	mu    sync.Mutex
	state breakerState
	until time.Time
	now   func() time.Time
	wait  time.Duration
}

func newBreaker() *breaker { return &breaker{now: time.Now, wait: cooldown} }

// permit is the right of one op to wait for the engine.
type permit struct {
	b     *breaker
	probe bool
}

// admit returns false when the op must run without Repro It.
func (b *breaker) admit() (permit, bool) {
	b.mu.Lock()
	defer b.mu.Unlock()
	switch {
	case b.state == closed:
		return permit{b: b}, true
	case b.state == open && !b.now().Before(b.until):
		b.state = probing
		return permit{b: b, probe: true}, true
	}
	return permit{}, false
}

func (b *breaker) isClosed() bool {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.state == closed
}

// trip opens the breaker after a missed deadline outside the start of an op.
func (b *breaker) trip() { permit{b: b}.settle(true) }

// settle reports whether the engine missed the deadline. A refused connection is not hung: it
// costs nothing, so the next op can try again.
func (p permit) settle(hung bool) {
	p.b.mu.Lock()
	defer p.b.mu.Unlock()
	// Only the probe changes a breaker that is open, so that ops that still wait from before
	// cannot make the cooldown longer.
	if !p.probe && p.b.state != closed {
		return
	}
	if hung {
		p.b.state, p.b.until = open, p.b.now().Add(p.b.wait)
	} else {
		p.b.state = closed
	}
}

// release gives the permit back unused, so the next op is the probe.
func (p permit) release() {
	if !p.probe {
		return
	}
	p.b.mu.Lock()
	defer p.b.mu.Unlock()
	p.b.state, p.b.until = open, p.b.now()
}
