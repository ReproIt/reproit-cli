package reproitpgx

import (
	"context"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgproto3"
	"github.com/jackc/pgx/v5/pgxpool"
)

type route int

const (
	// direct: no pool of ConfigurePool lent the connection, so it gets no hold.
	direct route = iota
	proxied
	elsewhere
)

// state is what this package knows of one connection. It lives in the CustomData of the
// connection, and only the goroutine that has the connection uses it.
type state struct {
	route route
	// hold is the op of the last hold that is on the wire. A failed write closes the connection,
	// so a hold cannot get lost on a connection that stays in use.
	hold string
	// caches: the default exec mode keeps statements or descriptions by their text.
	caches bool
	// traced: the tracer of ConfigurePool sees each statement of the connection.
	traced bool
}

func stateOf(conn *pgx.Conn) *state {
	data := conn.PgConn().CustomData()
	if s, ok := data["reproit"].(*state); ok {
		return s
	}
	config := conn.Config()
	s := &state{caches: caching(config.DefaultQueryExecMode), traced: traces(config.Tracer)}
	data["reproit"] = s
	return s
}

func caching(mode pgx.QueryExecMode) bool {
	return mode == pgx.QueryExecModeCacheStatement || mode == pgx.QueryExecModeCacheDescribe
}

// connOf is the connection that runs the statements of db, or nil when db does not say.
func connOf(db DBTX) *pgx.Conn {
	switch c := db.(type) {
	case *pgx.Conn:
		return c
	case interface{ Conn() *pgx.Conn }:
		return c.Conn()
	}
	return nil
}

// holdOnCheckout gives each connection that the pool lends the op of the context. It uses the hook
// that the app set. With none, it takes BeforeAcquire, so that a PrepareConn that the app sets
// later replaces this hook and does not run against it.
func holdOnCheckout(config *pgxpool.Config, proxy string) {
	if prepare := config.PrepareConn; prepare != nil {
		config.PrepareConn = func(ctx context.Context, conn *pgx.Conn) (bool, error) {
			if !lend(ctx, conn, proxy) {
				return false, nil
			}
			return prepare(ctx, conn)
		}
		return
	}
	before := config.BeforeAcquire //lint:ignore SA1019 See the comment of this function.
	//lint:ignore SA1019 See the comment of this function.
	config.BeforeAcquire = func(ctx context.Context, conn *pgx.Conn) bool {
		return lend(ctx, conn, proxy) && (before == nil || before(ctx, conn))
	}
}

// lend sets the hold of a connection that the pool lends: the op of ctx, or none outside an op.
// It returns false when the connection broke, and the pool then takes another one.
func lend(ctx context.Context, conn *pgx.Conn, proxy string) bool {
	s := stateOf(conn)
	if s.route == direct {
		s.route = elsewhere
		// With no tracer, a hold could stay on a connection that the app keeps past its op.
		addr := conn.PgConn().Conn().RemoteAddr()
		if s.traced && addr != nil && addr.String() == proxy {
			s.route = proxied
		}
	}
	align(ctx, conn)
	return !conn.IsClosed()
}

// align moves the hold of a held connection to the op of ctx, or ends it outside an op.
func align(ctx context.Context, conn *pgx.Conn) {
	s := stateOf(conn)
	if op := reproit.CurrentOp(ctx); s.route == proxied && s.hold != op {
		setHold(ctx, conn, s, op)
	}
}

// setHold writes the hold at once. It gets no reply, so this costs no round trip. It must not
// wait in the write buffer of pgx, because some paths write past that buffer (a batch in the exec
// mode, PgConn.ExecBatch), and their statements would then go to the op before. The proxy takes a
// hold only when no reply is due, so a busy connection gets none.
func setHold(ctx context.Context, conn *pgx.Conn, s *state, op string) {
	pg := conn.PgConn()
	if pg.IsBusy() || pg.IsClosed() {
		return
	}
	pg.Frontend().Send(&pgproto3.CopyData{Data: []byte("reproit:hold=" + op)})
	s.hold = op
	if pg.Frontend().Flush() != nil {
		_ = conn.Close(ctx)
	}
}

// follow moves the hold to the op of ctx, for a statement that cannot carry a tag.
func follow(ctx context.Context, conn *pgx.Conn) {
	if conn != nil && reproit.CurrentOp(ctx) != "" {
		align(ctx, conn)
	}
}
