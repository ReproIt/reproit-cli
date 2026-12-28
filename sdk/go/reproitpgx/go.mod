module github.com/ReproIt/reproit-cli/sdk/go/reproitpgx

go 1.25.0

require (
	github.com/ReproIt/reproit-cli/sdk/go v0.5.0
	github.com/jackc/pgx/v5 v5.14.1
)

require (
	github.com/jackc/pgpassfile v1.0.0 // indirect
	github.com/jackc/pgservicefile v0.0.0-20240606120523-5a60cdf6a761 // indirect
	github.com/jackc/puddle/v2 v2.2.4 // indirect
	golang.org/x/sync v0.22.0 // indirect
	golang.org/x/text v0.41.0 // indirect
)

// Builds in a checkout use the SDK next to this module. A module that depends on this one ignores
// the line and uses the tagged version above.
replace github.com/ReproIt/reproit-cli/sdk/go => ../
