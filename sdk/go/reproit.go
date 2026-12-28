// Package reproit is the Repro It SDK for Go. It records each inbound request or job as one
// operation, tags the calls of that operation, and replays recorded values. It does nothing when
// REPROIT_CONTROL is unset.
//
// The operation travels in the context.Context. Pass the context of the request to each call. A
// call with another context, such as context.Background, is not tagged.
package reproit

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"net/url"
	"os"
	"strings"
	"sync"
	"sync/atomic"
)

// The headers of the Repro It protocol.
const (
	OpHeader     = "x-reproit-op"
	TraceHeader  = "x-reproit-trace"
	ParentHeader = "x-reproit-parent"
)

// Mode says whether `reproit` records or replays.
type Mode int

// The two modes of the engine.
const (
	Record Mode = iota
	Replay
)

var (
	current  atomic.Pointer[client]
	fromEnv  sync.Once
	override atomic.Bool
)

// Configure connects the SDK to the control server at addr, in place of REPROIT_CONTROL and
// REPROIT_MODE. An empty addr turns the SDK off. Call it before the app serves requests.
func Configure(addr string, mode Mode) {
	override.Store(true)
	if addr == "" {
		current.Store(nil)
		return
	}
	current.Store(newClient(addr, mode))
}

// active is the control client, or nil when the SDK is off.
func active() *client {
	if !override.Load() {
		fromEnv.Do(func() {
			addr := os.Getenv("REPROIT_CONTROL")
			if addr == "" {
				return
			}
			mode := Record
			if os.Getenv("REPROIT_MODE") == "replay" {
				mode = Replay
			}
			current.CompareAndSwap(nil, newClient(addr, mode))
		})
	}
	return current.Load()
}

// Active reports whether `reproit` runs this process.
func Active() bool { return active() != nil }

type opKey struct{}

func opFrom(ctx context.Context) *op {
	if ctx == nil {
		return nil
	}
	o, _ := ctx.Value(opKey{}).(*op)
	return o
}

func withOp(ctx context.Context, o *op) context.Context {
	return context.WithValue(ctx, opKey{}, o)
}

// CurrentOp is the op ID of the operation in ctx, or "" outside an operation.
func CurrentOp(ctx context.Context) string {
	if o := opFrom(ctx); o != nil {
		return o.id
	}
	return ""
}

// AttachOp returns dst with the operation of src. Use it when work moves to a context that does
// not come from the request context.
func AttachOp(dst, src context.Context) context.Context {
	if o := opFrom(src); o != nil {
		return withOp(dst, o)
	}
	return dst
}

var internalHosts = sync.OnceValue(func() []string {
	var out []string
	for _, e := range strings.Split(os.Getenv("REPROIT_INTERNAL_HOSTS"), ",") {
		if e = strings.ToLower(strings.TrimSpace(e)); e != "" {
			out = append(out, e)
		}
	}
	return out
})

// isInternal matches a URL against REPROIT_INTERNAL_HOSTS. An entry without a port matches every
// port. A URL without a port uses 80 or 443. An IPv6 host keeps its brackets.
func isInternal(u *url.URL, hosts []string) bool {
	if u == nil || u.Host == "" {
		return false
	}
	host := strings.ToLower(u.Hostname())
	if strings.Contains(host, ":") {
		host = "[" + host + "]"
	}
	port := u.Port()
	if port == "" {
		port = "80"
		if strings.EqualFold(u.Scheme, "https") {
			port = "443"
		}
	}
	for _, e := range hosts {
		if e == host || e == host+":"+port {
			return true
		}
	}
	return false
}

// OutboundHeaders are the headers for an outbound HTTP call to u inside an operation:
// x-reproit-op always, and x-reproit-trace and x-reproit-parent only for an internal host. It is
// nil outside an operation.
func OutboundHeaders(ctx context.Context, u *url.URL) map[string]string {
	o := opFrom(ctx)
	if o == nil {
		return nil
	}
	out := map[string]string{OpHeader: o.id}
	if isInternal(u, internalHosts()) {
		out[TraceHeader] = o.trace
		out[ParentHeader] = o.id
	}
	return out
}

// validID accepts an op or trace ID from outside: 1 to 64 characters of [A-Za-z0-9_-].
func validID(id string) bool {
	if len(id) < 1 || len(id) > 64 {
		return false
	}
	for i := 0; i < len(id); i++ {
		c := id[i]
		if !('a' <= c && c <= 'z' || 'A' <= c && c <= 'Z' || '0' <= c && c <= '9' ||
			c == '_' || c == '-') {
			return false
		}
	}
	return true
}

// newID makes an op ID (8 bytes) or a trace ID (16 bytes) as lowercase hex.
func newID(bytes int) (string, bool) {
	b := make([]byte, bytes)
	if _, err := rand.Read(b); err != nil {
		return "", false
	}
	return hex.EncodeToString(b), true
}
