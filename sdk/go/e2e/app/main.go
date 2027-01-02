// The app of the end-to-end test: an order service with a bug for an order with no price.
package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"net/http"
	"os"
	"strconv"
	"strings"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/ReproIt/reproit-cli/sdk/go/reproitpgx"
	"github.com/ReproIt/reproit-cli/sdk/go/reproitredis"
	"github.com/jackc/pgx/v5/pgxpool"
	"github.com/jackc/pgx/v5/stdlib"
	"github.com/redis/go-redis/v9"
)

type app struct {
	db    *sql.DB
	order *sql.Stmt // prepared at startup, outside every op
	pool  *pgxpool.Pool
	cache *redis.Client
	http  *http.Client
	rates string
}

func open(ctx context.Context) (*app, error) {
	config, err := pgxpool.ParseConfig(os.Getenv("DATABASE_URL"))
	if err != nil {
		return nil, err
	}
	config.MaxConns = 4 // fewer than the requests in flight, so that they share connections
	reproitpgx.ConfigurePool(config)
	pool, err := pgxpool.NewWithConfig(ctx, config)
	if err != nil {
		return nil, err
	}
	db := reproit.OpenDB(stdlib.GetConnector(*config.ConnConfig, reproitpgx.OpenOptions()...))
	order, err := db.PrepareContext(ctx, "SELECT price_cents FROM orders WHERE id = $1")
	if err != nil {
		return nil, err
	}
	redisOptions, err := redis.ParseURL(os.Getenv("REDIS_URL"))
	if err != nil {
		return nil, err
	}
	cache := redis.NewClient(redisOptions)
	reproitredis.Instrument(cache)
	return &app{db: db, order: order, pool: pool, cache: cache,
		http: &http.Client{Transport: reproit.Transport(nil)}, rates: os.Getenv("MOCK_URL")}, nil
}

func (a *app) rate(ctx context.Context) (float64, error) {
	req, err := http.NewRequestWithContext(ctx, "GET", a.rates+"/rates", nil)
	if err != nil {
		return 0, err
	}
	res, err := a.http.Do(req)
	if err != nil {
		return 0, err
	}
	defer res.Body.Close()
	body, err := io.ReadAll(res.Body)
	if err != nil {
		return 0, err
	}
	var out struct{ Rate float64 }
	return out.Rate, json.Unmarshal(body, &out)
}

func (a *app) price(ctx context.Context, id int) (map[string]any, error) {
	rate, err := a.rate(ctx)
	if err != nil {
		return nil, err
	}
	pipe := a.cache.Pipeline()
	discountCmd, hits := pipe.Get(ctx, "discount:7"), pipe.Incr(ctx, "hits:"+strconv.Itoa(id))
	if _, err := pipe.Exec(ctx); err != nil && err != redis.Nil {
		return nil, err
	}
	if err := a.cache.Get(ctx, "currency").Err(); err != nil && err != redis.Nil {
		return nil, err
	}
	var item string
	if err := reproitpgx.Wrap(a.pool).QueryRow(ctx, "SELECT item FROM orders WHERE id = $1", id).
		Scan(&item); err != nil {
		return nil, err
	}
	price, err := readPrice(a.order.QueryRowContext(ctx, id))
	if err != nil {
		return nil, fmt.Errorf("order %d: %w", id, err)
	}
	flags := reproit.RecordValue(ctx, "flags", func() map[string]bool {
		return map[string]bool{"vat": true}
	})
	discount, _ := strconv.Atoi(discountCmd.Val())
	reproit.Assert(ctx, price >= 0, "negative price")
	return map[string]any{"item": item, "total": float64(price-discount) * rate,
		"vat": flags["vat"], "at": reproit.Now(ctx), "ref": reproit.NewUUID(ctx),
		"seen": hits.Val() > 0}, nil
}

func main() {
	a, err := open(context.Background())
	if err != nil {
		log.Fatal(err)
	}
	mux := http.NewServeMux()
	mux.HandleFunc("GET /shared/{id}", a.serveShared)
	mux.HandleFunc("GET /orders/{id}", func(w http.ResponseWriter, r *http.Request) {
		id, err := strconv.Atoi(strings.TrimSpace(r.PathValue("id")))
		if err != nil {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		out, err := a.price(r.Context(), id)
		if err != nil {
			reproit.SetError(r.Context(), err)
			http.Error(w, "error", http.StatusInternalServerError)
			return
		}
		_ = json.NewEncoder(w).Encode(out)
	})
	log.Fatal(http.ListenAndServe("127.0.0.1:"+os.Getenv("PORT"), reproit.Middleware(mux)))
}
