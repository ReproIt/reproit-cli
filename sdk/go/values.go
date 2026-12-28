package reproit

import (
	"context"
	"crypto/rand"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"reflect"
	"time"
	"unicode"
	"unicode/utf8"
)

// Now is time.Now, recorded and replayed inside an operation. It has microsecond precision and no
// monotonic clock reading, so a recorded and a replayed value are equal. Do not use it to measure
// durations.
func Now(ctx context.Context) time.Time {
	o := opFrom(ctx)
	if o == nil {
		return time.Now()
	}
	ms := o.clock(func() float64 { return float64(time.Now().UnixMicro()) / 1000 })
	const limit = 1 << 52
	return time.UnixMicro(int64(min(max(ms*1000, 0), limit) + 0.5))
}

func realFloat() float64 {
	var b [8]byte
	_, _ = rand.Read(b[:])
	return unitFloat(binary.LittleEndian.Uint64(b[:]))
}

// Float64 is a random number in [0, 1), recorded and replayed inside an operation. It comes from
// the OS random source. It is not for keys or tokens: a capture holds it.
func Float64(ctx context.Context) float64 {
	if o := opFrom(ctx); o != nil {
		return o.random(realFloat)
	}
	return realFloat()
}

func formatUUID(b [16]byte) string {
	b[6] = b[6]&0x0f | 0x40
	b[8] = b[8]&0x3f | 0x80
	h := hex.EncodeToString(b[:])
	return h[:8] + "-" + h[8:12] + "-" + h[12:16] + "-" + h[16:20] + "-" + h[20:]
}

func realUUID() string {
	var b [16]byte
	_, _ = rand.Read(b[:])
	return formatUUID(b)
}

// NewUUID is a random UUID v4, recorded and replayed inside an operation.
func NewUUID(ctx context.Context) string {
	if o := opFrom(ctx); o != nil {
		return o.uuid(realUUID)
	}
	return realUUID()
}

// Env is os.LookupEnv, recorded and replayed inside an operation. Do not read a secret through it.
func Env(ctx context.Context, name string) (string, bool) {
	if o := opFrom(ctx); o != nil {
		return o.env(name)
	}
	return os.LookupEnv(name)
}

// ErrAuthReplay means that the recorded auth check failed, or that replay has no recorded claims.
var ErrAuthReplay = errors.New("reproit: the recorded auth verification failed")

// VerifyAuth runs verify and records the claims, never the token. Replay never calls verify, so an
// expired token replays. Replay returns ErrAuthReplay when the recorded check failed, when no
// recorded claims are left, or when the claims do not fit T.
func VerifyAuth[T any](
	ctx context.Context, token string, verify func(string) (T, error),
) (T, error) {
	o := opFrom(ctx)
	if o == nil {
		return verify(token)
	}
	if claims, replaying := o.replayAuth(); replaying {
		var out T
		if claims == nil || string(claims) == "null" || !decode(claims, &out) {
			var zero T
			return zero, ErrAuthReplay
		}
		return out, nil
	}
	result, err := verify(token)
	// A null record makes replay fail closed.
	claims := json.RawMessage("null")
	if err == nil {
		if copied, why := snapshot(result); why == nil {
			claims = copied
		} else {
			warn("the auth claims", why)
		}
	}
	o.addAuth(claims)
	return result, err
}

// maxNameBytes is the longest name of a recorded value. The engine refuses a longer one.
const maxNameBytes = 256

func validName(name string) bool {
	if name == "" || len(name) > maxNameBytes || !utf8.ValidString(name) {
		return false
	}
	for _, r := range name {
		if unicode.IsControl(r) {
			return false
		}
	}
	return true
}

// decode reads recorded JSON into out. It is false when the value does not fit the type.
func decode(data json.RawMessage, out any) (ok bool) {
	// An UnmarshalJSON of the app can panic.
	defer func() {
		if recover() != nil {
			ok = false
		}
	}()
	if string(data) == "null" {
		switch reflect.TypeOf(out).Elem().Kind() {
		case reflect.Pointer, reflect.Interface, reflect.Slice, reflect.Map:
		default:
			return false
		}
	}
	return json.Unmarshal(data, out) == nil
}

// RecordValue records what f reads from in-memory state, such as a cache or a feature-flag map,
// so that a replay in a fresh process gets the same value. Record calls f and keeps a JSON copy of
// its result. Replay returns the next value recorded under name and does not call f. With no value
// left, or one that does not fit T, it calls f, so that a fix that adds a read still runs. Outside
// an operation it only calls f. A name that is empty, over 256 bytes, holds a control character, or
// starts with "reproit:" is never recorded.
//
// The app always gets the value of f unchanged. A value with no exact JSON form is not recorded,
// and replay then calls f and cannot report a fix.
//
// The copy is made on the calling goroutine before RecordValue returns. When f returns a map or a
// slice that another goroutine can write, f must return a clone that it makes under its lock. A
// concurrent map read and write ends a Go process, and no recover can catch it.
func RecordValue[T any](ctx context.Context, name string, f func() T) T {
	o := opFrom(ctx)
	if o == nil || !validName(name) || isReserved(name) {
		return f()
	}
	if o.mode == Replay {
		next, ok := o.nextValue(name)
		if !ok {
			return f()
		}
		if why, marked := unrecordedMarker(next); marked {
			text := fmt.Sprintf("the value %q was not recorded, because %s. Replay read it "+
				"live, so this replay cannot show a fix. Give it with --value", name, why)
			fmt.Fprintf(os.Stderr, "reproit: %s.\n", text)
			o.mu.Lock()
			if o.unrecorded == "" {
				o.unrecorded = text
			}
			o.mu.Unlock()
			return f()
		}
		var out T
		if decode(next, &out) {
			return out
		}
		return f()
	}
	value := f()
	// The marker keeps the later reads of this name in order.
	copied, why := snapshot(value)
	if why != nil {
		warn(fmt.Sprintf("the value %q", name), why)
		copied = marker(why)
	}
	o.addValue(name, copied)
	return value
}

func isReserved(name string) bool {
	return len(name) >= 8 && name[:8] == "reproit:"
}

// CaptureNow marks the operation for a capture with reason, also when it succeeds. The first
// reason wins, cut to 1000 characters. Outside an operation it does nothing.
func CaptureNow(ctx context.Context, reason string) {
	o := opFrom(ctx)
	if o == nil {
		return
	}
	cut := cutRunes(reason, 1000)
	o.mu.Lock()
	defer o.mu.Unlock()
	if o.reason == nil {
		o.reason = &cut
	}
}

func cutRunes(s string, n int) string {
	count := 0
	for i := range s {
		if count == n {
			return s[:i]
		}
		count++
	}
	return s
}

// Assert is a production-safe assertion: a false condition calls CaptureNow with reason. It never
// panics.
func Assert(ctx context.Context, condition bool, reason string) {
	if !condition {
		CaptureNow(ctx, reason)
	}
}

// Unreachable marks a code path that must not run: it calls CaptureNow with reason.
func Unreachable(ctx context.Context, reason string) { CaptureNow(ctx, reason) }
