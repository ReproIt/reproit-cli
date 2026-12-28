package reproit

import (
	"bufio"
	"io"
	"net"
	"net/http"
	"strconv"
)

// recorder passes a response on as the handler writes it and copies it for the engine. The wrap
// function adds exactly the optional interfaces that the writer of the server has.
type recorder struct {
	http.ResponseWriter
	capture, head     bool
	status            int
	headers           http.Header
	body              []byte
	over              bool
	written           int64
	flushed, hijacked bool
	onHijack          func()
}

func (w *recorder) started(status int) {
	if w.status != 0 {
		return
	}
	w.status = status
	if w.capture {
		w.headers = w.Header().Clone()
	}
}

func (w *recorder) WriteHeader(status int) {
	w.ResponseWriter.WriteHeader(status) // panics on an invalid code, as without the SDK
	if status >= 200 || status == http.StatusSwitchingProtocols {
		w.started(status)
	}
}

func (w *recorder) Write(p []byte) (int, error) {
	n, err := w.ResponseWriter.Write(p)
	w.started(http.StatusOK)
	w.add(p[:max(0, min(n, len(p)))])
	return n, err
}

// WriteString keeps the fast path of the server writer.
func (w *recorder) WriteString(s string) (int, error) {
	n, err := io.WriteString(w.ResponseWriter, s)
	w.started(http.StatusOK)
	if w.capture {
		w.add([]byte(s[:max(0, min(n, len(s)))]))
	} else {
		w.written += int64(max(n, 0))
	}
	return n, err
}

// add copies bytes. Past the limit it drops the copy, so the engine never gets a cut body.
func (w *recorder) add(p []byte) {
	w.written += int64(len(p))
	if !w.capture || w.over || w.head {
		return
	}
	if len(w.body)+len(p) > maxBody {
		w.over, w.body = true, nil
		return
	}
	w.body = append(w.body, p...)
}

// Unwrap lets http.ResponseController reach the writer of the server.
func (w *recorder) Unwrap() http.ResponseWriter { return w.ResponseWriter }

// CloseNotify keeps the deprecated interface that some frameworks assert without a check.
func (w *recorder) CloseNotify() <-chan bool {
	//lint:ignore SA1019 Frameworks still assert it.
	if n, ok := w.ResponseWriter.(http.CloseNotifier); ok {
		return n.CloseNotify()
	}
	return nil
}

// whole reports that the client could read all of the response before the handler returned.
func (w *recorder) whole() bool {
	if w.hijacked {
		return true
	}
	if !w.flushed {
		return false
	}
	if w.head || w.status == http.StatusNoContent || w.status == http.StatusNotModified {
		return true
	}
	length, err := strconv.ParseInt(w.Header().Get("Content-Length"), 10, 64)
	return err == nil && w.written >= length
}

// response is the `response` of the `end` frame, or nil when the body went over the limit.
func (w *recorder) response() map[string]any {
	if !w.capture || w.over {
		return nil
	}
	status, headers := w.status, w.headers
	if status == 0 {
		status, headers = http.StatusOK, w.Header()
	}
	return map[string]any{"status": status, "headers": pairs(headers), "body": bodyJSON(w.body)}
}

func (w *recorder) flushError() error {
	w.started(http.StatusOK)
	w.flushed = true
	return http.NewResponseController(w.ResponseWriter).Flush()
}

func (w *recorder) hijack() (net.Conn, *bufio.ReadWriter, error) {
	c, rw, err := http.NewResponseController(w.ResponseWriter).Hijack()
	if err == nil {
		w.hijacked = true
		w.onHijack()
	}
	return c, rw, err
}

func (w *recorder) readFrom(src io.Reader) (int64, error) {
	rf := w.ResponseWriter.(io.ReaderFrom)
	w.started(http.StatusOK)
	if !w.capture {
		n, err := rf.ReadFrom(src)
		w.written += n
		return n, err
	}
	return rf.ReadFrom(io.TeeReader(src, teeSink{w}))
}

type teeSink struct{ w *recorder }

func (s teeSink) Write(p []byte) (int, error) { s.w.add(p); return len(p), nil }

type (
	flusher struct{ w *recorder }
	hijack  struct{ w *recorder }
	reader  struct{ w *recorder }
)

// Flush has no error result. FlushError gives it to http.ResponseController.
func (f flusher) Flush()            { _ = f.w.flushError() }
func (f flusher) FlushError() error { return f.w.flushError() }

func (h hijack) Hijack() (net.Conn, *bufio.ReadWriter, error) { return h.w.hijack() }

func (r reader) ReadFrom(src io.Reader) (int64, error) { return r.w.readFrom(src) }

// wrap returns w with exactly the optional interfaces of the writer under it.
func wrap(w *recorder) http.ResponseWriter {
	_, f := w.ResponseWriter.(http.Flusher)
	_, h := w.ResponseWriter.(http.Hijacker)
	_, r := w.ResponseWriter.(io.ReaderFrom)
	p, push := w.ResponseWriter.(http.Pusher)
	fl, hj, rf := flusher{w}, hijack{w}, reader{w}
	switch {
	case push && f && !h && !r: // HTTP/2
		return struct {
			*recorder
			flusher
			http.Pusher
		}{w, fl, p}
	case f && h && r: // HTTP/1.1
		return struct {
			*recorder
			flusher
			hijack
			reader
		}{w, fl, hj, rf}
	case f && h:
		return struct {
			*recorder
			flusher
			hijack
		}{w, fl, hj}
	case f && r:
		return struct {
			*recorder
			flusher
			reader
		}{w, fl, rf}
	case h && r:
		return struct {
			*recorder
			hijack
			reader
		}{w, hj, rf}
	case f:
		return struct {
			*recorder
			flusher
		}{w, fl}
	case h:
		return struct {
			*recorder
			hijack
		}{w, hj}
	case r:
		return struct {
			*recorder
			reader
		}{w, rf}
	}
	return w
}
