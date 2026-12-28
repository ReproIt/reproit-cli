package reproit

//lint:file-ignore SA1019 The wrapper calls the deprecated interfaces of drivers that have no other.

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"errors"
	"io"
)

// OpenDB is sql.OpenDB with a connector whose statements carry the operation of their context.
// Pass the request context to QueryContext, ExecContext, PrepareContext, and BeginTx.
//
// It works with any database/sql driver of Postgres, MySQL, or SQL Server. A commit, a rollback,
// and a savepoint of the driver have no tag. The proxy gives them to the operation of the last
// tagged statement of the transaction.
func OpenDB(c driver.Connector) *sql.DB { return sql.OpenDB(WrapConnector(c)) }

// Open is sql.Open for a registered driver, wrapped as OpenDB.
func Open(driverName, dsn string) (*sql.DB, error) {
	// sql.Open with a DSN connects to nothing. It is the public way to the registered driver.
	probe, err := sql.Open(driverName, dsn)
	if err != nil {
		return nil, err
	}
	d := probe.Driver()
	if err := probe.Close(); err != nil {
		return nil, err
	}
	c, err := WrapDriver(d).(driver.DriverContext).OpenConnector(dsn)
	if err != nil {
		return nil, err
	}
	return sql.OpenDB(c), nil
}

// WrapDriver wraps d for sql.Register.
func WrapDriver(d driver.Driver) driver.Driver { return &sqlDriver{d} }

// WrapConnector wraps c for sql.OpenDB.
func WrapConnector(c driver.Connector) driver.Connector {
	return &sqlConnector{inner: c, driver: &sqlDriver{c.Driver()}}
}

type sqlDriver struct{ inner driver.Driver }

func (d *sqlDriver) Open(dsn string) (driver.Conn, error) {
	return wrapConn(d.inner.Open(dsn))
}

func (d *sqlDriver) OpenConnector(dsn string) (driver.Connector, error) {
	if dc, ok := d.inner.(driver.DriverContext); ok {
		c, err := dc.OpenConnector(dsn)
		if err != nil {
			return nil, err
		}
		return &sqlConnector{inner: c, driver: d}, nil
	}
	return &sqlConnector{inner: dsnConnector{d.inner, dsn}, driver: d}, nil
}

type dsnConnector struct {
	driver driver.Driver
	dsn    string
}

func (c dsnConnector) Connect(context.Context) (driver.Conn, error) { return c.driver.Open(c.dsn) }
func (c dsnConnector) Driver() driver.Driver                        { return c.driver }

type sqlConnector struct {
	inner  driver.Connector
	driver driver.Driver
}

func (c *sqlConnector) Connect(ctx context.Context) (driver.Conn, error) {
	return wrapConn(c.inner.Connect(ctx))
}

func (c *sqlConnector) Driver() driver.Driver { return c.driver }

// Close lets sql.DB.Close reach a connector that holds resources.
func (c *sqlConnector) Close() error {
	if closer, ok := c.inner.(io.Closer); ok {
		return closer.Close()
	}
	return nil
}

// Conn is the wrapped connection that sql.Conn.Raw gives. Unwrap returns the one of the driver,
// for calls that only it has.
type Conn interface {
	driver.Conn
	Unwrap() driver.Conn
}

type sqlConn struct{ inner driver.Conn }

func wrapConn(c driver.Conn, err error) (driver.Conn, error) {
	if err != nil {
		return nil, err
	}
	return &sqlConn{c}, nil
}

var _ interface {
	Conn
	driver.ConnPrepareContext
	driver.ConnBeginTx
	driver.ExecerContext
	driver.QueryerContext
	driver.Pinger
	driver.SessionResetter
	driver.Validator
	driver.NamedValueChecker
} = (*sqlConn)(nil)

func (c *sqlConn) Unwrap() driver.Conn       { return c.inner }
func (c *sqlConn) Close() error              { return c.inner.Close() }
func (c *sqlConn) Begin() (driver.Tx, error) { return c.inner.Begin() }

func (c *sqlConn) Prepare(query string) (driver.Stmt, error) {
	return c.PrepareContext(context.Background(), query)
}

func (c *sqlConn) prepare(ctx context.Context, query string) (driver.Stmt, error) {
	if p, ok := c.inner.(driver.ConnPrepareContext); ok {
		return p.PrepareContext(ctx, query)
	}
	s, err := c.inner.Prepare(query)
	if err == nil && ctx.Err() != nil {
		_ = s.Close()
		return nil, ctx.Err()
	}
	return s, err
}

func (c *sqlConn) PrepareContext(ctx context.Context, query string) (driver.Stmt, error) {
	text := TagStatement(ctx, query)
	s, err := c.prepare(ctx, text)
	if err != nil {
		return nil, err
	}
	return wrapStmt(&sqlStmt{conn: c, query: query, text: text, inner: s}), nil
}

func (c *sqlConn) BeginTx(ctx context.Context, opts driver.TxOptions) (driver.Tx, error) {
	if b, ok := c.inner.(driver.ConnBeginTx); ok {
		return b.BeginTx(ctx, opts)
	}
	// The checks and the fallback of database/sql.
	if opts.Isolation != driver.IsolationLevel(sql.LevelDefault) {
		return nil, errors.New("sql: driver does not support non-default isolation level")
	}
	if opts.ReadOnly {
		return nil, errors.New("sql: driver does not support read-only transactions")
	}
	tx, err := c.inner.Begin()
	if err == nil && ctx.Err() != nil {
		_ = tx.Rollback()
		return nil, ctx.Err()
	}
	return tx, err
}

func values(named []driver.NamedValue) ([]driver.Value, error) {
	out := make([]driver.Value, len(named))
	for i, n := range named {
		if n.Name != "" {
			return nil, errors.New("sql: driver does not support the use of Named Parameters")
		}
		out[i] = n.Value
	}
	return out, nil
}

func (c *sqlConn) ExecContext(
	ctx context.Context, query string, args []driver.NamedValue,
) (driver.Result, error) {
	switch e := c.inner.(type) {
	case driver.ExecerContext:
		return e.ExecContext(ctx, TagStatement(ctx, query), args)
	case driver.Execer:
		v, err := values(args)
		if err != nil {
			return nil, err
		}
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		return e.Exec(TagStatement(ctx, query), v)
	}
	return nil, driver.ErrSkip
}

func (c *sqlConn) QueryContext(
	ctx context.Context, query string, args []driver.NamedValue,
) (driver.Rows, error) {
	switch q := c.inner.(type) {
	case driver.QueryerContext:
		return q.QueryContext(ctx, TagStatement(ctx, query), args)
	case driver.Queryer:
		v, err := values(args)
		if err != nil {
			return nil, err
		}
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		return q.Query(TagStatement(ctx, query), v)
	}
	return nil, driver.ErrSkip
}

func (c *sqlConn) Ping(ctx context.Context) error {
	if p, ok := c.inner.(driver.Pinger); ok {
		return p.Ping(ctx)
	}
	return nil
}

func (c *sqlConn) ResetSession(ctx context.Context) error {
	if r, ok := c.inner.(driver.SessionResetter); ok {
		return r.ResetSession(ctx)
	}
	return nil
}

func (c *sqlConn) IsValid() bool {
	if v, ok := c.inner.(driver.Validator); ok {
		return v.IsValid()
	}
	return true
}

func (c *sqlConn) CheckNamedValue(v *driver.NamedValue) error {
	if checker, ok := c.inner.(driver.NamedValueChecker); ok {
		return checker.CheckNamedValue(v)
	}
	return driver.ErrSkip
}
