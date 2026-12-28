// The cron job of the end-to-end test: it reads an order and fails when the order has no price.
package main

import (
	"context"
	"log"
	"os"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/stdlib"
)

type payload struct {
	Order int `json:"order"`
}

func main() {
	ctx := context.Background()
	config, err := pgx.ParseConfig(os.Getenv("DATABASE_URL"))
	if err != nil {
		log.Fatal(err)
	}
	db := reproit.OpenDB(stdlib.GetConnector(*config))
	defer db.Close()
	job := reproit.NewJob("charge",
		func(ctx context.Context, p payload, meta reproit.JobMeta) (int, error) {
			var price *int
			err := db.QueryRowContext(ctx, "SELECT price_cents FROM orders WHERE id = $1", p.Order).
				Scan(&price)
			if err != nil {
				return 0, err
			}
			return charge(price, meta["attempt"])
		})
	job.Replay(ctx)
	if _, err := job.Run(ctx, payload{7}, reproit.JobMeta{"attempt": "1"}); err != nil {
		log.Print(err)
	}
}
