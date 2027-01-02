package reproitpgx

import (
	"context"
	"slices"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/multitracer"
)

// A connection can stay with its holder after the op that it was lent to, as in a *sql.Conn, a
// transaction, or a pool.Acquire that the app keeps. pgx calls its tracer before each statement, on
// that connection and with the context of the statement. So the hold moves to the op of that
// context, or ends, and a statement never goes to an op that had the connection before.
type holdTracer struct{}

func withHoldTracer(app pgx.QueryTracer) pgx.QueryTracer {
	if app == nil {
		return holdTracer{}
	}
	return multitracer.New(app, holdTracer{})
}

// traces reports whether tracer calls holdTracer. An app that sets its own tracer after
// ConfigurePool removes it.
func traces(tracer pgx.QueryTracer) bool {
	switch t := tracer.(type) {
	case holdTracer:
		return true
	case *multitracer.Tracer:
		return slices.ContainsFunc(t.QueryTracers, traces)
	}
	return false
}

func (holdTracer) start(ctx context.Context, conn *pgx.Conn) context.Context {
	align(ctx, conn)
	return ctx
}

func (t holdTracer) TraceQueryStart(
	ctx context.Context, conn *pgx.Conn, _ pgx.TraceQueryStartData,
) context.Context {
	return t.start(ctx, conn)
}

func (t holdTracer) TraceBatchStart(
	ctx context.Context, conn *pgx.Conn, _ pgx.TraceBatchStartData,
) context.Context {
	return t.start(ctx, conn)
}

func (t holdTracer) TraceCopyFromStart(
	ctx context.Context, conn *pgx.Conn, _ pgx.TraceCopyFromStartData,
) context.Context {
	return t.start(ctx, conn)
}

func (t holdTracer) TracePrepareStart(
	ctx context.Context, conn *pgx.Conn, _ pgx.TracePrepareStartData,
) context.Context {
	return t.start(ctx, conn)
}

func (holdTracer) TraceQueryEnd(context.Context, *pgx.Conn, pgx.TraceQueryEndData)       {}
func (holdTracer) TraceBatchQuery(context.Context, *pgx.Conn, pgx.TraceBatchQueryData)   {}
func (holdTracer) TraceBatchEnd(context.Context, *pgx.Conn, pgx.TraceBatchEndData)       {}
func (holdTracer) TraceCopyFromEnd(context.Context, *pgx.Conn, pgx.TraceCopyFromEndData) {}
func (holdTracer) TracePrepareEnd(context.Context, *pgx.Conn, pgx.TracePrepareEndData)   {}
