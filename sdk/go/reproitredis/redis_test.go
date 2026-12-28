package reproitredis

import (
	"bufio"
	"context"
	"errors"
	"io"
	"net"
	"slices"
	"strconv"
	"strings"
	"sync"
	"testing"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/ReproIt/reproit-cli/sdk/go/internal/fakeengine"
	"github.com/redis/go-redis/v9"
)

// server is a Redis that logs its commands. Without proxy, it does not know REPROIT.OP.
type server struct {
	mu    sync.Mutex
	log   []string
	proxy bool
}

func (s *server) start(t *testing.T) *redis.Client {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { l.Close() })
	go func() {
		for {
			c, err := l.Accept()
			if err != nil {
				return
			}
			go s.serve(c)
		}
	}()
	client := redis.NewClient(&redis.Options{Addr: l.Addr().String(), Protocol: 2,
		DisableIdentity: true})
	t.Cleanup(func() { client.Close() })
	return client
}

func (s *server) serve(c net.Conn) {
	r := bufio.NewReader(c)
	queued := -1
	number := func() int {
		line, err := r.ReadString('\n')
		if err != nil || len(line) < 3 {
			return -1
		}
		n, _ := strconv.Atoi(strings.TrimSpace(line[1:]))
		return n
	}
	for {
		count := number()
		if count < 0 {
			return
		}
		args := make([]string, count)
		for i := range args {
			data := make([]byte, number()+2)
			if _, err := io.ReadFull(r, data); err != nil {
				return
			}
			args[i] = string(data[:len(data)-2])
		}
		name := strings.ToLower(args[0])
		s.mu.Lock()
		reply := "+OK\r\n"
		switch {
		case name == "hello":
			reply = "-ERR unknown command\r\n"
		case name == "reproit.op" && !s.proxy:
			reply = "-ERR unknown command 'REPROIT.OP'\r\n"
		case name == "get" && args[1] == "missing":
			reply = "$-1\r\n"
		case name == "get":
			reply = "$2\r\n10\r\n"
		case name == "multi":
			queued = 0
		case name == "exec":
			reply = "*" + strconv.Itoa(queued) + "\r\n" + strings.Repeat("+OK\r\n", queued)
			queued = -1
		}
		if queued >= 0 && name != "multi" {
			queued++
			reply = "+QUEUED\r\n"
		}
		s.log = append(s.log, name)
		s.mu.Unlock()
		if _, err := io.WriteString(c, reply); err != nil {
			return
		}
	}
}

func (s *server) commands() []string {
	s.mu.Lock()
	defer s.mu.Unlock()
	var out []string
	for _, c := range s.log {
		if c != "hello" {
			out = append(out, c)
		}
	}
	s.log = nil
	return out
}

func TestHookTagsCommandsAndPipelines(t *testing.T) {
	e := fakeengine.Start(t)
	reproit.Configure(e.Addr(), reproit.Record)
	defer reproit.Configure("", reproit.Record)
	for _, proxy := range []bool{true, false} {
		s := &server{proxy: proxy}
		client := s.start(t)
		Instrument(client)
		err := reproit.RunOp(t.Context(), "j", 1, func(ctx context.Context, _ int) error {
			for range 2 {
				if v, err := client.Get(ctx, "a").Result(); v != "10" || err != nil {
					t.Error(v, err)
				}
			}
			if _, err := client.Get(ctx, "missing").Result(); !errors.Is(err, redis.Nil) {
				t.Error(err)
			}
			pipe := client.Pipeline()
			first, second := pipe.Get(ctx, "a"), pipe.Set(ctx, "b", 1, 0)
			if _, err := pipe.Exec(ctx); err != nil || first.Val() != "10" ||
				second.Val() != "OK" {
				t.Error(err, first.Val(), second.Val())
			}
			return nil
		})
		if err != nil {
			t.Fatal(err)
		}
		got := s.commands()
		want := []string{"reproit.op", "get", "reproit.op", "get", "reproit.op", "get",
			"reproit.op", "get", "reproit.op", "set"}
		if !proxy {
			// A server that refuses the tag gets no second one.
			want = []string{"reproit.op", "get", "get", "get", "get", "set"}
		}
		if !slices.Equal(got, want) {
			t.Error(proxy, got)
		}
		if v := client.Get(t.Context(), "a").Val(); v != "10" || len(s.commands()) != 1 {
			t.Error("outside an op there is no tag")
		}
	}
}

func TestWhichServersGetATag(t *testing.T) {
	for _, c := range []struct {
		addr, proxies string
		known, want   bool
	}{
		{"localhost:6379", "", false, true},
		{"localhost:6379", "", true, false},
		{"localhost:7000", "127.0.0.1:1,127.0.0.1:7000", true, true},
		{"/tmp/redis.sock", "127.0.0.1:7000", true, true},
	} {
		if behindProxy(c.addr, c.proxies, c.known) != c.want {
			t.Error(c)
		}
	}
	if taggable(redis.NewCmd(t.Context(), "xread", "block", 0)) ||
		!taggable(redis.NewCmd(t.Context(), "xread", "streams", "s", "0")) ||
		taggable(redis.NewCmd(t.Context(), "BLPOP", "q", 0)) {
		t.Error("blocking commands")
	}
}

func TestTxAndConnKeepTheirConnection(t *testing.T) {
	e := fakeengine.Start(t)
	reproit.Configure(e.Addr(), reproit.Record)
	defer reproit.Configure("", reproit.Record)
	s := &server{proxy: true}
	client := s.start(t)
	Instrument(client)
	err := reproit.RunOp(t.Context(), "j", 1, func(ctx context.Context, _ int) error {
		var wg sync.WaitGroup
		for range 20 {
			wg.Add(1)
			go func() {
				defer wg.Done()
				err := client.Watch(ctx, func(tx *redis.Tx) error {
					if v := tx.Get(ctx, "a").Val(); v != "10" {
						t.Error("get", v)
					}
					_, err := tx.TxPipelined(ctx, func(p redis.Pipeliner) error {
						p.Set(ctx, "a", 1, 0)
						return nil
					})
					return err
				}, "a")
				if err != nil {
					t.Error(err)
				}
			}()
		}
		wg.Wait()
		s.commands()
		conn := client.Conn()
		defer conn.Close()
		if v := conn.Get(ctx, "a").Val(); v != "10" {
			t.Error("conn", v)
		}
		if got := s.commands(); !slices.Equal(got, []string{"reproit.op", "get"}) {
			t.Error(got)
		}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
}
