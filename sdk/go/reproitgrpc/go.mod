module github.com/ReproIt/reproit-cli/sdk/go/reproitgrpc

go 1.26.0

require (
	github.com/ReproIt/reproit-cli/sdk/go v0.5.0
	google.golang.org/grpc v1.86.0
	google.golang.org/protobuf v1.36.12
)

require (
	golang.org/x/net v0.60.0 // indirect
	golang.org/x/sys v0.48.0 // indirect
	golang.org/x/text v0.42.0 // indirect
	google.golang.org/genproto/googleapis/rpc v0.0.0-20260921155816-b14227669459 // indirect
)

// Builds in a checkout use the SDK next to this module. A module that depends on this one ignores
// the line and uses the tagged version above.
replace github.com/ReproIt/reproit-cli/sdk/go => ../
