//go:build !fixed

package main

import "google.golang.org/protobuf/types/known/wrapperspb"

// The bug: an order with no price is a nil pointer.
func describe(price *int) *wrapperspb.Int32Value { return wrapperspb.Int32(int32(*price)) }
