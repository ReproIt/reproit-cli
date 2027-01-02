package e2e

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"testing"
)

const (
	sharedRequests = 60
	sharedInFlight = 12
)

// Many overlapping requests share a pool of four connections and one statement. Each capture has
// the calls of its own request only, and none is dropped. The app runs with the race detector.
func TestOverlappingRequestsKeepTheirOwnStatements(t *testing.T) {
	p := newProject(t, "app")
	p.race = true
	p.build(false)
	config := filepath.Join(p.dir, ".reproit", "config.toml")
	text, err := os.ReadFile(config)
	if err != nil {
		t.Fatal(err)
	}
	withAll := strings.Replace(string(text), "[record]", "[record]\ncooldown_secs = 0", 1)
	if withAll == string(text) {
		withAll += "\n[record]\ncooldown_secs = 0\n"
	}
	if err := os.WriteFile(config, []byte(withAll), 0o644); err != nil {
		t.Fatal(err)
	}
	p.record(map[string]string{"MOCK_URL": "http://127.0.0.1:1"}, func(address string) {
		var wg sync.WaitGroup
		free := make(chan struct{}, sharedInFlight)
		for id := 1; id <= sharedRequests; id++ {
			free <- struct{}{}
			wg.Add(1)
			go func() {
				defer func() {
					<-free
					wg.Done()
				}()
				res, err := http.Get("http://" + address + "/shared/" + strconv.Itoa(id))
				if err != nil {
					t.Error(err)
					return
				}
				defer res.Body.Close()
				_, _ = io.Copy(io.Discard, res.Body)
				want := map[bool]int{true: 500, false: 200}[id%3 == 0]
				if res.StatusCode != want {
					t.Error("request", id, "status", res.StatusCode)
				}
			}()
		}
		wg.Wait()
	})
	if strings.Contains(p.log, "DATA RACE") || strings.Contains(p.log, "WARNING") {
		t.Fatal("the proxy or the app complained", p.log)
	}
	p.stopServices()
	offline := map[string]string{"MOCK_URL": "http://127.0.0.1:1"}
	var listed struct{ Bugs []struct{ ID, Route string } }
	decode(t, p, offline, &listed, "list", "--json")
	if len(listed.Bugs) != sharedRequests/3 {
		t.Fatal("captures", len(listed.Bugs), p.log)
	}
	for _, bug := range listed.Bugs {
		checkOwnCalls(t, p, offline, bug.ID)
	}
	// The replay proxy takes the same holds.
	replayed := p.replay(listed.Bugs[0].ID, offline)
	if replayed["result"] != "still_fails" || replayed["upstream_sockets"] != 0.0 {
		t.Fatal("replay", replayed)
	}
}

func decode(t *testing.T, p *project, env map[string]string, into any, args ...string) {
	t.Helper()
	_, out := run(t, p.dir, p.env(env), p.bin, args...)
	if err := json.Unmarshal([]byte(out), into); err != nil {
		t.Fatal(err, out)
	}
}

// checkOwnCalls checks the calls of one request that ran: four runs of the statement alone, a
// COMMIT, and a batch of two. Each run has the ID of the request as its parameter. The first use of
// a connection also has a call that only prepares the statement.
func checkOwnCalls(t *testing.T, p *project, env map[string]string, id string) {
	t.Helper()
	var shown struct {
		Request struct{ Target string }
		Calls   []struct {
			Call struct {
				Executed   bool
				Statements []struct {
					SQL    string
					Params []string
				}
			}
		}
	}
	decode(t, p, env, &shown, "show", id, "--json")
	request, err := strconv.Atoi(strings.TrimPrefix(shown.Request.Target, "/shared/"))
	if err != nil {
		t.Fatal(err)
	}
	own, calls, runs := fmt.Sprintf("0x%08x", request), 0, 0
	for _, c := range shown.Calls {
		if !c.Call.Executed {
			continue
		}
		calls++
		for _, statement := range c.Call.Statements {
			if statement.SQL == "commit" {
				continue
			}
			if runs++; len(statement.Params) != 1 || statement.Params[0] != own {
				t.Error(shown.Request.Target, "has a call of another request", statement)
			}
		}
	}
	if calls != 6 || runs != 6 {
		t.Error(shown.Request.Target, "calls", calls, "runs", runs)
	}
}
