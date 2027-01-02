package main

import (
	"context"
	"net/http"
	"strconv"

	"github.com/ReproIt/reproit-cli/sdk/go/reproitpgx"
	"github.com/jackc/pgx/v5"
)

// The one statement that all requests share. Its parameter says which request ran it.
const mine = "SELECT pg_sleep(0.002)::text || $1::int"

// shared runs the statement on a pool connection, in a transaction, and in a batch.
func (a *app) shared(ctx context.Context, id int) error {
	db := reproitpgx.Wrap(a.pool)
	var out string
	for range 3 {
		if err := db.QueryRow(ctx, mine, id).Scan(&out); err != nil {
			return err
		}
	}
	tx, err := db.Begin(ctx)
	if err != nil {
		return err
	}
	defer func() { _ = tx.Rollback(ctx) }()
	if _, err := tx.Exec(ctx, mine, id); err != nil {
		return err
	}
	if err := tx.Commit(ctx); err != nil {
		return err
	}
	batch := &pgx.Batch{}
	batch.Queue(mine, id)
	batch.Queue(mine, id)
	return db.SendBatch(ctx, batch).Close()
}

// serveShared fails each third request after its statements, so that it makes a capture.
func (a *app) serveShared(w http.ResponseWriter, r *http.Request) {
	id, err := strconv.Atoi(r.PathValue("id"))
	if err == nil {
		err = a.shared(r.Context(), id)
	}
	if err != nil || id%3 == 0 {
		http.Error(w, "error", http.StatusInternalServerError)
	}
}
