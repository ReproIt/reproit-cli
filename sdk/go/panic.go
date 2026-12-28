package reproit

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"os"
	"path"
	"path/filepath"
	"reflect"
	"runtime"
	"runtime/debug"
	"strings"
	"sync"
)

const (
	maxMessageBytes = 8 * 1024
)

// sdkDir is where the sources of this package are, as the runtime names them.
var sdkDir = sync.OnceValue(func() string {
	_, file, _, _ := runtime.Caller(0)
	return path.Dir(filepath.ToSlash(file))
})

func ownFrame(file string) bool {
	return path.Dir(filepath.ToSlash(file)) == sdkDir() && !strings.HasSuffix(file, "_test.go")
}

var workDir = sync.OnceValue(func() string {
	dir, err := os.Getwd()
	if err != nil {
		return ""
	}
	return filepath.ToSlash(dir)
})

var mainModule = sync.OnceValue(func() string {
	if info, ok := debug.ReadBuildInfo(); ok {
		return info.Main.Path
	}
	return ""
})

// appPath is the frame path of a source file of the app, or "" for the Go runtime, a dependency,
// or a file outside the working directory.
func appPath(file string) string {
	file = filepath.ToSlash(file)
	if strings.Contains(file, "/pkg/mod/") || strings.Contains(file, "/vendor/") ||
		strings.Contains(file, "@") {
		return ""
	}
	if dir := workDir(); dir != "" && strings.HasPrefix(file, dir+"/") {
		return file[len(dir)+1:]
	}
	// A build with -trimpath names a file by its module path.
	if m := mainModule(); m != "" && strings.HasPrefix(file, m+"/") {
		return file[len(m)+1:]
	}
	return ""
}

// appFrame is the first frame of the app on the current stack as path:line, or nil.
func appFrame() *string {
	pcs := make([]uintptr, 64)
	frames := runtime.CallersFrames(pcs[:runtime.Callers(2, pcs)])
	for {
		f, more := frames.Next()
		if !ownFrame(f.File) && !strings.HasPrefix(f.Function, "runtime.") {
			if path := appPath(f.File); path != "" {
				at := fmt.Sprintf("%s:%d", path, f.Line)
				return &at
			}
		}
		if !more {
			return nil
		}
	}
}

func cutBytes(s string, n int) string {
	if len(s) <= n {
		return s
	}
	for n > 0 && s[n]&0xC0 == 0x80 {
		n--
	}
	return s[:n]
}

// errorText runs Error of the app, which must not replace the error that it describes.
func errorText(err error) (text string) {
	defer func() {
		if recover() != nil {
			text = "the message of the error is not readable"
		}
	}()
	return cutBytes(err.Error(), maxMessageBytes)
}

// panicIdentity names a panic value. Its message is never made by walking a value of the app,
// because a map or a slice that holds itself would overflow the stack in fmt.
func panicIdentity(v any) failure {
	f := failure{Kind: "panic", Frame: appFrame()}
	switch value := v.(type) {
	case error:
		f.Kind, f.Message = fmt.Sprintf("%T", value), errorText(value)
		if errors.Is(value, http.ErrAbortHandler) {
			f.Kind = "http.ErrAbortHandler"
		}
	case string:
		f.Message = cutBytes(value, maxMessageBytes)
	default:
		switch rv := reflect.ValueOf(v); rv.Kind() {
		case reflect.Bool, reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32,
			reflect.Int64, reflect.Uint, reflect.Uint8, reflect.Uint16, reflect.Uint32,
			reflect.Uint64, reflect.Float32, reflect.Float64, reflect.String:
			f.Message = cutBytes(fmt.Sprint(v), maxMessageBytes)
		default:
			f.Message = fmt.Sprintf("a panic with a %T", v)
		}
	}
	return f
}

// SetError records err as the error of the operation, for a handler that answers 5xx without a
// panic. A response under 500 makes no capture from it. The first error wins.
func SetError(ctx context.Context, err error) {
	o := opFrom(ctx)
	if o == nil || err == nil {
		return
	}
	o.fail(failure{Kind: fmt.Sprintf("%T", err), Message: errorText(err), Frame: appFrame()})
}

// ObservePanic records a panic and panics again with the same value. Defer it inside a recovery
// middleware that sits inside Middleware, such as the one of gin:
//
//	defer reproit.ObservePanic(c.Request.Context())
func ObservePanic(ctx context.Context) {
	v := recover()
	if v == nil {
		return
	}
	if o := opFrom(ctx); o != nil {
		o.fail(panicIdentity(v))
	}
	panic(v)
}
