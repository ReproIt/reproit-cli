package reproit

import (
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/ReproIt/reproit-cli/sdk/go/internal/fakeengine"
)

func TestMain(m *testing.M) {
	// The list is read once, so it is set before the first test.
	os.Setenv("REPROIT_INTERNAL_HOSTS", "orders.internal, pay:8001,[::1]:9000")
	os.Exit(m.Run())
}

type obj = fakeengine.Frame

var at = fakeengine.At

// startEngine starts an engine and points the SDK at it.
func startEngine(t *testing.T, mode Mode, set ...func(*fakeengine.Engine)) *fakeengine.Engine {
	t.Helper()
	all := append([]func(*fakeengine.Engine){
		func(e *fakeengine.Engine) { e.Replay = mode == Replay },
	}, set...)
	e := fakeengine.Start(t, all...)
	Configure(e.Addr(), mode)
	t.Cleanup(func() { Configure("", Record) })
	return e
}

func capture(e *fakeengine.Engine) { e.Capture = true }

func serve(t *testing.T, h http.HandlerFunc) *httptest.Server {
	t.Helper()
	s := httptest.NewUnstartedServer(Middleware(h))
	s.Config.ErrorLog = discardLog()
	s.Start()
	t.Cleanup(s.Close)
	return s
}

// send does one request and returns the status and the body.
func send(
	t *testing.T, s *httptest.Server, method, path, body string, headers ...string,
) (int, string) {
	t.Helper()
	req, err := http.NewRequest(method, s.URL+path, strings.NewReader(body))
	if err != nil {
		t.Fatal(err)
	}
	for i := 0; i+1 < len(headers); i += 2 {
		req.Header.Set(headers[i], headers[i+1])
	}
	client := &http.Client{Timeout: 10 * time.Second}
	res, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	defer res.Body.Close()
	out, err := io.ReadAll(res.Body)
	if err != nil {
		t.Fatal(err)
	}
	return res.StatusCode, string(out)
}
