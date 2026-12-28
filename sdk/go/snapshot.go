package reproit

import (
	"bytes"
	"encoding"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"reflect"
	"strconv"
	"sync"
	"time"
)

const (
	// maxValueDepth is the most nested arrays and objects of one recorded value. The engine reads
	// at most 127 levels, and the frame and the capture add 4.
	maxValueDepth = 100
	// maxPayloadDepth is the limit of a job payload, which travels as a string.
	maxPayloadDepth = 127
	maxResultDepth  = 1000
	maxValueBytes   = 4 * 1024 * 1024
	// The pre-walk stops here, so that a huge value costs a bounded time.
	maxNodes = 1 << 20
	maxHops  = 10_000

	unrecordedKey = "reproit_unrecorded"
)

var (
	errPanicked = errors.New("its MarshalJSON panicked")
	errNotJSON  = errors.New("it has no exact JSON form")
	errHidden   = errors.New("it has fields that JSON drops")
	errTooLarge = errors.New("it is over the value limit")
)

type errTooDeep int

func (e errTooDeep) Error() string {
	return fmt.Sprintf("it is nested deeper than %d levels", int(e))
}

var (
	jsonMarshaler = reflect.TypeFor[json.Marshaler]()
	textMarshaler = reflect.TypeFor[encoding.TextMarshaler]()
)

// walker refuses a value before encoding/json sees it: one that is too deep or too large, which
// could end the process, or one whose JSON would lose data, which replay would give back wrong.
type walker struct {
	nodes, size, depth, hops, maxDepth int
}

func (w *walker) walk(v reflect.Value) error {
	if !v.IsValid() {
		return nil
	}
	if w.nodes++; w.nodes > maxNodes {
		return errTooLarge
	}
	t := v.Type()
	if t.Implements(jsonMarshaler) || t.Implements(textMarshaler) {
		return nil // opaque: its output is checked
	}
	if v.CanAddr() {
		p := reflect.PointerTo(t)
		if p.Implements(jsonMarshaler) || p.Implements(textMarshaler) {
			return nil
		}
	}
	switch v.Kind() {
	case reflect.String:
		if w.size += v.Len(); w.size > maxValueBytes {
			return errTooLarge
		}
	case reflect.Pointer, reflect.Interface:
		if v.IsNil() {
			return nil
		}
		if w.hops++; w.hops > maxHops {
			return errTooDeep(w.maxDepth)
		}
		defer func() { w.hops-- }()
		return w.walk(v.Elem())
	case reflect.Struct, reflect.Map, reflect.Slice, reflect.Array:
		return w.walkChildren(v)
	case reflect.Chan, reflect.Func, reflect.UnsafePointer, reflect.Complex64, reflect.Complex128:
		return errNotJSON
	}
	return nil
}

func (w *walker) walkChildren(v reflect.Value) error {
	if (v.Kind() == reflect.Slice || v.Kind() == reflect.Array) &&
		v.Type().Elem().Kind() == reflect.Uint8 {
		if w.size += v.Len(); w.size > maxValueBytes {
			return errTooLarge
		}
		return nil
	}
	if w.depth++; w.depth > w.maxDepth {
		return errTooDeep(w.maxDepth)
	}
	defer func() { w.depth-- }()
	switch v.Kind() {
	case reflect.Struct:
		t := v.Type()
		for i := 0; i < t.NumField(); i++ {
			f := t.Field(i)
			dropped := f.Tag.Get("json") == "-" || (!f.IsExported() && !f.Anonymous)
			if dropped {
				if !v.Field(i).IsZero() {
					return errHidden
				}
				continue
			}
			if err := w.walk(v.Field(i)); err != nil {
				return err
			}
		}
	case reflect.Map:
		for it := v.MapRange(); it.Next(); {
			if it.Key().Kind() == reflect.String {
				w.size += it.Key().Len()
			}
			if err := w.walk(it.Value()); err != nil {
				return err
			}
		}
	default:
		for i := 0; i < v.Len(); i++ {
			if err := w.walk(v.Index(i)); err != nil {
				return err
			}
		}
	}
	return nil
}

// marshal is the JSON of a value, at most maxDepth levels deep. It runs code of the app, and a
// panic there never reaches the request.
func marshal(value any, maxDepth int) (out []byte, err error) {
	defer func() {
		if recover() != nil {
			out, err = nil, errPanicked
		}
	}()
	w := walker{maxDepth: maxDepth}
	if err := w.walk(reflect.ValueOf(value)); err != nil {
		return nil, err
	}
	var buf bytes.Buffer
	enc := json.NewEncoder(&buf)
	enc.SetEscapeHTML(false)
	if err := enc.Encode(value); err != nil {
		return nil, errNotJSON
	}
	out = bytes.TrimSuffix(buf.Bytes(), []byte("\n"))
	if len(out) > maxValueBytes {
		return nil, errTooLarge
	}
	return out, checkJSON(out, maxDepth)
}

// checkJSON refuses what the engine cannot read: a number out of the range of a float, half of a
// surrogate pair, or too many levels. A MarshalJSON of the app can write all three.
func checkJSON(data []byte, maxDepth int) error {
	depth := 0
	for i := 0; i < len(data); i++ {
		switch c := data[i]; {
		case c == '"':
			end, ok := skipString(data, i)
			if !ok {
				return errNotJSON
			}
			i = end
		case c == '[' || c == '{':
			if depth++; depth > maxDepth {
				return errTooDeep(maxDepth)
			}
		case c == ']' || c == '}':
			depth--
		case c == '-' || (c >= '0' && c <= '9'):
			end := i + 1
			for end < len(data) && bytes.IndexByte([]byte("+-.eE0123456789"), data[end]) >= 0 {
				end++
			}
			if _, err := strconv.ParseFloat(string(data[i:end]), 64); err != nil {
				return errNotJSON
			}
			i = end - 1
		}
	}
	return nil
}

// skipString returns the index of the closing quote of the string that opens at start.
func skipString(data []byte, start int) (int, bool) {
	escape := func(at int) rune {
		if at+6 > len(data) || data[at] != '\\' || data[at+1] != 'u' {
			return -1
		}
		n, err := strconv.ParseUint(string(data[at+2:at+6]), 16, 32)
		if err != nil {
			return -1
		}
		return rune(n)
	}
	for i := start + 1; i < len(data); i++ {
		switch data[i] {
		case '"':
			return i, true
		case '\\':
			r := escape(i)
			switch {
			case r >= 0xD800 && r < 0xDC00:
				if low := escape(i + 6); low < 0xDC00 || low > 0xDFFF {
					return 0, false
				}
				i += 11
			case r >= 0xDC00 && r <= 0xDFFF:
				return 0, false
			case r >= 0:
				i += 5
			default:
				i++
			}
		}
	}
	return 0, false
}

// snapshot is a JSON copy of a value that a capture can hold.
func snapshot(value any) (json.RawMessage, error) { return marshal(value, maxValueDepth) }

// marker stands for a value that was not recorded, so that a replay can tell it from null.
func marker(why error) json.RawMessage {
	out, _ := json.Marshal(map[string]string{unrecordedKey: why.Error()})
	return out
}

func unrecordedMarker(value json.RawMessage) (string, bool) {
	var fields map[string]any
	if json.Unmarshal(value, &fields) != nil || len(fields) != 1 {
		return "", false
	}
	why, ok := fields[unrecordedKey].(string)
	return why, ok
}

var warnState struct {
	sync.Mutex
	last time.Time
}

// warn says that a value is missing from captures, at most once in 10 s.
func warn(what string, why error) {
	warnState.Lock()
	defer warnState.Unlock()
	if warnState.last.IsZero() || time.Since(warnState.last) >= 10*time.Second {
		warnState.last = time.Now()
		fmt.Fprintf(os.Stderr,
			"reproit: %s is not recorded, because %s. The app keeps its value.\n",
			what, why)
	}
}
