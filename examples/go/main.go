// An order service with `GET /orders/{id}`, recorded by the Repro It SDK.
package main

import (
	"context"
	"encoding/json"
	"log"
	"net/http"
	"os"
	"strconv"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/ReproIt/reproit-cli/sdk/go/reproitpgx"
	"github.com/jackc/pgx/v5/pgxpool"
)

func main() {
	config, err := pgxpool.ParseConfig(os.Getenv("DATABASE_URL"))
	if err != nil {
		log.Fatal(err)
	}
	reproitpgx.ConfigurePool(config)
	pool, err := pgxpool.NewWithConfig(context.Background(), config)
	if err != nil {
		log.Fatal(err)
	}
	// Wrap adds the op ID to each query as a comment, so replay can answer it.
	db := reproitpgx.Wrap(pool)

	mux := http.NewServeMux()
	mux.HandleFunc("GET /orders/{id}", func(w http.ResponseWriter, r *http.Request) {
		ctx := r.Context()
		id, err := strconv.Atoi(r.PathValue("id"))
		if err != nil {
			http.NotFound(w, r)
			return
		}
		var total int
		err = db.QueryRow(ctx, "SELECT total_cents FROM orders WHERE id = $1", id).Scan(&total)
		if err != nil {
			reproit.SetError(ctx, err)
			http.Error(w, "error", http.StatusInternalServerError)
			return
		}
		// Assert never panics: production keeps its answer, and Repro It keeps the capture.
		reproit.Assert(ctx, total >= 0, "order "+strconv.Itoa(id)+" has a negative total")
		_ = json.NewEncoder(w).Encode(map[string]int{"id": id, "total_cents": total})
	})
	// Middleware records each request as one op. It does nothing without `reproit`.
	log.Fatal(http.ListenAndServe("127.0.0.1:"+os.Getenv("PORT"), reproit.Middleware(mux)))
}
