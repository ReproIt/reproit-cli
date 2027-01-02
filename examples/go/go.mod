module example.com/orders

go 1.27

require (
	github.com/ReproIt/reproit-cli/sdk/go v0.5.2
	github.com/ReproIt/reproit-cli/sdk/go/reproitpgx v0.5.2
	github.com/jackc/pgx/v5 v5.14.1
)

require (
	github.com/jackc/pgpassfile v1.0.0 // indirect
	github.com/jackc/pgservicefile v0.0.0-20240606120523-5a60cdf6a761 // indirect
	github.com/jackc/puddle/v2 v2.2.4 // indirect
	golang.org/x/sync v0.22.0 // indirect
	golang.org/x/text v0.41.0 // indirect
)

// The example builds against the SDK of this checkout. Remove these lines in your own app.
replace (
	github.com/ReproIt/reproit-cli/sdk/go => ../../sdk/go
	github.com/ReproIt/reproit-cli/sdk/go/reproitpgx => ../../sdk/go/reproitpgx
)
