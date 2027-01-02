package reproitpgx

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"strings"
	"testing"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"
)

const update = "UPDATE t SET a = $1"

// statementName is the name that pgx gives a text that it prepares for itself.
func statementName(sql string) string {
	digest := sha256.Sum256([]byte(sql))
	return "stmtcache_" + hex.EncodeToString(digest[:24])
}

// warm is the messages of a cached statement with no result columns, which is one round trip.
func warm(before ...string) []string {
	return append(before, "Bind "+statementName(update), "Describe P", "Execute", "Sync")
}

func TestWarmStatementIsOneRoundTripWithItsHold(t *testing.T) {
	s := startServer(t)
	record(t, s.addr)
	pool := s.open(t, "", ConfigurePool)
	db := Wrap(pool)
	var first string
	inOp(t, func(ctx context.Context, op string) {
		first = op
		exec(ctx, t, db, update, 1)
		s.take()
		exec(ctx, t, db, update, 2)
		if n := s.writes.Load(); n != 1 {
			t.Error("writes", n)
		}
		s.want(t, warm()...)
	})
	inOp(t, func(ctx context.Context, op string) {
		if op == first {
			t.Fatal("same op")
		}
		exec(ctx, t, db, update, 3)
		// The hold and the statement. The hold gets no reply, so it adds no round trip.
		if n := s.writes.Load(); n != 2 {
			t.Error("writes", n)
		}
		s.want(t, warm("hold="+op)...)
		// A pool that the app uses without Wrap also holds.
		exec(ctx, t, pool, update, 4)
		s.want(t, warm()...)
	})
	// A context without an op after one with an op ends the hold, once.
	exec(t.Context(), t, db, update, 5)
	s.want(t, warm("hold=")...)
	exec(t.Context(), t, db, update, 6)
	s.want(t, warm()...)
}

func TestTransactionSavepointCopyAndRows(t *testing.T) {
	s := startServer(t)
	record(t, s.addr)
	db := Wrap(s.open(t, "", ConfigurePool))
	inOp(t, func(ctx context.Context, op string) {
		tx, err := db.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		exec(ctx, t, tx, update, 1)
		nested, err := tx.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		exec(ctx, t, nested, "DELETE FROM t")
		if err := nested.Commit(ctx); err != nil {
			t.Fatal(err)
		}
		_, err = tx.CopyFrom(ctx, pgx.Identifier{"t"}, []string{"a"},
			pgx.CopyFromRows([][]any{{1}}))
		if err != nil {
			t.Fatal(err)
		}
		if err := tx.Commit(ctx); err != nil {
			t.Fatal(err)
		}
		got := s.take()
		if got[0] != "hold="+op || got[1] != "Query begin" {
			t.Fatal(got)
		}
		for _, line := range got[1:] {
			if strings.Contains(line, "reproit:") || strings.Contains(line, "hold=") {
				t.Error("a tag or a second hold", got)
			}
		}
		// The one connection came back, and rows give it back too.
		rows, err := db.Query(ctx, update, 1)
		if err != nil {
			t.Fatal(err)
		}
		for rows.Next() {
		}
		var a int
		if err := db.QueryRow(ctx, "select $1", 1).Scan(&a); !errors.Is(err, pgx.ErrNoRows) {
			t.Fatal(err)
		}
		if _, err := db.CopyFrom(ctx, pgx.Identifier{"t"}, []string{"a"},
			pgx.CopyFromRows([][]any{{1}})); err != nil {
			t.Fatal(err)
		}
		exec(ctx, t, db, update, 1)
	})
}

func TestBatchesKeepTheHoldInEachExecMode(t *testing.T) {
	for _, mode := range []string{"cache_statement", "cache_describe", "describe_exec", "exec",
		"simple_protocol"} {
		t.Run(mode, func(t *testing.T) {
			s := startServer(t)
			record(t, s.addr)
			pool := s.open(t, "&default_query_exec_mode="+mode, ConfigurePool)
			db := Wrap(pool)
			exec(t.Context(), t, db, "DELETE FROM t")
			for _, send := range []func(context.Context, *pgx.Batch) pgx.BatchResults{
				db.SendBatch, pool.SendBatch} {
				inOp(t, func(ctx context.Context, op string) {
					s.take()
					batch := &pgx.Batch{}
					batch.Queue("DELETE FROM t WHERE a = $1", 1)
					if err := send(ctx, batch).Close(); err != nil {
						t.Fatal(err)
					}
					got := s.take()
					if got[0] != "hold="+op {
						t.Fatal("the hold must come first", got)
					}
					for _, line := range got {
						if strings.Contains(line, "reproit:") {
							t.Error("a tag", got)
						}
					}
				})
			}
		})
	}
}

// Wrap tags the first statement of another op, uncached. The tracer moves the hold with it, so the
// next one goes as it is, and no tagged text enters the cache.
func TestAnotherOpOnAHeldConnectionGetsAnUncachedTag(t *testing.T) {
	s := startServer(t)
	record(t, s.addr)
	pool := s.open(t, "", ConfigurePool)
	inOp(t, func(ctx context.Context, _ string) {
		conn, err := pool.Acquire(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer conn.Release()
		db := Wrap(conn)
		exec(ctx, t, db, "DELETE FROM t") // sends the hold of this op
		inOp(t, func(ctx context.Context, op string) {
			s.take()
			exec(ctx, t, db, update, 1)
			s.want(t, "hold="+op, "Parse |/*reproit:"+op+"*/ "+update, "Describe S", "Sync",
				"Bind ", "Describe P", "Execute", "Sync")
			exec(ctx, t, db, update, 2)
			name := statementName(update)
			s.want(t, "Parse "+name+"|"+update, "Describe S", "Sync",
				"Bind "+name, "Describe P", "Execute", "Sync")
		})
	})
}

func TestUnconfiguredConnectionsKeepNoTaggedText(t *testing.T) {
	s := startServer(t)
	record(t, s.addr)
	pool := s.open(t, "")
	conn, err := pool.Acquire(t.Context())
	if err != nil {
		t.Fatal(err)
	}
	inOp(t, func(ctx context.Context, op string) {
		tag := "/*reproit:" + op + "*/ "
		exec(ctx, t, Wrap(conn), update, 1)
		if got := s.take(); got[0] != "Parse |"+tag+update {
			t.Error(got)
		}
		// A mode of the caller that caches is also replaced.
		exec(ctx, t, Wrap(conn), update, pgx.QueryExecModeCacheStatement, 1)
		if got := s.take(); got[0] != "Parse |"+tag+update {
			t.Error(got)
		}
		// A batch has no exec mode, so its statements are prepared and then closed.
		batch := &pgx.Batch{}
		batch.Queue("DELETE FROM t WHERE a = @a", pgx.NamedArgs{"a": 1})
		sql := tag + "DELETE FROM t WHERE a = $1"
		for range 2 {
			if err := Wrap(conn).SendBatch(ctx, batch).Close(); err != nil {
				t.Fatal(err)
			}
			prepared := "stmt_" + statementName(sql)[len("stmtcache_"):]
			s.want(t, "Parse "+prepared+"|"+sql, "Describe S", "Sync",
				"Bind "+prepared, "Describe P", "Execute", "Sync", "Close "+prepared, "Sync")
		}
		if batch.QueuedQueries[0].SQL != "DELETE FROM t WHERE a = @a" {
			t.Error("the batch of the caller changed")
		}
		conn.Release()
		exec(ctx, t, Wrap(pool), update, 1)
		if got := s.take(); got[0] != "Parse |"+tag+update {
			t.Error(got)
		}
	})
}

func TestNoHoldWithoutTheProxy(t *testing.T) {
	for _, proxy := range []string{"", "127.0.0.1:1"} {
		s := startServer(t)
		record(t, proxy)
		pool := s.open(t, "", ConfigurePool)
		if mode := pool.Config().ConnConfig.DefaultQueryExecMode; mode !=
			pgx.QueryExecModeDescribeExec {
			t.Fatal(mode)
		}
		inOp(t, func(ctx context.Context, op string) {
			exec(ctx, t, Wrap(pool), update, 1)
			if got := s.take(); got[0] != "Parse |/*reproit:"+op+"*/ "+update {
				t.Error(got)
			}
		})
	}
}

// A connection that a BeforeConnect of the app sends elsewhere gets no hold and no cache.
func TestConnectionElsewhereGetsNoHold(t *testing.T) {
	proxy, other := startServer(t), startServer(t)
	record(t, proxy.addr)
	pool := proxy.open(t, "", func(c *pgxpool.Config) {
		c.BeforeConnect = func(_ context.Context, cc *pgx.ConnConfig) error {
			elsewhere, err := pgx.ParseConfig("postgres://app@" + other.addr)
			cc.Port = elsewhere.Port
			return err
		}
		ConfigurePool(c)
	})
	inOp(t, func(ctx context.Context, op string) {
		exec(ctx, t, Wrap(pool), update, 1)
		if got := other.take(); got[0] != "Parse |/*reproit:"+op+"*/ "+update {
			t.Error(got)
		}
	})
}

func TestHooksOfTheAppStay(t *testing.T) {
	s := startServer(t)
	record(t, s.addr)
	calls := 0
	for _, set := range []func(*pgxpool.Config){
		func(c *pgxpool.Config) {
			c.PrepareConn = func(context.Context, *pgx.Conn) (bool, error) {
				calls++
				return true, nil
			}
		},
		func(c *pgxpool.Config) {
			//lint:ignore SA1019 An app can still set the old hook.
			c.BeforeAcquire = func(context.Context, *pgx.Conn) bool {
				calls++
				return true
			}
		},
	} {
		calls = 0
		pool := s.open(t, "", set, ConfigurePool)
		inOp(t, func(ctx context.Context, op string) {
			s.take()
			exec(ctx, t, Wrap(pool), "DELETE FROM t")
			s.want(t, "hold="+op, "Query DELETE FROM t")
		})
		if calls != 1 {
			t.Fatal("calls", calls)
		}
	}
}

func TestNoConnectionFailsEachStatement(t *testing.T) {
	s := startServer(t)
	record(t, s.addr)
	pool := s.open(t, "", ConfigurePool)
	pool.Close()
	db := Wrap(pool)
	inOp(t, func(ctx context.Context, _ string) {
		_, execErr := db.Exec(ctx, update, 1)
		rows, queryErr := db.Query(ctx, update, 1)
		_, beginErr := db.Begin(ctx)
		_, copyErr := db.CopyFrom(ctx, pgx.Identifier{"t"}, nil, pgx.CopyFromRows(nil))
		batch := &pgx.Batch{}
		batch.Queue(update, 1)
		for _, err := range []error{execErr, queryErr, rows.Err(), beginErr, copyErr,
			db.QueryRow(ctx, update, 1).Scan(), db.SendBatch(ctx, batch).Close()} {
			if err == nil {
				t.Error("no error")
			}
		}
	})
}

// pgx can fail a statement before it writes. The hold is on the wire already, so the next statement
// still goes to the op.
func TestHoldIsWrittenWhenPgxDoesNotWrite(t *testing.T) {
	s := startServer(t)
	record(t, s.addr)
	pool := s.open(t, "", ConfigurePool)
	inOp(t, func(ctx context.Context, op string) {
		conn, err := pool.Acquire(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer conn.Release()
		canceled, cancel := context.WithCancel(ctx)
		cancel()
		if _, err := Wrap(conn).Exec(canceled, "DELETE FROM t"); err == nil {
			t.Fatal("no error")
		}
		exec(ctx, t, Wrap(conn), "DELETE FROM t")
		s.want(t, "hold="+op, "Query DELETE FROM t")
	})
}

// PgConn.ExecBatch writes past the write buffer of pgx. The hold must still be on the wire first,
// or the statements of the batch would go to the op that had the connection before.
func TestRawBatchComesAfterTheHold(t *testing.T) {
	s := startServer(t)
	record(t, s.addr)
	pool := s.open(t, "", ConfigurePool)
	inOp(t, func(ctx context.Context, op string) {
		conn, err := pool.Acquire(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer conn.Release()
		batch := &pgconn.Batch{}
		batch.ExecParams(update, [][]byte{[]byte("1")}, nil, nil, nil)
		if _, err := conn.Conn().PgConn().ExecBatch(ctx, batch).ReadAll(); err != nil {
			t.Fatal(err)
		}
		got := s.take()
		if len(got) == 0 || got[0] != "hold="+op {
			t.Error("messages", got)
		}
	})
}
