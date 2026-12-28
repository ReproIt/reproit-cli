package reproitpgx

import (
	"context"
	"testing"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/ReproIt/reproit-cli/sdk/go/internal/fakeengine"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
)

type fake struct {
	DBTX
	sql []string
}

func (f *fake) Exec(_ context.Context, sql string, _ ...any) (pgconn.CommandTag, error) {
	f.sql = append(f.sql, sql)
	return pgconn.CommandTag{}, nil
}

func (f *fake) SendBatch(_ context.Context, b *pgx.Batch) pgx.BatchResults {
	for _, q := range b.QueuedQueries {
		f.sql = append(f.sql, q.SQL)
	}
	return nil
}

func TestTagsStatementsAndCopiesBatches(t *testing.T) {
	e := fakeengine.Start(t)
	reproit.Configure(e.Addr(), reproit.Record)
	defer reproit.Configure("", reproit.Record)

	config, err := pgx.ParseConfig("postgres://app@localhost/shop")
	if err != nil {
		t.Fatal(err)
	}
	Configure(config)
	if config.DefaultQueryExecMode != pgx.QueryExecModeDescribeExec {
		t.Fatal("the statement cache stays on")
	}

	f := &fake{}
	batch := &pgx.Batch{}
	batch.Queue("SELECT 1")
	err = reproit.RunOp(t.Context(), "j", 1, func(ctx context.Context, _ int) error {
		tag := "/*reproit:" + reproit.CurrentOp(ctx) + "*/ "
		if _, err := Wrap(f).Exec(ctx, "SELECT 2"); err != nil {
			return err
		}
		Wrap(f).SendBatch(ctx, batch)
		if _, err := Wrap(f).Exec(ctx, "prepared_name"); err != nil {
			return err
		}
		want := []string{tag + "SELECT 2", tag + "SELECT 1", "prepared_name"}
		for i, sql := range want {
			if f.sql[i] != sql {
				t.Error(f.sql)
			}
		}
		return nil
	})
	if err != nil || batch.QueuedQueries[0].SQL != "SELECT 1" {
		t.Fatal(err, "the batch of the caller changed")
	}
}
