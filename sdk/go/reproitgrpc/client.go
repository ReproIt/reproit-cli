// Package reproitgrpc has the gRPC interceptors of the Repro It SDK.
package reproitgrpc

import (
	"context"
	"net/url"
	"strings"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"google.golang.org/grpc"
	"google.golang.org/grpc/metadata"
)

// outgoing adds the op headers to the metadata of an RPC to target.
func outgoing(ctx context.Context, target string) context.Context {
	// A target is host:port, or a URI such as dns:///host:port. gRPC uses port 443 by default.
	if _, rest, ok := strings.Cut(target, "://"); ok {
		target = rest[strings.IndexByte(rest, '/')+1:]
	}
	headers := reproit.OutboundHeaders(ctx, &url.URL{Scheme: "https", Host: target})
	if headers == nil {
		return ctx
	}
	md, _ := metadata.FromOutgoingContext(ctx)
	md = md.Copy()
	for name, v := range headers {
		md.Set(name, v)
	}
	return metadata.NewOutgoingContext(ctx, md)
}

// UnaryClientInterceptor adds x-reproit-op to each call of an operation, and the trace headers for
// hosts in REPROIT_INTERNAL_HOSTS.
func UnaryClientInterceptor() grpc.UnaryClientInterceptor {
	return func(
		ctx context.Context, method string, req, reply any, cc *grpc.ClientConn,
		invoker grpc.UnaryInvoker, opts ...grpc.CallOption,
	) error {
		return invoker(outgoing(ctx, cc.Target()), method, req, reply, cc, opts...)
	}
}

// StreamClientInterceptor is UnaryClientInterceptor for streams.
func StreamClientInterceptor() grpc.StreamClientInterceptor {
	return func(
		ctx context.Context, desc *grpc.StreamDesc, cc *grpc.ClientConn, method string,
		streamer grpc.Streamer, opts ...grpc.CallOption,
	) (grpc.ClientStream, error) {
		return streamer(outgoing(ctx, cc.Target()), desc, cc, method, opts...)
	}
}
