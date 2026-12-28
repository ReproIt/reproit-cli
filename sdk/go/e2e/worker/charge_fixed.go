//go:build fixed

package main

func charge(price *int, _ string) (int, error) {
	if price == nil {
		return 0, nil
	}
	return *price, nil
}
