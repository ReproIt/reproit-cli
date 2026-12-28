package reproit

import (
	"encoding/json"
	"math"
	"os"
	"sync"
	"unicode/utf8"
)

// maxTicks is one over the engine limit, so that the engine sees the overflow.
const maxTicks = 100_001

// ticks are the values that an operation read, in read order.
type ticks struct {
	Clock  []float64                    `json:"clock,omitempty"`
	Rand   []float64                    `json:"rand,omitempty"`
	UUID   []string                     `json:"uuid,omitempty"`
	Env    map[string]*string           `json:"env,omitempty"`
	Auth   []json.RawMessage            `json:"auth,omitempty"`
	Values map[string][]json.RawMessage `json:"values,omitempty"`
}

// failure is the error identity of an `end`.
type failure struct {
	Kind    string  `json:"kind"`
	Message string  `json:"message"`
	Frame   *string `json:"frame"`
}

// op is one inbound request or job.
type op struct {
	id, trace string
	mode      Mode

	mu        sync.Mutex
	seen      ticks
	count     int
	play      *ticks // nil in record mode
	lastClock *float64
	rng       uint64
	// reason is the first captureNow reason.
	reason *string
	// failed is the error that SetError or ObservePanic recorded. The first one wins.
	failed *failure
	// unrecorded is set in replay when the app read a value that was not recorded.
	unrecorded string
}

func newOp(id, trace string, mode Mode, play *ticks) *op {
	// FNV-1a of the op ID: the fallbacks for an exhausted list repeat on every replay.
	rng := uint64(0xcbf2_9ce4_8422_2325)
	for i := 0; i < len(id); i++ {
		rng = (rng ^ uint64(id[i])) * 0x0100_0000_01b3
	}
	return &op{id: id, trace: trace, mode: mode, play: play, rng: rng}
}

// next is splitmix64 over the state of the op.
func (o *op) next() uint64 {
	o.rng += 0x9e37_79b9_7f4a_7c15
	z := o.rng
	z = (z ^ (z >> 30)) * 0xbf58_476d_1ce4_e5b9
	z = (z ^ (z >> 27)) * 0x94d0_49bb_1331_11eb
	return z ^ (z >> 31)
}

// room reports whether one more tick fits. The caller holds the lock.
func (o *op) room() bool {
	if o.count >= maxTicks {
		return false
	}
	o.count++
	return true
}

func (o *op) clock(realMs func() float64) float64 {
	o.mu.Lock()
	defer o.mu.Unlock()
	if o.play == nil {
		v := realMs()
		if o.room() {
			o.seen.Clock = append(o.seen.Clock, v)
		}
		return v
	}
	// A spent clock holds its last value. One never recorded reads the real clock.
	var v float64
	switch {
	case len(o.play.Clock) > 0:
		v, o.play.Clock = o.play.Clock[0], o.play.Clock[1:]
	case o.lastClock != nil:
		v = *o.lastClock
	default:
		v = realMs()
	}
	o.lastClock = &v
	return v
}

// unitFloat fills the mantissa of a float in [1, 2), which gives [0, 1).
func unitFloat(bits uint64) float64 {
	return math.Float64frombits(0x3ff0_0000_0000_0000|(bits>>12)) - 1
}

func (o *op) random(real func() float64) float64 {
	o.mu.Lock()
	defer o.mu.Unlock()
	if o.play == nil {
		v := real()
		if o.room() {
			o.seen.Rand = append(o.seen.Rand, v)
		}
		return v
	}
	if len(o.play.Rand) > 0 {
		v := o.play.Rand[0]
		o.play.Rand = o.play.Rand[1:]
		return v
	}
	return unitFloat(o.next())
}

func (o *op) uuid(real func() string) string {
	o.mu.Lock()
	defer o.mu.Unlock()
	if o.play == nil {
		v := real()
		if o.room() {
			o.seen.UUID = append(o.seen.UUID, v)
		}
		return v
	}
	if len(o.play.UUID) > 0 {
		v := o.play.UUID[0]
		o.play.UUID = o.play.UUID[1:]
		return v
	}
	var b [16]byte
	hi, lo := o.next(), o.next()
	for i := 0; i < 8; i++ {
		b[i], b[8+i] = byte(hi>>(56-8*i)), byte(lo>>(56-8*i))
	}
	return formatUUID(b)
}

func (o *op) env(name string) (string, bool) {
	o.mu.Lock()
	defer o.mu.Unlock()
	if o.play != nil {
		if v, ok := o.play.Env[name]; ok {
			if v == nil {
				return "", false
			}
			return *v, true
		}
		return os.LookupEnv(name)
	}
	v, ok := os.LookupEnv(name)
	// A name or value that is not UTF-8 would change in JSON, so it is not recorded.
	if !utf8.ValidString(name) || !utf8.ValidString(v) || len(v) > maxValueBytes {
		return v, ok
	}
	if _, seen := o.seen.Env[name]; !seen && !o.room() {
		return v, ok
	}
	if o.seen.Env == nil {
		o.seen.Env = map[string]*string{}
	}
	if ok {
		copied := v
		o.seen.Env[name] = &copied
	} else {
		o.seen.Env[name] = nil
	}
	return v, ok
}

// replayAuth gives the next recorded claims. The claims are nil when the check failed or the
// list is spent.
func (o *op) replayAuth() (claims json.RawMessage, replaying bool) {
	o.mu.Lock()
	defer o.mu.Unlock()
	if o.play == nil {
		return nil, false
	}
	if len(o.play.Auth) > 0 {
		claims, o.play.Auth = o.play.Auth[0], o.play.Auth[1:]
	}
	return claims, true
}

func (o *op) addAuth(claims json.RawMessage) {
	o.mu.Lock()
	defer o.mu.Unlock()
	if o.play == nil && o.room() {
		o.seen.Auth = append(o.seen.Auth, claims)
	}
}

// nextValue shifts the next recorded value of name in replay.
func (o *op) nextValue(name string) (json.RawMessage, bool) {
	o.mu.Lock()
	defer o.mu.Unlock()
	if o.play == nil || len(o.play.Values[name]) == 0 {
		return nil, false
	}
	list := o.play.Values[name]
	o.play.Values[name] = list[1:]
	return list[0], true
}

func (o *op) addValue(name string, value json.RawMessage) {
	o.mu.Lock()
	defer o.mu.Unlock()
	if o.play != nil || !o.room() {
		return
	}
	if o.seen.Values == nil {
		o.seen.Values = map[string][]json.RawMessage{}
	}
	o.seen.Values[name] = append(o.seen.Values[name], value)
}

func (o *op) fail(f failure) {
	o.mu.Lock()
	defer o.mu.Unlock()
	if o.failed == nil {
		o.failed = &f
	}
}

func (o *op) error() *failure {
	o.mu.Lock()
	defer o.mu.Unlock()
	return o.failed
}
