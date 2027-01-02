// Package e2e drives a real `reproit` binary, a real Postgres and Redis, and the apps in this
// folder: record, stop the databases, replay offline, fix, keep, and check. A missing binary or
// tool fails the run.
package e2e

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials/insecure"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/types/known/wrapperspb"
)

const overlapping = 10

func repo(t *testing.T) string {
	t.Helper()
	dir, err := filepath.Abs("../../..")
	if err != nil {
		t.Fatal(err)
	}
	return dir
}

// project is one folder with an app, its `.reproit`, and its Postgres and Redis.
type project struct {
	t              *testing.T
	bin, dir, app  string
	source         string
	urls           map[string]string
	services       string
	servicesScript string
	race           bool   // build the app with the race detector
	log            string // what `reproit proxy` and the app printed in the last record
}

func run(t *testing.T, dir string, env []string, name string, args ...string) (int, string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
	defer cancel()
	cmd := exec.CommandContext(ctx, name, args...)
	cmd.Dir, cmd.Env = dir, env
	var out, errs bytes.Buffer
	cmd.Stdout, cmd.Stderr = &out, &errs
	err := cmd.Run()
	if exit, ok := err.(*exec.ExitError); ok {
		if ctx.Err() != nil {
			t.Fatal(name, args, "timed out", errs.String())
		}
		t.Log(name, args, exit.ExitCode(), out.String(), errs.String())
		return exit.ExitCode(), out.String()
	}
	if err != nil {
		t.Fatal(name, args, err, errs.String())
	}
	return 0, out.String()
}

func must(t *testing.T, dir, name string, args ...string) string {
	t.Helper()
	code, out := run(t, dir, nil, name, args...)
	if code != 0 {
		t.Fatal(name, args, "exit", code, out)
	}
	return out
}

func newProject(t *testing.T, source string) *project {
	t.Helper()
	root := repo(t)
	bin := os.Getenv("REPROIT_BIN")
	if bin == "" {
		bin = filepath.Join(root, "target/debug/reproit")
	}
	if _, err := os.Stat(bin); err != nil {
		t.Fatalf("no reproit binary at %s: run `cargo build -p reproit-cli` or set REPROIT_BIN",
			bin)
	}
	for _, tool := range []string{"initdb", "pg_ctl", "psql", "redis-server", "redis-cli"} {
		if _, err := exec.LookPath(tool); err != nil {
			t.Fatal(tool, "is not installed")
		}
	}
	// A short path, because a Unix socket of Postgres has a path limit.
	tmp, err := os.MkdirTemp("/tmp", "reproit-go-e2e-")
	if err != nil {
		t.Fatal(err)
	}
	if tmp, err = filepath.EvalSymlinks(tmp); err != nil {
		t.Fatal(err)
	}
	p := &project{t: t, bin: bin, dir: filepath.Join(tmp, "proj"), source: source,
		services:       filepath.Join(tmp, "svc"),
		servicesScript: filepath.Join(root, "scripts/e2e-services.sh"),
		urls:           map[string]string{}}
	p.app = filepath.Join(p.dir, "app")
	t.Cleanup(func() {
		p.stopServices()
		_ = os.RemoveAll(tmp)
	})
	if err := os.MkdirAll(p.dir, 0o755); err != nil {
		t.Fatal(err)
	}
	out := must(t, root, "bash", p.servicesScript, "start", p.services)
	for _, m := range regexp.MustCompile(`(?m)^(\w+)=(\S+)$`).FindAllStringSubmatch(out, -1) {
		p.urls[m[1]] = m[2]
	}
	must(t, p.dir, "psql", p.urls["DATABASE_URL"], "-v", "ON_ERROR_STOP=1", "-c",
		"CREATE TABLE orders (id int primary key, item text not null, price_cents int);"+
			"INSERT INTO orders VALUES (7,'lamp',NULL),(8,'desk',4900)")
	must(t, p.dir, "redis-cli", "-u", p.urls["REDIS_URL"], "SET", "discount:7", "10")
	p.build(false)
	must(t, p.dir, p.bin, "init", "--", p.app)
	config := filepath.Join(p.dir, ".reproit", "config.toml")
	text, err := os.ReadFile(config)
	if err != nil {
		t.Fatal(err)
	}
	text = regexp.MustCompile(`(?m)^(control|http|postgres|redis) = "127\.0\.0\.1:\d+"`).
		ReplaceAll(text, []byte(`$1 = "127.0.0.1:0"`))
	if err := os.WriteFile(config, text, 0o644); err != nil {
		t.Fatal(err)
	}
	return p
}

func (p *project) build(fixed bool) {
	p.t.Helper()
	args := []string{"build", "-o", p.app}
	if p.race {
		args = append(args, "-race")
	}
	if fixed {
		args = append(args, "-tags", "fixed")
	}
	// A new file: macOS kills a binary that is written over, because its signature is cached.
	_ = os.Remove(p.app)
	must(p.t, ".", "go", append(args, "./"+p.source)...)
}

func (p *project) stopServices() {
	run(p.t, repo(p.t), nil, "bash", p.servicesScript, "stop", p.services)
}

// From the range of free_port in scripts/e2e-services.sh, which the OS never hands out.
func freePort(t *testing.T) int {
	t.Helper()
	for i := range 2000 {
		port := 2000 + (os.Getpid()*31+int(time.Now().UnixNano()%7919)+i*7)%8000
		l, err := net.Listen("tcp", "127.0.0.1:"+strconv.Itoa(port))
		if err == nil {
			l.Close()
			return port
		}
	}
	t.Fatal("no free port from 2000 to 9999")
	return 0
}

func (p *project) env(extra map[string]string) []string {
	env := []string{}
	for _, v := range os.Environ() {
		name, _, _ := strings.Cut(v, "=")
		if name != "DATABASE_URL" && name != "REDIS_URL" {
			env = append(env, v)
		}
	}
	for k, v := range extra {
		env = append(env, k+"="+v)
	}
	return env
}

// record runs `reproit proxy` with the app while drive sends its requests.
func (p *project) record(extra map[string]string, drive func(address string)) {
	p.t.Helper()
	port := freePort(p.t)
	env := map[string]string{"PORT": strconv.Itoa(port)}
	for _, m := range []map[string]string{p.urls, extra} {
		for k, v := range m {
			env[k] = v
		}
	}
	proxy := exec.Command(p.bin, "proxy", "--", p.app)
	proxy.Dir, proxy.Env = p.dir, p.env(env)
	var log bytes.Buffer
	proxy.Stdout, proxy.Stderr = &log, &log
	if err := proxy.Start(); err != nil {
		p.t.Fatal(err)
	}
	done := make(chan struct{})
	go func() {
		_ = proxy.Wait()
		close(done)
	}()
	defer func() {
		select {
		case <-done:
		default:
			_ = proxy.Process.Signal(syscall.SIGTERM)
		}
		select {
		case <-done:
		case <-time.After(30 * time.Second):
			_ = proxy.Process.Kill()
			p.t.Error("reproit proxy did not exit on SIGTERM")
		}
		p.log = log.String()
		p.t.Log(p.log)
	}()
	address := "127.0.0.1:" + env["PORT"]
	if drive == nil { // a cron job: the proxy ends with its app
		select {
		case <-done:
		case <-time.After(time.Minute):
			p.t.Fatal("the job did not end")
		}
		return
	}
	for deadline := time.Now().Add(time.Minute); ; time.Sleep(100 * time.Millisecond) {
		c, err := net.Dial("tcp", address)
		if err == nil {
			c.Close()
			break
		}
		if time.Now().After(deadline) {
			p.t.Fatal("the app does not listen")
		}
	}
	drive(address)
}

func (p *project) replay(id string, offline map[string]string) map[string]any {
	p.t.Helper()
	_, out := run(p.t, p.dir, p.env(offline), p.bin, id, "--json")
	var result map[string]any
	if err := json.Unmarshal([]byte(out), &result); err != nil {
		p.t.Fatal(err, out)
	}
	return result
}

// goldenPath runs the rest of the flow after the record: replay, fix, keep, check.
func (p *project) goldenPath(offline map[string]string, kind, message string) {
	t := p.t
	t.Helper()
	p.stopServices()
	var listed struct{ Bugs []struct{ ID, Route string } }
	_, out := run(t, p.dir, p.env(offline), p.bin, "list", "--json")
	if err := json.Unmarshal([]byte(out), &listed); err != nil || len(listed.Bugs) != 1 {
		t.Fatal("want one capture", err, out)
	}
	id := listed.Bugs[0].ID
	failing := p.replay(id, offline)
	failure, _ := failing["error"].(map[string]any)
	if failing["result"] != "still_fails" || failing["upstream_sockets"] != 0.0 ||
		failure["kind"] != kind || !strings.Contains(failure["message"].(string), message) ||
		failing["different_failure"] != nil {
		t.Fatal("replay", failing)
	}
	p.build(true)
	if fixed := p.replay(id, offline); fixed["result"] != "fixed" {
		t.Fatal("fixed", fixed)
	}
	if code, out := run(t, p.dir, p.env(offline), p.bin, "keep", id); code != 0 {
		t.Fatal("keep", out)
	}
	if code, out := run(t, p.dir, p.env(offline), p.bin, "check"); code != 0 ||
		!strings.Contains(out, "PASS") {
		t.Fatal("check", code, out)
	}
	p.build(false)
	if code, out := run(t, p.dir, p.env(offline), p.bin, "check"); code != 1 ||
		!strings.Contains(out, "REGRESSION") {
		t.Fatal("check of the bug", code, out)
	}
}

func TestHTTPRecordReplayFixKeepCheck(t *testing.T) {
	p := newProject(t, "app")
	// The mock holds each request until all of them are in flight. They overlap, and each
	// capture must still have only its own calls.
	var mu sync.Mutex
	arrived, all := 0, make(chan struct{})
	mock := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		mu.Lock()
		if arrived++; arrived == overlapping {
			close(all)
		}
		mu.Unlock()
		select {
		case <-all:
		case <-time.After(20 * time.Second):
		}
		_, _ = io.WriteString(w, `{"rate": 1.5}`)
	}))
	defer mock.Close()
	p.record(map[string]string{"MOCK_URL": mock.URL}, func(address string) {
		var wg sync.WaitGroup
		statuses := make([]int, overlapping)
		for i := range overlapping {
			wg.Add(1)
			go func() {
				defer wg.Done()
				id := 8
				if i == 5 {
					id = 7
				}
				res, err := http.Get("http://" + address + "/orders/" + strconv.Itoa(id))
				if err != nil {
					t.Error(err)
					return
				}
				res.Body.Close()
				statuses[i] = res.StatusCode
			}()
		}
		wg.Wait()
		for i, s := range statuses {
			if want := map[bool]int{true: 500, false: 200}[i == 5]; s != want {
				t.Error("request", i, "status", s)
			}
		}
	})
	mock.Close()
	p.goldenPath(map[string]string{"MOCK_URL": mock.URL}, "*fmt.wrapError", "order 7")
}

func TestJobRecordReplayFixKeepCheck(t *testing.T) {
	p := newProject(t, "worker")
	p.record(nil, nil)
	p.goldenPath(nil, "*errors.errorString", "the order has no price")
}

func TestGRPCRecordReplayFixKeepCheck(t *testing.T) {
	p := newProject(t, "grpcapp")
	p.record(nil, func(address string) {
		cc, err := grpc.NewClient(address,
			grpc.WithTransportCredentials(insecure.NewCredentials()))
		if err != nil {
			t.Fatal(err)
		}
		defer cc.Close()
		for _, id := range []int32{8, 7} {
			err := cc.Invoke(context.Background(), "/shop.Orders/Get", wrapperspb.Int32(id),
				new(wrapperspb.Int32Value))
			want := map[int32]codes.Code{8: codes.OK, 7: codes.Internal}[id]
			if status.Code(err) != want {
				t.Error(id, err)
			}
		}
	})
	p.goldenPath(nil, "runtime.errorString", "nil pointer")
}
