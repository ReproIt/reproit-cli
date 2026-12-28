//go:build !fixed

package main

import "errors"

func charge(price *int, _ string) (int, error) {
	if price == nil {
		return 0, errors.New("the order has no price")
	}
	return *price, nil
}
