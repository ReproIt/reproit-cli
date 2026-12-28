package reproit

import (
	"context"
	"database/sql/driver"
)

// sqlStmt is a prepared statement. database/sql keeps it and uses it for later operations, whose
// tag it does not have. A tag of another operation would send the call to that one. So a use with
// another tag runs the SQL without the cached statement, as the other SDKs send a named statement
// unnamed. database/sql never uses one statement of a connection from two goroutines at once.
type sqlStmt struct {
	conn  *sqlConn
	query string // without a tag
	text  string // what inner was prepared with
	inner driver.Stmt
}

// wrapStmt keeps the ColumnConverter of a driver that has one.
func wrapStmt(s *sqlStmt) driver.Stmt {
	if _, ok := s.inner.(driver.ColumnConverter); ok { //nolint:staticcheck
		return &convertingStmt{s}
	}
	return s
}

type convertingStmt struct{ *sqlStmt }

func (s *convertingStmt) ColumnConverter(i int) driver.ValueConverter {
	return s.inner.(driver.ColumnConverter).ColumnConverter(i) //nolint:staticcheck
}

func (s *sqlStmt) Close() error  { return s.inner.Close() }
func (s *sqlStmt) NumInput() int { return s.inner.NumInput() }

func (s *sqlStmt) CheckNamedValue(v *driver.NamedValue) error {
	if checker, ok := s.inner.(driver.NamedValueChecker); ok {
		return checker.CheckNamedValue(v)
	}
	return s.conn.CheckNamedValue(v)
}

func (s *sqlStmt) Exec(args []driver.Value) (driver.Result, error) {
	return s.inner.Exec(args) //nolint:staticcheck
}

func (s *sqlStmt) Query(args []driver.Value) (driver.Rows, error) {
	return s.inner.Query(args) //nolint:staticcheck
}

// reprepare replaces inner with a statement of text.
func (s *sqlStmt) reprepare(ctx context.Context, text string) error {
	next, err := s.conn.prepare(ctx, text)
	if err != nil {
		return err
	}
	_ = s.inner.Close()
	s.inner, s.text = next, text
	return nil
}

func (s *sqlStmt) ExecContext(
	ctx context.Context, args []driver.NamedValue,
) (driver.Result, error) {
	if text := TagStatement(ctx, s.query); text != s.text {
		if e, ok := s.conn.inner.(driver.ExecerContext); ok {
			if res, err := e.ExecContext(ctx, text, args); err != driver.ErrSkip {
				return res, err
			}
		}
		if err := s.reprepare(ctx, text); err != nil {
			return nil, err
		}
	}
	if e, ok := s.inner.(driver.StmtExecContext); ok {
		return e.ExecContext(ctx, args)
	}
	v, err := values(args)
	if err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return s.inner.Exec(v) //nolint:staticcheck
}

func (s *sqlStmt) QueryContext(
	ctx context.Context, args []driver.NamedValue,
) (driver.Rows, error) {
	if text := TagStatement(ctx, s.query); text != s.text {
		if q, ok := s.conn.inner.(driver.QueryerContext); ok {
			if rows, err := q.QueryContext(ctx, text, args); err != driver.ErrSkip {
				return rows, err
			}
		}
		if err := s.reprepare(ctx, text); err != nil {
			return nil, err
		}
	}
	if q, ok := s.inner.(driver.StmtQueryContext); ok {
		return q.QueryContext(ctx, args)
	}
	v, err := values(args)
	if err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return s.inner.Query(v) //nolint:staticcheck
}
