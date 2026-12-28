// Package reproitredis tags the commands of go-redis with the operation of their context.
package reproitredis

import (
	"context"
	"net"
	"os"
	"runtime"
	"slices"
	"strings"
	"sync"
	"sync/atomic"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/redis/go-redis/v9"
)

const tagCommand = "REPROIT.OP"

// untagged are the commands that the proxy never makes ambiguous (connection setup) or never
// records (pub/sub), and the blocking ones, whose longer read timeout a pipeline does not keep.
var untagged = []string{
	"hello", "auth", "select", "client", "ping", "readonly", "quit", "subscribe", "psubscribe",
	"ssubscribe", "monitor", "blpop", "brpop", "blmove", "brpoplpush", "bzpopmin", "bzpopmax",
	"blmpop", "bzmpop", "wait", "waitaof",
}

func taggable(cmd redis.Cmder) bool {
	name := strings.ToLower(cmd.Name())
	if name == "xread" || name == "xreadgroup" {
		return !slices.ContainsFunc(cmd.Args(), func(a any) bool {
			s, ok := a.(string)
			return ok && strings.EqualFold(s, "block")
		})
	}
	return !slices.Contains(untagged, name)
}

// behindProxy reports whether addr can be a Redis proxy of REPROIT_REDIS_PROXY. Only the ports
// count, because one host has many names.
func behindProxy(addr, proxies string, known bool) bool {
	_, port, err := net.SplitHostPort(addr)
	if !known || err != nil {
		return true
	}
	return slices.ContainsFunc(strings.Split(proxies, ","), func(p string) bool {
		_, proxy, err := net.SplitHostPort(strings.TrimSpace(p))
		return err == nil && proxy == port
	})
}

type hook struct {
	proxied bool
	refused atomic.Bool // the server is no proxy and does not know the tag
	// go-redis builds a hook chain for the client, and one for each Tx and Conn, on their own
	// connections. It calls ProcessHook and then ProcessPipelineHook for the pipeline of the
	// same chain, on one goroutine. building pairs the two, so that a command never moves to
	// the connection of another chain.
	building sync.Map // goroutine ID to *chain
}

// chain is the pipeline of one hook chain.
type chain struct{ pipeline redis.ProcessPipelineHook }

func goroutine() string {
	buf := make([]byte, 64)
	fields := strings.Fields(string(buf[:runtime.Stack(buf, false)]))
	if len(fields) < 2 {
		return ""
	}
	return fields[1]
}

// Instrument tags each command of client that runs in an operation. Call it once, before the first
// command. A MULTI transaction and a blocking command have no tag.
func Instrument(client *redis.Client) {
	proxies, known := os.LookupEnv("REPROIT_REDIS_PROXY")
	client.AddHook(&hook{proxied: behindProxy(client.Options().Addr, proxies, known)})
}

func (h *hook) op(ctx context.Context) string {
	if !h.proxied || h.refused.Load() {
		return ""
	}
	return reproit.CurrentOp(ctx)
}

// note stops the tags for a server that refuses them.
func (h *hook) note(tag redis.Cmder) {
	if err := tag.Err(); err != nil && strings.Contains(err.Error(), "unknown command") {
		h.refused.Store(true)
	}
}

func (h *hook) DialHook(next redis.DialHook) redis.DialHook { return next }

// ProcessHook sends the tag and the command in one write, so both use the same connection.
func (h *hook) ProcessHook(next redis.ProcessHook) redis.ProcessHook {
	built := &chain{}
	h.building.Store(goroutine(), built)
	return func(ctx context.Context, cmd redis.Cmder) error {
		op := h.op(ctx)
		if op == "" || built.pipeline == nil || !taggable(cmd) {
			return next(ctx, cmd)
		}
		tag := redis.NewStatusCmd(ctx, tagCommand, op)
		// Each command gets its own error, so the result of the pipeline adds nothing.
		_ = built.pipeline(ctx, []redis.Cmder{tag, cmd})
		h.note(tag)
		return cmd.Err()
	}
}

func (h *hook) ProcessPipelineHook(next redis.ProcessPipelineHook) redis.ProcessPipelineHook {
	// The call for the transaction pipeline finds no chain.
	if built, ok := h.building.LoadAndDelete(goroutine()); ok {
		built.(*chain).pipeline = next
	}
	return func(ctx context.Context, cmds []redis.Cmder) error {
		op := h.op(ctx)
		// Inside MULTI, a command that the proxy answers would shift the replies of EXEC.
		if op == "" || len(cmds) == 0 || strings.EqualFold(cmds[0].Name(), "multi") {
			return next(ctx, cmds)
		}
		tagged := make([]redis.Cmder, 0, 2*len(cmds))
		var tags []redis.Cmder
		for _, cmd := range cmds {
			if taggable(cmd) {
				tag := redis.NewStatusCmd(ctx, tagCommand, op)
				tagged, tags = append(tagged, tag), append(tags, tag)
			}
			tagged = append(tagged, cmd)
		}
		err := next(ctx, tagged)
		for _, tag := range tags {
			h.note(tag)
		}
		for _, cmd := range cmds {
			if cmd.Err() != nil {
				return cmd.Err()
			}
		}
		// Only the error of a tag is left, which is no error of the app.
		if slices.ContainsFunc(tags, func(t redis.Cmder) bool { return t.Err() == err }) {
			return nil
		}
		return err
	}
}
