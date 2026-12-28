module github.com/ReproIt/reproit-cli/sdk/go/reproitredis

go 1.26.0

require (
	github.com/ReproIt/reproit-cli/sdk/go v0.4.8
	github.com/redis/go-redis/v9 v9.24.1
)

require (
	github.com/cespare/xxhash/v2 v2.3.0 // indirect
	go.uber.org/atomic v1.12.0 // indirect
	golang.org/x/sys v0.50.0 // indirect
)

// Builds in a checkout use the SDK next to this module. A module that depends on this one ignores
// the line and uses the tagged version above.
replace github.com/ReproIt/reproit-cli/sdk/go => ../
