package reproit

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"io"
	"slices"
	"strings"
	"testing"
)

func TestTagSQLNeverChangesTheStatement(t *testing.T) {
	ctx := withOp(t.Context(), newOp("op1", "tr", Record, nil))
	for _, sql := range []string{
		`SELECT '/*reproit:zz*/ text', "a--b" FROM t`,
		`SELECT $tag$ /* not a comment $tag$, $1`,
		`SELECT 1 /* unterminated`,
		"-- leading comment\nSELECT 1",
		`/*+ IndexScan(t) */ SELECT 1`,
		`SELECT 'it''s \' */'`,
		"SELECT '\x00é'",
		"",
	} {
		got := TagSQL(ctx, sql)
		if got != "/*reproit:op1*/ "+sql {
			t.Error(got)
		}
		// Tagging twice gives one tag, and another op replaces it.
		other := withOp(t.Context(), newOp("op2", "tr", Record, nil))
		if TagSQL(ctx, got) != got || TagSQL(other, got) != "/*reproit:op2*/ "+sql {
			t.Error("second tag", sql)
		}
		if TagSQL(t.Context(), sql) != sql {
			t.Error("outside an op", sql)
		}
	}
}

func TestTagStatementLeavesDriverPrefixesAndNames(t *testing.T) {
	ctx := withOp(t.Context(), newOp("op1", "tr", Record, nil))
	for _, sql := range []string{
		`COPY "t" ("a") FROM STDIN`, "copy t to stdout", "INSERTBULK {}", "dbo.get_orders",
		"[dbo].[get orders]", `"my proc"`, "stmt_1", "COMMIT",
	} {
		if got := TagStatement(ctx, sql); got != sql {
			t.Error(got)
		}
	}
	for _, sql := range []string{"SELECT 1", "exec p @a", "SELECT(1)", "[a] = 1"} {
		if got := TagStatement(ctx, sql); !strings.HasPrefix(got, "/*reproit:op1*/ ") {
			t.Error(got)
		}
	}
}

// A driver that logs what it gets. With direct, it has QueryerContext and ExecerContext.
type fakeDB struct {
	log    []string
	direct bool
	skip   bool // the direct calls answer ErrSkip, as go-sql-driver/mysql with arguments
}

func (f *fakeDB) Connect(context.Context) (driver.Conn, error) {
	if f.direct {
		return &directConn{fakeConn{f}}, nil
	}
	return &fakeConn{f}, nil
}
func (f *fakeDB) Driver() driver.Driver { return nil }

type fakeConn struct{ db *fakeDB }

func (c *fakeConn) Prepare(q string) (driver.Stmt, error) {
	c.db.log = append(c.db.log, "prepare "+q)
	return &fakeStmt{c.db, q}, nil
}
func (c *fakeConn) Close() error              { return nil }
func (c *fakeConn) Begin() (driver.Tx, error) { return fakeTx{}, nil }

type fakeTx struct{}

func (fakeTx) Commit() error   { return nil }
func (fakeTx) Rollback() error { return nil }

type directConn struct{ fakeConn }

func (c *directConn) QueryContext(
	_ context.Context, q string, _ []driver.NamedValue,
) (driver.Rows, error) {
	if c.db.skip {
		return nil, driver.ErrSkip
	}
	c.db.log = append(c.db.log, "query "+q)
	return &fakeRows{}, nil
}

func (c *directConn) ExecContext(
	_ context.Context, q string, _ []driver.NamedValue,
) (driver.Result, error) {
	if c.db.skip {
		return nil, driver.ErrSkip
	}
	c.db.log = append(c.db.log, "exec "+q)
	return driver.RowsAffected(1), nil
}

type fakeStmt struct {
	db *fakeDB
	q  string
}

func (s *fakeStmt) Close() error {
	s.db.log = append(s.db.log, "close "+s.q)
	return nil
}
func (s *fakeStmt) NumInput() int { return -1 }
func (s *fakeStmt) Exec([]driver.Value) (driver.Result, error) {
	s.db.log = append(s.db.log, "run "+s.q)
	return driver.RowsAffected(1), nil
}
func (s *fakeStmt) Query([]driver.Value) (driver.Rows, error) {
	s.db.log = append(s.db.log, "run "+s.q)
	return &fakeRows{}, nil
}

type fakeRows struct{}

func (*fakeRows) Columns() []string         { return []string{"n"} }
func (*fakeRows) Close() error              { return nil }
func (*fakeRows) Next([]driver.Value) error { return io.EOF }

func query(t *testing.T, run func() (*sql.Rows, error)) {
	t.Helper()
	rows, err := run()
	if err != nil {
		t.Fatal(err)
	}
	rows.Close()
}

func TestDriverWrapperTagsEachPath(t *testing.T) {
	op1 := withOp(t.Context(), newOp("op1", "tr", Record, nil))
	op2 := withOp(t.Context(), newOp("op2", "tr", Record, nil))
	const q = "SELECT n FROM t WHERE a = ?"
	for name, f := range map[string]*fakeDB{
		"direct": {direct: true}, "legacy": {}, "skip": {direct: true, skip: true},
	} {
		t.Run(name, func(t *testing.T) {
			db := OpenDB(f)
			db.SetMaxOpenConns(1)
			defer db.Close()
			query(t, func() (*sql.Rows, error) { return db.QueryContext(op1, q, 1) })
			if _, err := db.ExecContext(t.Context(), "UPDATE t SET a = 1"); err != nil {
				t.Fatal(err)
			}
			// A statement prepared outside an op, and used by two ops.
			stmt, err := db.PrepareContext(t.Context(), q)
			if err != nil {
				t.Fatal(err)
			}
			for _, ctx := range []context.Context{op1, op2, t.Context()} {
				query(t, func() (*sql.Rows, error) { return stmt.QueryContext(ctx, 1) })
				if _, err := stmt.ExecContext(ctx, 1); err != nil {
					t.Fatal(err)
				}
			}
			stmt.Close()
			tx, err := db.BeginTx(op1, nil)
			if err != nil {
				t.Fatal(err)
			}
			_ = tx.Rollback()
			var ran []string
			for _, line := range f.log {
				verb, sql, _ := strings.Cut(line, " ")
				if verb == "run" || verb == "query" || verb == "exec" {
					ran = append(ran, sql)
				}
			}
			one, two := "/*reproit:op1*/ "+q, "/*reproit:op2*/ "+q
			want := []string{one, "UPDATE t SET a = 1", one, one, two, two, q, q}
			if !slices.Equal(ran, want) {
				t.Fatalf("ran %q\nlog %q", ran, f.log)
			}
		})
	}
}

func TestWrapperKeepsUnwrapAndReadOnlyRule(t *testing.T) {
	db := OpenDB(&fakeDB{})
	defer db.Close()
	if _, err := db.BeginTx(t.Context(), &sql.TxOptions{ReadOnly: true}); err == nil {
		t.Fatal("database/sql refuses this for a driver with no ConnBeginTx")
	}
	conn, err := db.Conn(t.Context())
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if err := conn.Raw(func(c any) error {
		if _, ok := c.(Conn).Unwrap().(*fakeConn); !ok {
			t.Error("unwrap")
		}
		return nil
	}); err != nil {
		t.Fatal(err)
	}
}
