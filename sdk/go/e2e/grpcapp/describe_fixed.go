//go:build fixed

package main

import "google.golang.org/protobuf/types/known/wrapperspb"

func describe(price *int) *wrapperspb.Int32Value {
	if price == nil {
		return wrapperspb.Int32(0)
	}
	return wrapperspb.Int32(int32(*price))
}
