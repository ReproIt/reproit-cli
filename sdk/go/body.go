package reproit

import (
	"io"
	"time"
)

// maxBody is the capture limit. A larger body runs as an op with no capture.
const maxBody = 4 * 1024 * 1024

// patience is how long the handler waits for the body that `start` needs. The engine must know the
// op before its first call, so `start` cannot wait for a body that the client sends only after an
// answer.
type patience struct {
	idle  time.Duration // with no new bytes
	total time.Duration // in all, for a client that sends a little all the time
}

var (
	recordPatience = patience{idle: 250 * time.Millisecond, total: 2 * time.Second}
	// Replay needs the whole request. Its engine has a time limit of its own.
	replayPatience = patience{idle: time.Hour, total: time.Hour}
)

type chunk struct {
	data     []byte
	err      error
	panicked any
}

// resumed gives the handler the bytes that were read ahead, then the rest of the body.
type resumed struct {
	ahead []byte
	err   error      // the end or failure that followed ahead
	next  chan chunk // the read that was still running when the SDK gave up
	rest  io.ReadCloser
}

func (b *resumed) Read(p []byte) (int, error) {
	for {
		if len(b.ahead) > 0 {
			n := copy(p, b.ahead)
			b.ahead = b.ahead[n:]
			return n, nil
		}
		if b.err != nil {
			return 0, b.err
		}
		if b.next == nil {
			return b.rest.Read(p)
		}
		c := <-b.next
		b.next = nil
		if c.panicked != nil {
			panic(c.panicked)
		}
		b.ahead, b.err = c.data, c.err
	}
}

func (b *resumed) Close() error { return b.rest.Close() }

// readOne runs one Read on its own goroutine, because a Read has no deadline. A panic of a body
// reader of the app must not end the process there, so the handler gets it.
func readOne(r io.Reader, out chan<- chunk) {
	var c chunk
	defer func() {
		if v := recover(); v != nil {
			c = chunk{panicked: v}
		}
		out <- c
	}()
	buf := make([]byte, 32*1024)
	n, err := r.Read(buf)
	c = chunk{data: buf[:n], err: err}
}

// readAhead reads body to its end and at most one chunk past maxBody. It returns the body for the
// handler, and the captured bytes or the reason of the `skip` frame.
func readAhead(body io.ReadCloser, length int64, wait patience) (io.ReadCloser, []byte, string) {
	// An unread body stays unread, so the handler or a route limit can refuse it at no cost.
	if length > maxBody {
		return body, nil, tooLarge
	}
	var (
		data     []byte
		end      = time.Now().Add(wait.total)
		timer    = time.NewTimer(wait.idle)
		reads    = make(chan chunk, 1)
		out      = &resumed{rest: body}
		reason   string
		panicked any
	)
	defer timer.Stop()
	for reason == "" && out.err == nil && panicked == nil {
		left := time.Until(end)
		if left <= 0 {
			reason = unreadable
			break
		}
		timer.Reset(min(left, wait.idle))
		go readOne(body, reads)
		select {
		case c := <-reads:
			panicked = c.panicked
			data = append(data, c.data...)
			if c.err != nil {
				out.err = c.err
				if c.err != io.EOF {
					reason = unreadable
				}
			}
			if len(data) > maxBody {
				reason = tooLarge
			}
		case <-timer.C:
			out.next, reason = reads, unreadable
		}
	}
	out.ahead = data
	if panicked != nil {
		reads <- chunk{panicked: panicked}
		out.next, reason = reads, unreadable
	}
	if reason != "" {
		return out, nil, reason
	}
	return out, data, ""
}
