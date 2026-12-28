package reproit

import (
	"context"
	"strings"
)

const tagOpen = "/*reproit:"

// TagSQL returns "/*reproit:<op>*/ sql" inside an operation, and sql unchanged outside. The tag
// goes before the whole statement, so it cannot change a literal or a comment in it. A tag that is
// already at the start is replaced.
//
// The text changes with each operation. Use it with a driver mode that does not cache statements by
// their text, or wrap the driver with WrapDriver.
func TagSQL(ctx context.Context, sql string) string {
	id := CurrentOp(ctx)
	if id == "" {
		return sql
	}
	if rest, ok := strings.CutPrefix(sql, tagOpen); ok {
		if old, tail, found := strings.Cut(rest, "*/"); found && validID(old) {
			sql = strings.TrimPrefix(tail, " ")
		}
	}
	return tagOpen + id + "*/ " + sql
}

// TagStatement is TagSQL for code that passes SQL to a driver. It leaves a statement alone when a
// driver reads its first bytes: COPY of lib/pq, INSERTBULK of go-mssqldb, and a text that is only a name, such as a
// stored procedure or a prepared statement of pgx.
func TagStatement(ctx context.Context, sql string) string {
	if CurrentOp(ctx) == "" {
		return sql
	}
	trimmed := strings.TrimSpace(sql)
	first, _, _ := strings.Cut(trimmed, " ")
	if strings.EqualFold(first, "copy") || strings.EqualFold(first, "insertbulk") ||
		isName(trimmed) {
		return sql
	}
	return TagSQL(ctx, sql)
}

// isName reports whether sql is one name, such as proc, dbo.proc, or [dbo].[my proc].
func isName(sql string) bool {
	for i := 0; i < len(sql); i++ {
		switch c := sql[i]; c {
		case ' ', '\t', '\r', '\n', '(', '\'', ';', ',', '=':
			return false
		case '[', '"', '`':
			end := c
			if c == '[' {
				end = ']'
			}
			at := strings.IndexByte(sql[i+1:], end)
			if at < 0 {
				return false
			}
			i += at + 1
		case '-', '/':
			if i+1 < len(sql) && (sql[i+1] == '-' || sql[i+1] == '*') {
				return false
			}
		}
	}
	return true
}
