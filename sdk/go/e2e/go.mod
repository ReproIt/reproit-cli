// The end-to-end tests of the Go SDK. They are a module of their own, so that their drivers are
// not in the module graph of the SDK, and so that a run without a `reproit` binary leaves them out.
module github.com/ReproIt/reproit-cli/sdk/go/e2e

go 1.26.0

require (
	github.com/ReproIt/reproit-cli/sdk/go v0.5.1
	github.com/ReproIt/reproit-cli/sdk/go/reproitgrpc v0.5.1
	github.com/ReproIt/reproit-cli/sdk/go/reproitpgx v0.5.1
	github.com/ReproIt/reproit-cli/sdk/go/reproitredis v0.5.1
	github.com/jackc/pgx/v5 v5.14.1
	github.com/redis/go-redis/v9 v9.24.1
	google.golang.org/grpc v1.86.0
	google.golang.org/protobuf v1.36.12
)

require (
	github.com/cespare/xxhash/v2 v2.3.0 // indirect
	github.com/jackc/pgpassfile v1.0.0 // indirect
	github.com/jackc/pgservicefile v0.0.0-20240606120523-5a60cdf6a761 // indirect
	github.com/jackc/puddle/v2 v2.2.4 // indirect
	go.uber.org/atomic v1.12.0 // indirect
	golang.org/x/net v0.60.0 // indirect
	golang.org/x/sync v0.23.0 // indirect
	golang.org/x/sys v0.50.0 // indirect
	golang.org/x/text v0.42.0 // indirect
	google.golang.org/genproto/googleapis/rpc v0.0.0-20260921155816-b14227669459 // indirect
)

replace (
	github.com/ReproIt/reproit-cli/sdk/go => ../
	github.com/ReproIt/reproit-cli/sdk/go/reproitgrpc => ../reproitgrpc
	github.com/ReproIt/reproit-cli/sdk/go/reproitpgx => ../reproitpgx
	github.com/ReproIt/reproit-cli/sdk/go/reproitredis => ../reproitredis
)
