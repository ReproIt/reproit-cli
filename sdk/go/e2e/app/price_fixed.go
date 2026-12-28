//go:build fixed

package main

import "database/sql"

func readPrice(row *sql.Row) (int, error) {
	var price sql.NullInt64
	err := row.Scan(&price)
	return int(price.Int64), err
}
