// Package reproitpgx tags the statements of pgx with the operation of their context.
package reproitpgx

import (
	"context"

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

// ConfigurePool is Configure for a pgxpool. While `reproit` runs, it also turns off the health
// check of idle connections: that ping has no tag, so it would make the operations that overlap
// with it ambiguous, and they would make no capture.
func ConfigurePool(config *pgxpool.Config) {
	Configure(config.ConnConfig)
	if reproit.Active() {
		config.ShouldPing = func(context.Context, pgxpool.ShouldPingParams) bool { return false }
	}
}

// OpenOptions are the options of stdlib.OpenDB and stdlib.GetConnector that turn off the same
// ping of database/sql connections while `reproit` runs.
func OpenOptions() []stdlib.OptionOpenDB {
	if !reproit.Active() {
		return nil
	}
	return []stdlib.OptionOpenDB{stdlib.OptionShouldPing(
		func(context.Context, stdlib.ShouldPingParams) bool { return false })}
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

// DB tags each statement. It is a DBTX, so it also fits code that sqlc generates.
type DB struct{ inner DBTX }

var _ DBTX = DB{}

// Wrap tags the statements of a pool, a connection, or a transaction.
func Wrap(db DBTX) DB { return DB{db} }

// Unwrap returns what Wrap got.
func (d DB) Unwrap() DBTX { return d.inner }

// Exec is Exec of pgx with a tagged statement.
func (d DB) Exec(ctx context.Context, sql string, args ...any) (pgconn.CommandTag, error) {
	return d.inner.Exec(ctx, reproit.TagStatement(ctx, sql), args...)
}

// Query is Query of pgx with a tagged statement.
func (d DB) Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error) {
	return d.inner.Query(ctx, reproit.TagStatement(ctx, sql), args...)
}

// QueryRow is QueryRow of pgx with a tagged statement.
func (d DB) QueryRow(ctx context.Context, sql string, args ...any) pgx.Row {
	return d.inner.QueryRow(ctx, reproit.TagStatement(ctx, sql), args...)
}

// Begin starts a transaction whose statements are tagged.
func (d DB) Begin(ctx context.Context) (pgx.Tx, error) { return wrapTx(d.inner.Begin(ctx)) }

// SendBatch sends a copy of b with tagged statements. The batch of the caller stays as it is.
func (d DB) SendBatch(ctx context.Context, b *pgx.Batch) pgx.BatchResults {
	return d.inner.SendBatch(ctx, tagBatch(ctx, b))
}

// CopyFrom is CopyFrom of pgx. COPY has no tag.
func (d DB) CopyFrom(
	ctx context.Context, table pgx.Identifier, columns []string, src pgx.CopyFromSource,
) (int64, error) {
	return d.inner.CopyFrom(ctx, table, columns, src)
}

func tagBatch(ctx context.Context, b *pgx.Batch) *pgx.Batch {
	if reproit.CurrentOp(ctx) == "" || b == nil {
		return b
	}
	out := &pgx.Batch{QueuedQueries: make([]*pgx.QueuedQuery, len(b.QueuedQueries))}
	for i, q := range b.QueuedQueries {
		copied := *q
		copied.SQL = reproit.TagStatement(ctx, q.SQL)
		out.QueuedQueries[i] = &copied
	}
	return out
}

// Tx is a transaction whose statements are tagged.
type Tx struct{ pgx.Tx }

func wrapTx(tx pgx.Tx, err error) (pgx.Tx, error) {
	if err != nil {
		return nil, err
	}
	return Tx{tx}, nil
}

// Exec is Exec of pgx with a tagged statement.
func (t Tx) Exec(ctx context.Context, sql string, args ...any) (pgconn.CommandTag, error) {
	return Wrap(t.Tx).Exec(ctx, sql, args...)
}

// Query is Query of pgx with a tagged statement.
func (t Tx) Query(ctx context.Context, sql string, args ...any) (pgx.Rows, error) {
	return Wrap(t.Tx).Query(ctx, sql, args...)
}

// QueryRow is QueryRow of pgx with a tagged statement.
func (t Tx) QueryRow(ctx context.Context, sql string, args ...any) pgx.Row {
	return Wrap(t.Tx).QueryRow(ctx, sql, args...)
}

// Begin starts a savepoint whose statements are tagged.
func (t Tx) Begin(ctx context.Context) (pgx.Tx, error) { return Wrap(t.Tx).Begin(ctx) }

// SendBatch sends a copy of b with tagged statements.
func (t Tx) SendBatch(ctx context.Context, b *pgx.Batch) pgx.BatchResults {
	return Wrap(t.Tx).SendBatch(ctx, b)
}
