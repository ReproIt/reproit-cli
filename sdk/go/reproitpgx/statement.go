package reproitpgx

import (
	"context"
	"slices"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/jackc/pgx/v5"
)

// statement is the SQL and the arguments to run on conn for the op of ctx. A connection that
// holds the op gets the SQL as it is. Else the text has a tag, and it must not enter a cache.
func statement(ctx context.Context, conn *pgx.Conn, sql string, args []any) (string, []any) {
	op := reproit.CurrentOp(ctx)
	if op == "" {
		return sql, args
	}
	caches := true // not known
	if conn != nil {
		s := stateOf(conn)
		if s.route == proxied && s.hold == op {
			return sql, args
		}
		caches = s.caches
	}
	tagged := reproit.TagStatement(ctx, sql)
	if tagged == sql { // a COPY or the name of a prepared statement
		follow(ctx, conn)
		return sql, args
	}
	return tagged, uncached(args, caches)
}

// uncached adds an exec mode that caches nothing, when the mode of the call would cache. It goes
// after the other options of pgx, and the last mode wins.
func uncached(args []any, caches bool) []any {
	n := 0
options:
	for ; n < len(args); n++ {
		switch option := args[n].(type) {
		case pgx.QueryExecMode:
			caches = caching(option)
		case pgx.QueryResultFormats, pgx.QueryResultFormatsByOID, pgx.QueryRewriter:
		default:
			break options
		}
	}
	if !caches {
		return args
	}
	return slices.Insert(slices.Clone(args), n, any(pgx.QueryExecModeDescribeExec))
}

// copyBatch copies b and its queries, because pgx writes into both. It keeps the transaction
// options of b.
func copyBatch(b *pgx.Batch) *pgx.Batch {
	out := *b
	out.QueuedQueries = make([]*pgx.QueuedQuery, len(b.QueuedQueries))
	for i, q := range b.QueuedQueries {
		copied := *q
		out.QueuedQueries[i] = &copied
	}
	return &out
}

// sendBatch is SendBatch on db for the op of ctx. A batch has no exec mode of its own. So a
// connection to the proxy takes the hold in place of tags, and any other connection that caches
// gets its tagged statements prepared for this batch only.
func sendBatch(ctx context.Context, db DBTX, b *pgx.Batch) pgx.BatchResults {
	conn, out := connOf(db), copyBatch(b)
	var s *state
	if conn != nil {
		s = stateOf(conn)
		if s.route == proxied && s.caches {
			follow(ctx, conn)
		}
		if s.route == proxied && s.hold == reproit.CurrentOp(ctx) {
			return wrapBatch(db.SendBatch(ctx, out), nil)
		}
	}
	var tagged []*pgx.QueuedQuery
	for _, q := range out.QueuedQueries {
		if sql := reproit.TagStatement(ctx, q.SQL); sql != q.SQL {
			q.SQL = sql
			tagged = append(tagged, q)
		} else {
			follow(ctx, conn)
		}
	}
	if s == nil {
		return db.SendBatch(ctx, out) // not a connection of pgx that this package can read
	}
	if !s.caches {
		return wrapBatch(db.SendBatch(ctx, out), nil)
	}
	drop, err := prepare(ctx, conn, tagged)
	if err != nil {
		return pgx.FailedBatchResults(b, err)
	}
	return wrapBatch(db.SendBatch(ctx, out), drop)
}

// prepare makes pgx use a prepared statement for each query in place of its cache, and returns
// what closes those statements.
func prepare(
	ctx context.Context, conn *pgx.Conn, queries []*pgx.QueuedQuery,
) (func() error, error) {
	var names []string
	drop := func() error {
		var first error
		for _, name := range names {
			if err := conn.Deallocate(ctx, name); first == nil {
				first = err
			}
		}
		return first
	}
	for _, q := range queries {
		// pgx rewrites before it looks for a prepared statement, so the rewrite comes first.
		var rewriter pgx.QueryRewriter
		for len(q.Arguments) > 0 {
			r, ok := q.Arguments[0].(pgx.QueryRewriter)
			if !ok {
				break
			}
			rewriter, q.Arguments = r, q.Arguments[1:]
		}
		var err error
		if rewriter != nil {
			q.SQL, q.Arguments, err = rewriter.RewriteQuery(ctx, conn, q.SQL, q.Arguments)
		}
		if err == nil && !slices.Contains(names, q.SQL) {
			if _, err = conn.Prepare(ctx, q.SQL, q.SQL); err == nil {
				names = append(names, q.SQL)
			}
		}
		if err != nil {
			_ = drop() // the error of the statement says more
			return nil, err
		}
	}
	return drop, nil
}
