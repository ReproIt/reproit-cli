//go:build !fixed

package main

import "database/sql"

// The bug: an order with no price has a NULL, which does not fit an int.
func readPrice(row *sql.Row) (price int, err error) {
	err = row.Scan(&price)
	return price, err
}
