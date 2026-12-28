package reproit

import (
	"context"
	"encoding/json"
	"io"
	"math"
	"math/big"
	"net/http"
	"os"
	"reflect"
	"strings"
	"sync"
	"testing"
	"time"
)

type throwingSerializer struct{}

func (throwingSerializer) MarshalJSON() ([]byte, error) { panic("write") }

type throwingGetter struct{}

func (throwingGetter) MarshalText() ([]byte, error) { panic("get") }

type cycle struct{ Self *cycle }

type user struct{ Name string }

type rawJSON string

func (r rawJSON) MarshalJSON() ([]byte, error) { return []byte(r), nil }

// Each builder gives a fresh value of one case of sdk/hostile_values.json.
var shared = map[string]func() any{
	"big_integer":         func() any { return new(big.Int).Exp(big.NewInt(10), big.NewInt(40), nil) },
	"cycle":               func() any { c := &cycle{}; c.Self = c; return c },
	"custom_object":       func() any { return user{"u1"} },
	"throwing_serializer": func() any { return throwingSerializer{} },
	"throwing_getter":     func() any { return throwingGetter{} },
	"date":                func() any { return time.Now() },
	"not_a_number":        func() any { return math.NaN() },
	"bytes":               func() any { return []byte{0, 255} },
	"function":            func() any { return func() {} },
	"deep_nesting": func() any {
		var deep any = 1
		for range 100_000 {
			deep = []any{deep}
		}
		return deep
	},
	"lone_surrogate": func() any { return "a\xed\xa0\x80b" },
	"pending_async":  func() any { return make(chan int) },
}

// Values that only Go has, and that must not be recorded.
var local = map[string]func() any{
	"infinity":     func() any { return []float64{math.Inf(1)} },
	"self_slice":   func() any { s := []any{nil}; s[0] = s; return s },
	"self_map":     func() any { m := map[string]any{}; m["m"] = m; return m },
	"self_pointer": func() any { var p any; p = &p; return p },
	"hidden_field": func() any { return struct{ a, B int }{1, 2} },
	"dash_field": func() any {
		return struct {
			A int `json:"-"`
		}{1}
	},
	"huge_string":         func() any { return strings.Repeat("x", maxValueBytes+1) },
	"huge_slice":          func() any { return make([]int, maxNodes+1) },
	"escaped_surrogate":   func() any { return rawJSON(`"\ud800"`) },
	"number_out_of_range": func() any { return rawJSON(`1e999`) },
	"deep_marshaler": func() any {
		return rawJSON(strings.Repeat("[", 101) + strings.Repeat("]", 101))
	},
	"complex": func() any { return complex(1, 2) },
}

func comparable_(v any) bool {
	return reflect.TypeOf(v).Comparable() && !(reflect.TypeOf(v).Kind() == reflect.Float64)
}

// hooks runs one value through both hooks and tells whether the app got it back unchanged.
func hooks(ctx context.Context, value any) bool {
	claims, err := VerifyAuth(ctx, "t", func(string) (any, error) { return value, nil })
	read := RecordValue(ctx, "v", func() any { return value })
	CaptureNow(ctx, "x")
	if err != nil || reflect.TypeOf(claims) != reflect.TypeOf(value) {
		return false
	}
	if comparable_(value) {
		return claims == value && read == value
	}
	return reflect.TypeOf(read) == reflect.TypeOf(value)
}

func TestHostileValuesReachTheAppUnchanged(t *testing.T) {
	data, err := os.ReadFile("../hostile_values.json")
	if err != nil {
		t.Fatal(err)
	}
	var table struct {
		Cases []struct{ Name, Recorded string }
	}
	if err := json.Unmarshal(data, &table); err != nil {
		t.Fatal(err)
	}
	if len(table.Cases) != len(shared) {
		t.Fatal("every shared case needs a builder", len(table.Cases), len(shared))
	}
	cases := table.Cases
	for name := range local {
		cases = append(cases, struct{ Name, Recorded string }{name, "null"})
	}
	for _, c := range cases {
		t.Run(c.Name, func(t *testing.T) {
			build := shared[c.Name]
			if build == nil {
				build = local[c.Name]
			}
			e := startEngine(t, Record, func(e *fakeEngine) { e.capture = true })
			s := serve(t, func(w http.ResponseWriter, r *http.Request) {
				if !hooks(r.Context(), build()) {
					w.WriteHeader(418)
				}
				_, _ = io.WriteString(w, "same")
			})
			for i := range 2 {
				if status, body := send(t, s, "GET", "/", ""); status != 200 || body != "same" {
					t.Fatal(status, body)
				}
				end := e.ends(t, i+1)[i]
				auth, value := at(end, "ticks", "auth", 0), at(end, "ticks", "values", "v", 0)
				if c.Recorded == "null" && (auth != nil || at(value, unrecordedKey) == nil) {
					t.Fatal("recorded", auth, value)
				}
			}
			// A bad value never costs the connection.
			if len(e.of("hello")) != 1 {
				t.Fatal("reconnected")
			}
		})
	}
}

func TestHostileJobPayloadsAndResults(t *testing.T) {
	e := startEngine(t, Record, func(e *fakeEngine) { e.capture = true })
	i := 0
	for name, build := range shared {
		job := NewJob(name, func(_ context.Context, p any, _ JobMeta) (any, error) {
			return p, nil
		})
		value := build()
		got, err := job.Run(t.Context(), value, nil)
		if err != nil || reflect.TypeOf(got) != reflect.TypeOf(value) {
			t.Fatal(name, got, err)
		}
		e.ends(t, i+1)
		i++
	}
	if len(e.of("skip")) == 0 || len(e.of("start")) == 0 {
		t.Fatal("some payloads are recorded, some are not")
	}
}

func TestRecordValueKeepsOrderAndRefusesBadNames(t *testing.T) {
	e := startEngine(t, Record)
	s := serve(t, func(_ http.ResponseWriter, r *http.Request) {
		for _, name := range []string{"", "a\nb", "reproit:clock", strings.Repeat("n", 257)} {
			RecordValue(r.Context(), name, func() int { return 1 })
		}
		RecordValue(r.Context(), "n", func() any { return math.NaN() })
		RecordValue(r.Context(), "n", func() any { return 2 })
	})
	send(t, s, "GET", "/", "")
	values := at(e.end(t), "ticks", "values").(obj)
	if len(values) != 1 || at(values, "n", 1) != 2.0 {
		t.Fatal(values)
	}
}

// The run of `go test -race` checks that the hooks of one op are safe on many goroutines.
func TestConcurrentOpsAndHooks(t *testing.T) {
	e := startEngine(t, Record, func(e *fakeEngine) { e.capture = true })
	s := serve(t, func(w http.ResponseWriter, r *http.Request) {
		ctx := r.Context()
		var wg sync.WaitGroup
		for range 8 {
			wg.Add(1)
			go func() {
				defer wg.Done()
				Now(ctx)
				Float64(ctx)
				NewUUID(ctx)
				Env(ctx, "HOME")
				RecordValue(ctx, "n", func() int { return 1 })
				Assert(ctx, false, "no")
				SetError(ctx, errBoom)
				_ = TagSQL(ctx, "SELECT 1")
			}()
		}
		wg.Wait()
		_, _ = io.WriteString(w, CurrentOp(ctx))
	})
	var wg sync.WaitGroup
	for range 40 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			send(t, s, "POST", "/", "body")
		}()
	}
	wg.Wait()
	ops := map[any]bool{}
	for _, end := range e.ends(t, 40) {
		ops[end["op"]] = true
		if at(end, "outcome", "response", "body", "text") != end["op"] ||
			len(at(end, "ticks", "rand").([]any)) != 8 {
			t.Fatal(end)
		}
	}
	if len(ops) != 40 || len(e.of("hello")) != 1 {
		t.Fatal(len(ops))
	}
}
