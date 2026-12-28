package reproitgrpc

import (
	"context"
	"fmt"
	"net"
	"os"
	"slices"
	"strings"
	"sync/atomic"
	"unicode/utf8"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials/insecure"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
	"google.golang.org/grpc/test/bufconn"
	"google.golang.org/protobuf/proto"
)

// The replay of `reproit` sends HTTP/1.1, which a gRPC server does not take. So a unary call is
// recorded as a job, whose name is the method and whose payload is the request message. Replay
// sends the message to the server of the app over a connection in memory.

// replaying holds the call that Replay makes, so that the interceptor can attach its operation.
var replaying atomic.Pointer[replayCall]

type replayCall struct {
	ctx    context.Context // holds the operation
	method string          // the full method, with the leading slash
	err    error           // what the handler returned
	panic  any             // what it panicked with
}

// run calls the handler of the replayed call. It keeps a panic, so that the job raises it again
// with the same value, also when the server has a recovery interceptor or none.
func (r *replayCall) run(
	ctx context.Context, req any, handler grpc.UnaryHandler,
) (resp any, err error) {
	defer func() {
		if v := recover(); v != nil {
			r.panic, resp, err = v, nil, status.Error(codes.Internal, "the handler panicked")
		}
	}()
	resp, r.err = handler(ctx, req)
	return resp, r.err
}

// serverFault reports whether err is a failure of the server, as a 5xx status is for HTTP. A code
// such as NotFound or InvalidArgument is an answer.
func serverFault(err error) bool {
	switch status.Code(err) {
	case codes.Unknown, codes.DeadlineExceeded, codes.Unimplemented, codes.Internal,
		codes.Unavailable, codes.DataLoss:
		return true
	}
	return false
}

// incoming is the metadata of a call without the headers that gRPC sets itself.
func incoming(md metadata.MD) reproit.JobMeta {
	meta := reproit.JobMeta{}
	for name, values := range md {
		if strings.HasPrefix(name, ":") || strings.HasPrefix(name, "grpc-") ||
			strings.HasPrefix(name, "x-reproit-") || name == "content-type" ||
			name == "user-agent" {
			continue
		}
		if v := strings.Join(values, ","); utf8.ValidString(v) {
			meta[name] = v
		}
	}
	return meta
}

func first(md metadata.MD, name string) string {
	if v := md.Get(name); len(v) > 0 {
		return v[0]
	}
	return ""
}

// UnaryServerInterceptor records each unary call as one operation. A handler error with a server
// fault code, and a panic, make a capture. Call Replay before Serve, so that captures replay.
//
// The interceptor records the panic and raises it again, so put your recovery interceptor before
// it in the chain.
func UnaryServerInterceptor() grpc.UnaryServerInterceptor {
	return func(
		ctx context.Context, req any, info *grpc.UnaryServerInfo, handler grpc.UnaryHandler,
	) (any, error) {
		if !reproit.Active() || reproit.CurrentOp(ctx) != "" {
			return handler(ctx, req)
		}
		if r := replaying.Load(); r != nil && r.method == info.FullMethod {
			return r.run(reproit.AttachOp(ctx, r.ctx), req, handler)
		}
		message, ok := req.(proto.Message)
		if !ok {
			return handler(ctx, req)
		}
		payload, marshalErr := proto.MarshalOptions{Deterministic: true}.Marshal(message)
		name := strings.TrimPrefix(info.FullMethod, "/")
		if marshalErr != nil {
			ctx, done := reproit.SkipOp(ctx, name)
			resp, err := handler(ctx, req)
			done(err)
			return resp, err
		}
		md, _ := metadata.FromIncomingContext(ctx)
		ctx = reproit.ContextWithRemoteParent(ctx,
			first(md, reproit.TraceHeader), first(md, reproit.ParentHeader))
		var resp any
		var err error
		job := reproit.NewJob(name,
			func(ctx context.Context, _ []byte, _ reproit.JobMeta) ([]byte, error) {
				resp, err = handler(ctx, req)
				if serverFault(err) {
					return nil, err
				}
				if m, ok := resp.(proto.Message); ok && err == nil {
					return proto.Marshal(m)
				}
				return nil, nil
			})
		_, _ = job.Run(ctx, payload, incoming(md))
		return resp, err
	}
}

type serverStream struct {
	grpc.ServerStream
	ctx context.Context
}

func (s serverStream) Context() context.Context { return s.ctx }

// StreamServerInterceptor tags the calls of each stream, so that they never count for another
// operation. A stream writes no capture, because `reproit` cannot replay it.
func StreamServerInterceptor() grpc.StreamServerInterceptor {
	return func(
		srv any, ss grpc.ServerStream, info *grpc.StreamServerInfo, handler grpc.StreamHandler,
	) error {
		ctx, done := reproit.SkipOp(ss.Context(), strings.TrimPrefix(info.FullMethod, "/"))
		if ctx == ss.Context() {
			return handler(srv, ss)
		}
		returned := false
		defer func() {
			if !returned {
				done(fmt.Errorf("the stream handler panicked"))
			}
		}()
		err := handler(srv, serverStream{ss, ctx})
		returned = true
		if !serverFault(err) {
			done(nil)
		} else {
			done(err)
		}
		return err
	}
}

// rawCodec passes recorded message bytes through. Its name keeps the server on its proto codec.
type rawCodec struct{}

func (rawCodec) Name() string { return "proto" }

func (rawCodec) Marshal(v any) ([]byte, error) { return *v.(*[]byte), nil }

func (rawCodec) Unmarshal(data []byte, v any) error {
	*v.(*[]byte) = slices.Clone(data)
	return nil
}

// Replay runs the recorded call of srv in the replay of a gRPC capture, then exits the process.
// In every other case it does nothing. Call it after the services are registered and before
// Serve. The server must use UnaryServerInterceptor.
func Replay(ctx context.Context, srv *grpc.Server) {
	name := os.Getenv("REPROIT_REPLAY_JOB")
	service, method, ok := strings.Cut(name, "/")
	if !ok || !slices.ContainsFunc(srv.GetServiceInfo()[service].Methods,
		func(m grpc.MethodInfo) bool { return m.Name == method && !m.IsServerStream }) {
		return
	}
	reproit.NewJob(name,
		func(ctx context.Context, payload []byte, meta reproit.JobMeta) ([]byte, error) {
			return invoke(ctx, srv, "/"+name, payload, meta)
		}).Replay(ctx)
}

// invoke calls method of srv over a connection in memory and returns what the handler did.
func invoke(
	ctx context.Context, srv *grpc.Server, method string, payload []byte, meta reproit.JobMeta,
) ([]byte, error) {
	listener := bufconn.Listen(1 << 20)
	defer listener.Close()
	go func() { _ = srv.Serve(listener) }()
	defer srv.Stop()
	cc, err := grpc.NewClient("passthrough:///reproit",
		grpc.WithContextDialer(func(ctx context.Context, _ string) (net.Conn, error) {
			return listener.DialContext(ctx)
		}),
		grpc.WithTransportCredentials(insecure.NewCredentials()))
	if err != nil {
		return nil, err
	}
	defer cc.Close()
	call := &replayCall{ctx: ctx, method: method}
	replaying.Store(call)
	defer replaying.Store(nil)
	md := metadata.MD{}
	for k, v := range meta {
		md.Set(k, v)
	}
	var reply []byte
	err = cc.Invoke(metadata.NewOutgoingContext(context.WithoutCancel(ctx), md), method,
		&payload, &reply, grpc.ForceCodec(rawCodec{}),
		grpc.MaxCallRecvMsgSize(64<<20), grpc.MaxCallSendMsgSize(64<<20))
	if call.panic != nil {
		panic(call.panic)
	}
	if call.err != nil {
		err = call.err
	}
	if err != nil && !serverFault(err) {
		err = nil
	}
	return reply, err
}
