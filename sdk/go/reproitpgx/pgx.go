// Package reproitpgx gives the statements of pgx to the operation of their context.
//
// A connection of a pool from ConfigurePool holds the operation that it is lent to: the Postgres
// proxy of `reproit` takes the hold in a message with no reply, so the SQL text stays the same and
// the statement cache of pgx keeps its one round trip. Each other statement gets a tag in its
// text. See "Postgres" in docs/protocol.md.
package reproitpgx

import (
	"context"
	"database/sql/driver"
	"net"
	"os"
	"strconv"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"
	"github.com/jackc/pgx/v5/stdlib"
)

// Configure turns off the statement cache of pgx while `reproit` runs, because the tag makes a new
// statement text for each operation. Each statement then goes unnamed, with one more round trip.
// Call it on the ConnConfig before you connect, or before stdlib.OpenDB.
func Configure(config *pgx.ConnConfig) {
	if reproit.Active() {
		config.DefaultQueryExecMode = pgx.QueryExecModeDescribeExec
	}
}

// ConfigurePool prepares a pgxpool for `reproit`. A pool that connects to the Postgres proxy keeps
// its exec mode, and each connection holds the operation that it is lent to. Any other pool gets
// Configure. Both lose the health check of idle connections: that ping has no operation, so it
// would make the operations that overlap with it ambiguous, and they would make no capture.
//
// Call it after you set PrepareConn, BeforeAcquire, BeforeConnect, or ConnConfig.Tracer, which it
// keeps.
func ConfigurePool(config *pgxpool.Config) {
	if !reproit.Active() {
		return
	}
	config.ShouldPing = func(context.Context, pgxpool.ShouldPingParams) bool { return false }
	proxy := os.Getenv("REPROIT_POSTGRES_PROXY")
	if !pointsAt(config.ConnConfig, proxy) {
		Configure(config.ConnConfig)
		return
	}
	// A BeforeConnect of the app can give one connection another server.
	before := config.BeforeConnect
	config.BeforeConnect = func(ctx context.Context, conn *pgx.ConnConfig) error {
		if before != nil {
			if err := before(ctx, conn); err != nil {
				return err
			}
		}
		if !pointsAt(conn, proxy) {
			Configure(conn)
		}
		return nil
	}
	holdOnCheckout(config, proxy)
	config.ConnConfig.Tracer = withHoldTracer(config.ConnConfig.Tracer)
}

func pointsAt(config *pgx.ConnConfig, proxy string) bool {
	return net.JoinHostPort(config.Host, strconv.Itoa(int(config.Port))) == proxy
}

// OpenOptions are the options of database/sql on pgx while `reproit` runs. They turn off the same
// ping of idle connections. Before database/sql uses a connection of a pool again, they also move
// its hold to the op of the next user. Put your own options after these.
func OpenOptions() []stdlib.OptionOpenDB {
	if !reproit.Active() {
		return nil
	}
	return []stdlib.OptionOpenDB{
		stdlib.OptionShouldPing(
			func(context.Context, stdlib.ShouldPingParams) bool { return false }),
		stdlib.OptionResetSession(func(ctx context.Context, conn *pgx.Conn) error {
			align(ctx, conn)
			if conn.IsClosed() {
				return driver.ErrBadConn
			}
			return nil
		}),
	}
}

// DBTX is what *pgxpool.Pool, *pgx.Conn, and pgx.Tx have in common.
type DBTX interface {
	Exec(ctx context.Context, sql string, args ...any) (pgconn.CommandTag, error)
	Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error)
	QueryRow(ctx context.Context, sql string, args ...any) pgx.Row
	Begin(ctx context.Context) (pgx.Tx, error)
	SendBatch(ctx context.Context, b *pgx.Batch) pgx.BatchResults
	CopyFrom(
		ctx context.Context, table pgx.Identifier, columns []string, src pgx.CopyFromSource,
	) (int64, error)
}

// DB gives each statement to the operation of its context. It is a DBTX, so it also fits code
// that sqlc generates.
type DB struct{ inner DBTX }

var _ DBTX = DB{}

// Wrap wraps a pool, a connection, or a transaction.
func Wrap(db DBTX) DB { return DB{db} }

// Unwrap returns what Wrap got.
func (d DB) Unwrap() DBTX { return d.inner }

// Exec is Exec of pgx for the operation of ctx.
func (d DB) Exec(ctx context.Context, sql string, args ...any) (pgconn.CommandTag, error) {
	db, release, err := d.borrow(ctx)
	if err != nil {
		return pgconn.CommandTag{}, err
	}
	if release != nil {
		defer release()
	}
	sql, args = statement(ctx, connOf(db), sql, args)
	return db.Exec(ctx, sql, args...)
}

// Query is Query of pgx for the operation of ctx.
func (d DB) Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error) {
	db, release, err := d.borrow(ctx)
	if err != nil {
		return errRows{err}, err
	}
	sql, args = statement(ctx, connOf(db), sql, args)
	rows, err := db.Query(ctx, sql, args...)
	switch {
	case release == nil:
		return rows, err
	case err != nil:
		release()
		return rows, err
	}
	return &pooledRows{Rows: rows, release: release}, nil
}

// QueryRow is QueryRow of pgx for the operation of ctx.
func (d DB) QueryRow(ctx context.Context, sql string, args ...any) pgx.Row {
	db, release, err := d.borrow(ctx)
	if err != nil {
		return errRows{err}
	}
	sql, args = statement(ctx, connOf(db), sql, args)
	row := db.QueryRow(ctx, sql, args...)
	if release == nil {
		return row
	}
	return pooledRow{row, release}
}

// Begin starts a transaction whose statements belong to the operation of their context.
func (d DB) Begin(ctx context.Context) (pgx.Tx, error) {
	db, release, err := d.borrow(ctx)
	if err != nil {
		return nil, err
	}
	// BEGIN has no tag. The hold gives the COMMIT to this operation.
	follow(ctx, connOf(db))
	tx, err := db.Begin(ctx)
	if err != nil {
		if release != nil {
			release()
		}
		return nil, err
	}
	if release != nil {
		tx = &pooledTx{Tx: tx, release: release}
	}
	return Tx{tx}, nil
}

// SendBatch sends a copy of b for the operation of ctx. The batch of the caller stays as it is.
func (d DB) SendBatch(ctx context.Context, b *pgx.Batch) pgx.BatchResults {
	if reproit.CurrentOp(ctx) == "" || b == nil {
		return d.inner.SendBatch(ctx, b)
	}
	db, release, err := d.borrow(ctx)
	if err != nil {
		return pgx.FailedBatchResults(b, err)
	}
	return pooledBatch(sendBatch(ctx, db, b), release)
}

// CopyFrom is CopyFrom of pgx. COPY has no tag, so only a hold gives it to the operation.
func (d DB) CopyFrom(
	ctx context.Context, table pgx.Identifier, columns []string, src pgx.CopyFromSource,
) (int64, error) {
	db, release, err := d.borrow(ctx)
	if err != nil {
		return 0, err
	}
	if release != nil {
		defer release()
	}
	follow(ctx, connOf(db))
	return db.CopyFrom(ctx, table, columns, src)
}

// Tx is a transaction whose statements belong to the operation of their context.
type Tx struct{ pgx.Tx }

// Exec is Exec of pgx for the operation of ctx.
func (t Tx) Exec(ctx context.Context, sql string, args ...any) (pgconn.CommandTag, error) {
	return Wrap(t.Tx).Exec(ctx, sql, args...)
}

// Query is Query of pgx for the operation of ctx.
func (t Tx) Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error) {
	return Wrap(t.Tx).Query(ctx, sql, args...)
}

// QueryRow is QueryRow of pgx for the operation of ctx.
func (t Tx) QueryRow(ctx context.Context, sql string, args ...any) pgx.Row {
	return Wrap(t.Tx).QueryRow(ctx, sql, args...)
}

// Begin starts a savepoint.
func (t Tx) Begin(ctx context.Context) (pgx.Tx, error) { return Wrap(t.Tx).Begin(ctx) }

// SendBatch sends a copy of b for the operation of ctx.
func (t Tx) SendBatch(ctx context.Context, b *pgx.Batch) pgx.BatchResults {
	return Wrap(t.Tx).SendBatch(ctx, b)
}

// CopyFrom is CopyFrom of pgx for the operation of ctx.
func (t Tx) CopyFrom(
	ctx context.Context, table pgx.Identifier, columns []string, src pgx.CopyFromSource,
) (int64, error) {
	return Wrap(t.Tx).CopyFrom(ctx, table, columns, src)
}
