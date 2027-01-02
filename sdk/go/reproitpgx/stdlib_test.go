package reproitpgx

import (
	"context"
	"database/sql"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
	"github.com/jackc/pgx/v5/stdlib"
)

// sqlOf names the op that runs it. "none" is a context without an op.
func sqlOf(op string) string {
	if op == "" {
		op = "none"
	}
	return "DELETE FROM t WHERE op = '" + op + "'"
}

// checkOwners fails when a statement ran under the hold of another op. It returns how many ran.
func checkOwners(t *testing.T, log []string) (ran int) {
	t.Helper()
	hold := ""
	for _, line := range log {
		if next, ok := strings.CutPrefix(line, "hold="); ok {
			hold = next
		}
		_, owner, ok := strings.Cut(line, "DELETE FROM t WHERE op = '")
		if !ok {
			continue
		}
		ran++
		owner = strings.TrimSuffix(owner, "'")
		if hold != "" && hold != owner {
			t.Errorf("a statement of %s ran under the hold of %s: %q", owner, hold, log)
		}
	}
	return ran
}

func sqlExec(ctx context.Context, t *testing.T, db interface {
	ExecContext(context.Context, string, ...any) (sql.Result, error)
}, op string) {
	t.Helper()
	if _, err := db.ExecContext(ctx, sqlOf(op)); err != nil {
		t.Error(err)
	}
}

// database/sql on a pool hands one connection from op to op, with OpenOptions and without.
func TestDatabaseSQLOnAPoolNeverRunsUnderAnotherOp(t *testing.T) {
	for name, options := range map[string]func() []stdlib.OptionOpenDB{
		"OpenOptions": OpenOptions,
		"no options":  func() []stdlib.OptionOpenDB { return nil },
	} {
		t.Run(name, func(t *testing.T) {
			s := startServer(t)
			record(t, s.addr)
			db := stdlib.OpenDBFromPool(s.open(t, "", ConfigurePool), options()...)
			defer db.Close()
			db.SetMaxOpenConns(1) // a waiter gets the connection of the user before it
			var wg sync.WaitGroup
			inOp(t, func(ctx context.Context, first string) {
				tx, err := db.BeginTx(ctx, nil)
				if err != nil {
					t.Fatal(err)
				}
				sqlExec(ctx, t, tx, first)
				wg.Add(1)
				go func() {
					defer wg.Done()
					inOp(t, func(ctx context.Context, second string) {
						sqlExec(ctx, t, db, second)
					})
				}()
				for db.Stats().WaitCount == 0 {
					time.Sleep(time.Millisecond)
				}
				if err := tx.Commit(); err != nil {
					t.Fatal(err)
				}
				wg.Wait()
				// A *sql.Conn stays with its holder while other ops use it.
				conn, err := db.Conn(ctx)
				if err != nil {
					t.Fatal(err)
				}
				defer conn.Close()
				sqlExec(ctx, t, conn, first)
				inOp(t, func(ctx context.Context, second string) {
					sqlExec(ctx, t, conn, second)
				})
				sqlExec(t.Context(), t, conn, "")
			})
			for range 20 {
				wg.Add(1)
				go func() {
					defer wg.Done()
					inOp(t, func(ctx context.Context, op string) {
						sqlExec(ctx, t, db, op)
						tx, err := db.BeginTx(ctx, nil)
						if err != nil {
							t.Error(err)
							return
						}
						sqlExec(ctx, t, tx, op)
						if err := tx.Commit(); err != nil {
							t.Error(err)
						}
					})
				}()
			}
			wg.Wait()
			if ran := checkOwners(t, s.take()); ran != 45 {
				t.Error("statements", ran)
			}
		})
	}
}

type countingTracer struct{ queries int }

func (c *countingTracer) TraceQueryStart(
	ctx context.Context, _ *pgx.Conn, _ pgx.TraceQueryStartData,
) context.Context {
	c.queries++
	return ctx
}

func (*countingTracer) TraceQueryEnd(context.Context, *pgx.Conn, pgx.TraceQueryEndData) {}

// A connection of pool.Acquire that the app keeps runs each statement under its own op or none,
// also without Wrap. The tracer of the app stays.
func TestKeptConnectionNeverRunsUnderAnotherOp(t *testing.T) {
	s := startServer(t)
	record(t, s.addr)
	app := &countingTracer{}
	pool := s.open(t, "", func(c *pgxpool.Config) { c.ConnConfig.Tracer = app }, ConfigurePool)
	inOp(t, func(ctx context.Context, first string) {
		conn, err := pool.Acquire(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer conn.Release()
		exec(ctx, t, conn, sqlOf(first))
		inOp(t, func(ctx context.Context, second string) {
			exec(ctx, t, conn, sqlOf(second))
			batch := &pgx.Batch{}
			batch.Queue(sqlOf(second))
			if err := conn.SendBatch(ctx, batch).Close(); err != nil {
				t.Fatal(err)
			}
			s.take()
			if _, err := conn.CopyFrom(ctx, pgx.Identifier{"t"}, []string{"a"},
				pgx.CopyFromRows([][]any{{1}})); err != nil {
				t.Fatal(err)
			}
		})
		exec(t.Context(), t, conn, sqlOf(""))
		if got := s.take(); got[len(got)-2] != "hold=" {
			t.Error("a context without an op ends the hold", got)
		}
	})
	if app.queries != 3 {
		t.Error("queries that the tracer of the app saw", app.queries)
	}
}

// An app that replaces the tracer after ConfigurePool gets no hold at all, so none can go stale.
func TestNoHoldWithoutItsTracer(t *testing.T) {
	s := startServer(t)
	record(t, s.addr)
	pool := s.open(t, "", ConfigurePool, func(c *pgxpool.Config) {
		c.ConnConfig.Tracer = &countingTracer{}
	})
	inOp(t, func(ctx context.Context, op string) {
		exec(ctx, t, pool, sqlOf(op))
		s.want(t, "Query "+sqlOf(op))
		exec(ctx, t, Wrap(pool), sqlOf(op))
		s.want(t, "Query /*reproit:"+op+"*/ "+sqlOf(op))
	})
}
