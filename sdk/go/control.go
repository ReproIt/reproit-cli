package reproit

import (
	"bufio"
	"bytes"
	"encoding/json"
	"net"
	"sync"
	"sync/atomic"
	"time"
)

const (
	// maxLine is the longest line that the engine reads.
	maxLine = 8 * 1024 * 1024
	// Past maxBacklog unsent bytes, large frames give way to small ones, which bounds memory
	// while the engine hangs.
	maxBacklog = 64 * 1024 * 1024
	smallLine  = 64 * 1024

	// recordWait is the longest wait for the engine in record mode.
	recordWait = 2 * time.Second
	// replayWait only ends a hung engine. Replay waits, and fails closed.
	replayWait = time.Hour
)

// The reasons of a `skip` frame.
const (
	tooLarge   = "too_large"
	unreadable = "unreadable"
)

// frame is one line that waits for its write.
type frame struct {
	id   uint64
	mu   sync.Mutex
	line []byte // nil after the writer or the caller took it
	// reply gets the answer of the engine. It is closed when there is no connection.
	reply chan reply
	// written is closed after the write, or when the frame is dropped.
	written chan struct{}
	// connectUntil is the deadline to connect. Zero for an `end`, which means nothing on a new
	// connection, because the engine ends the ops of a closed one.
	connectUntil time.Time
	// on is the only connection that takes the frame, when the frame has a `no_wait` field. A new
	// connection did not give the permission. nil is any connection.
	on    *conn
	start bool
}

func (f *frame) take() []byte {
	f.mu.Lock()
	defer f.mu.Unlock()
	line := f.line
	f.line = nil
	return line
}

type reply struct {
	T               string          `json:"t"`
	ID              uint64          `json:"id"`
	CaptureResponse bool            `json:"capture_response"`
	NoWait          bool            `json:"no_wait"`
	Ticks           *ticks          `json:"ticks"`
	Payload         *textBody       `json:"payload"`
	Metadata        [][2]string     `json:"metadata"`
	Message         json.RawMessage `json:"message"`
}

type textBody struct {
	Text string `json:"text"`
}

type conn struct {
	c       net.Conn
	mu      sync.Mutex
	pending map[uint64]waiter
	dead    bool

	permission permission
	allowedAt  time.Time // when the last reply that allowed `no_wait` came
	unwaited   []expected
}

// close fails each waiting caller.
func (c *conn) close() {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.dead {
		return
	}
	c.dead = true
	_ = c.c.Close()
	for id, w := range c.pending {
		if w.reply != nil {
			close(w.reply)
		}
		delete(c.pending, id)
	}
}

// client owns the one control connection of the process. One goroutine writes the frames in
// order, so an `end` never passes its `start`, and no caller can leave half a line on the socket.
type client struct {
	addr    string
	mode    Mode
	breaker *breaker
	nextID  atomic.Uint64
	backlog atomic.Int64

	mu      sync.Mutex
	queue   []*frame
	writing bool
	conn    *conn // only the writer goroutine uses it

	live atomic.Pointer[conn] // the last connection that got a hello
}

func newClient(addr string, mode Mode) *client {
	return &client{addr: addr, mode: mode, breaker: newBreaker()}
}

func (c *client) wait() time.Duration {
	if c.mode == Replay {
		return replayWait
	}
	return recordWait
}

// encode makes the line of a frame, or returns false when it is over a limit or does not encode.
func (c *client) encode(msg map[string]any, id uint64) ([]byte, bool) {
	msg["id"] = id
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(msg); err != nil {
		return nil, false
	}
	n := buf.Len()
	fits := n <= smallLine || (n <= maxLine && c.backlog.Load()+int64(n) <= maxBacklog)
	return buf.Bytes(), fits
}

// push queues a line. The queue needs no count limit, because only admitted ops add frames, a
// hung engine admits none, and a caller that gives up takes its line back.
func (c *client) push(f *frame) {
	c.backlog.Add(int64(len(f.line)))
	c.mu.Lock()
	defer c.mu.Unlock()
	c.queue = append(c.queue, f)
	if !c.writing {
		c.writing = true
		go c.write()
	}
}

func (c *client) write() {
	for {
		c.mu.Lock()
		if len(c.queue) == 0 {
			c.writing = false
			c.mu.Unlock()
			return
		}
		f := c.queue[0]
		c.queue[0] = nil
		c.queue = c.queue[1:]
		c.mu.Unlock()
		c.writeFrame(f)
	}
}

func (c *client) connection(until time.Time) *conn {
	if old := c.conn; old != nil {
		old.mu.Lock()
		dead := old.dead
		old.mu.Unlock()
		if !dead {
			return old
		}
		c.conn = nil
	}
	if until.IsZero() || !time.Now().Before(until) {
		return nil
	}
	tcp, err := (&net.Dialer{Deadline: until}).Dial("tcp", c.addr)
	if err != nil {
		return nil
	}
	// Go sets TCP_NODELAY by default, so a small `end` is not held back.
	nc := &conn{c: tcp, pending: map[uint64]waiter{}}
	hello, ok := c.encode(map[string]any{"t": "hello", "sdk": "go", "version": Version}, 0)
	if !ok {
		_ = tcp.Close()
		return nil
	}
	go nc.read(c.breaker)
	if _, err := tcp.Write(hello); err != nil {
		nc.close()
		return nil
	}
	c.conn = nc
	c.live.Store(nc)
	return nc
}

func (c *conn) read(missed *breaker) {
	defer c.close()
	r := bufio.NewReader(c.c)
	for {
		line, err := r.ReadBytes('\n')
		if err != nil {
			return
		}
		var got reply
		if json.Unmarshal(line, &got) != nil {
			continue
		}
		if w := c.settle(got, missed); w.reply != nil {
			w.reply <- got
		}
	}
}

func (c *client) writeFrame(f *frame) {
	drop := func() {
		if f.reply != nil {
			close(f.reply)
		}
		close(f.written)
	}
	open := c.connection(f.connectUntil)
	line := f.take()
	if line == nil { // the caller gave up
		close(f.written)
		return
	}
	defer c.backlog.Add(int64(-len(line)))
	if open == nil || (f.on != nil && open != f.on) {
		drop()
		return
	}
	if f.reply != nil {
		open.mu.Lock()
		if open.dead {
			open.mu.Unlock()
			drop()
			return
		}
		open.pending[f.id] = waiter{reply: f.reply, start: f.start}
		open.mu.Unlock()
	}
	// A write has no deadline: to give up would close the connection, and the engine takes each
	// op that is open at a close for a crash.
	if _, err := open.c.Write(line); err != nil {
		open.close()
	}
	close(f.written)
}

type outcome int

const (
	answered outcome = iota
	// gone: there is no connection.
	gone
	// hungUnsent: the engine missed the deadline and never got the frame.
	hungUnsent
	// hungSent: the engine missed the deadline, and can still read the frame later.
	hungSent
)

func newFrame(id uint64, line []byte, wantReply bool, connectUntil time.Time) *frame {
	f := &frame{id: id, line: line, written: make(chan struct{}), connectUntil: connectUntil}
	if wantReply {
		f.reply = make(chan reply, 1)
	}
	return f
}

// request queues a frame that wants a reply, and waits for it.
func (c *client) request(f *frame) (reply, outcome) {
	c.push(f)
	return c.await(f)
}

// await waits for the reply to a queued frame.
func (c *client) await(f *frame) (reply, outcome) {
	timer := time.NewTimer(c.wait())
	defer timer.Stop()
	select {
	case got, ok := <-f.reply:
		if !ok {
			return reply{}, gone
		}
		return got, answered
	case <-timer.C:
		if taken := f.take(); taken != nil {
			c.backlog.Add(int64(-len(taken)))
			return reply{}, hungUnsent
		}
		return reply{}, hungSent
	}
}

// send queues a line with no reply. The channel closes when it is written or dropped.
func (c *client) send(line []byte, id uint64) <-chan struct{} {
	f := newFrame(id, line, false, time.Time{})
	c.push(f)
	return f.written
}

// sendEnd queues an `end` and waits for its write, unless the engine hangs: then nobody waits.
func (c *client) sendEnd(line []byte, id uint64) {
	written := c.send(line, id)
	if !c.breaker.isClosed() {
		return
	}
	timer := time.NewTimer(recordWait)
	defer timer.Stop()
	select {
	case <-written:
	case <-timer.C:
		if c.mode == Record {
			c.breaker.trip()
		}
	}
}
