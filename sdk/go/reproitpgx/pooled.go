package reproitpgx

import (
	"context"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgtype"
	"github.com/jackc/pgx/v5/pgxpool"
)

// borrow is where a statement of ctx runs. Inside an op, a pool lends one connection, so that the
// statement can be matched to the hold of that connection. release is nil when nothing was lent.
func (d DB) borrow(ctx context.Context) (db DBTX, release func(), err error) {
	pool, ok := d.inner.(*pgxpool.Pool)
	if !ok || reproit.CurrentOp(ctx) == "" {
		return d.inner, nil, nil
	}
	conn, err := pool.Acquire(ctx)
	if err != nil {
		return nil, nil, err
	}
	return conn, conn.Release, nil
}

// The types below give the connection back at the same points as the ones of pgxpool.

type pooledRows struct {
	pgx.Rows
	release func()
}

func (r *pooledRows) Close() {
	r.Rows.Close()
	if r.release != nil {
		r.release()
		r.release = nil
	}
}

func (r *pooledRows) Next() bool {
	ok := r.Rows.Next()
	if !ok {
		r.Close()
	}
	return ok
}

func (r *pooledRows) Scan(dest ...any) error {
	err := r.Rows.Scan(dest...)
	if err != nil {
		r.Close()
	}
	return err
}

func (r *pooledRows) Values() ([]any, error) {
	values, err := r.Rows.Values()
	if err != nil {
		r.Close()
	}
	return values, err
}

type pooledRow struct {
	row     pgx.Row
	release func()
}

func (r pooledRow) Scan(dest ...any) error {
	defer r.release()
	return r.row.Scan(dest...)
}

type pooledTx struct {
	pgx.Tx
	release func()
}

func (t *pooledTx) done(err error) error {
	if t.release != nil {
		t.release()
		t.release = nil
	}
	return err
}

func (t *pooledTx) Commit(ctx context.Context) error   { return t.done(t.Tx.Commit(ctx)) }
func (t *pooledTx) Rollback(ctx context.Context) error { return t.done(t.Tx.Rollback(ctx)) }

type batchResults struct {
	pgx.BatchResults
	tx    pgx.Tx // of a batch that began a transaction
	after func() error
}

// Tx is the transaction that the batch began, or nil.
func (r *batchResults) Tx() pgx.Tx { return r.tx }

// Close also runs after, once. The error of the batch comes first.
func (r *batchResults) Close() error {
	err := r.BatchResults.Close()
	if r.after == nil {
		return err
	}
	after := r.after
	r.after = nil
	if late := after(); err == nil {
		return late
	}
	return err
}

func wrapBatch(br pgx.BatchResults, after func() error) *batchResults {
	out := &batchResults{BatchResults: br, after: after}
	if tx := br.Tx(); tx != nil {
		out.tx = Tx{tx}
	}
	return out
}

// pooledBatch releases the connection of a batch at its Close, or at the end of its transaction.
func pooledBatch(br pgx.BatchResults, release func()) pgx.BatchResults {
	out, ok := br.(*batchResults)
	if release == nil || !ok {
		if release != nil {
			release()
		}
		return br
	}
	if out.tx != nil {
		out.tx = Tx{&pooledTx{Tx: out.BatchResults.Tx(), release: release}}
		return out
	}
	drop := out.after
	out.after = func() error {
		defer release()
		if drop == nil {
			return nil
		}
		return drop()
	}
	return out
}

// errRows is the result of a statement that got no connection.
type errRows struct{ err error }

func (errRows) Close()                                       {}
func (e errRows) Err() error                                 { return e.err }
func (errRows) CommandTag() pgconn.CommandTag                { return pgconn.CommandTag{} }
func (errRows) FieldDescriptions() []pgconn.FieldDescription { return nil }
func (errRows) Next() bool                                   { return false }
func (e errRows) Scan(...any) error                          { return e.err }
func (e errRows) Values() ([]any, error)                     { return nil, e.err }
func (errRows) RawValues() [][]byte                          { return nil }
func (errRows) Conn() *pgx.Conn                              { return nil }
func (errRows) TypeMap() *pgtype.Map                         { return nil }
