package reproitgrpc

import (
	"context"
	"io"
	"net"
	"testing"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/ReproIt/reproit-cli/sdk/go/internal/fakeengine"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials/insecure"
	"google.golang.org/grpc/status"
	"google.golang.org/grpc/test/bufconn"
	"google.golang.org/protobuf/types/known/wrapperspb"
)

// orders is a service with no generated code: Get fails for 2, is NotFound for 3, and panics
// for 4. Watch is a stream.
func orders(seen chan<- string) *grpc.ServiceDesc {
	get := func(ctx context.Context, req any) (any, error) {
		seen <- reproit.CurrentOp(ctx)
		switch id := req.(*wrapperspb.Int32Value).Value; id {
		case 2:
			return nil, status.Error(codes.Internal, "broken")
		case 3:
			return nil, status.Error(codes.NotFound, "none")
		case 4:
			panic("kaput")
		default:
			return wrapperspb.String("ok"), nil
		}
	}
	return &grpc.ServiceDesc{
		ServiceName: "shop.Orders",
		HandlerType: (*any)(nil),
		Methods: []grpc.MethodDesc{{MethodName: "Get", Handler: func(
			_ any, ctx context.Context, decode func(any) error, chain grpc.UnaryServerInterceptor,
		) (any, error) {
			in := new(wrapperspb.Int32Value)
			if err := decode(in); err != nil {
				return nil, err
			}
			info := &grpc.UnaryServerInfo{FullMethod: "/shop.Orders/Get"}
			return chain(ctx, in, info, get)
		}}},
		Streams: []grpc.StreamDesc{{StreamName: "Watch", ServerStreams: true,
			Handler: func(_ any, s grpc.ServerStream) error {
				seen <- reproit.CurrentOp(s.Context())
				return s.SendMsg(wrapperspb.String("one"))
			}}},
	}
}

func TestInterceptors(t *testing.T) {
	e := fakeengine.Start(t, func(e *fakeengine.Engine) { e.Capture = true })
	reproit.Configure(e.Addr(), reproit.Record)
	defer reproit.Configure("", reproit.Record)
	seen := make(chan string, 16)
	recovery := func(
		ctx context.Context, req any, _ *grpc.UnaryServerInfo, next grpc.UnaryHandler,
	) (resp any, err error) {
		defer func() {
			if v := recover(); v != nil {
				err = status.Error(codes.Internal, "recovered")
			}
		}()
		return next(ctx, req)
	}
	server := grpc.NewServer(
		grpc.ChainUnaryInterceptor(recovery, UnaryServerInterceptor()),
		grpc.StreamInterceptor(StreamServerInterceptor()))
	server.RegisterService(orders(seen), struct{}{})
	listener := bufconn.Listen(1 << 20)
	go func() { _ = server.Serve(listener) }()
	defer server.Stop()
	cc, err := grpc.NewClient("passthrough:///orders",
		grpc.WithContextDialer(func(ctx context.Context, _ string) (net.Conn, error) {
			return listener.DialContext(ctx)
		}),
		grpc.WithTransportCredentials(insecure.NewCredentials()),
		grpc.WithUnaryInterceptor(UnaryClientInterceptor()),
		grpc.WithStreamInterceptor(StreamClientInterceptor()))
	if err != nil {
		t.Fatal(err)
	}
	defer cc.Close()
	for id, want := range []codes.Code{codes.OK, codes.OK, codes.Internal, codes.NotFound,
		codes.Internal} {
		if id == 0 {
			continue
		}
		reply := new(wrapperspb.StringValue)
		err := cc.Invoke(t.Context(), "/shop.Orders/Get", wrapperspb.Int32(int32(id)), reply)
		if status.Code(err) != want {
			t.Fatal(id, err)
		}
		end := e.Ends(t, id)[id-1]
		op := <-seen
		if op == "" || end["op"] != op {
			t.Fatal("op", op, end)
		}
		wantStatus := []float64{0, 200, 500, 200, 500}[id]
		if fakeengine.At(end, "outcome", "status") != wantStatus {
			t.Fatal(id, end)
		}
	}
	start := e.Of("start")[0]
	if fakeengine.At(start, "req", "method") != "JOB" ||
		fakeengine.At(start, "req", "target") != "/shop.Orders/Get" ||
		fakeengine.At(start, "req", "body", "text") != `"CAE="` {
		t.Fatal(start)
	}
	stream, err := cc.NewStream(t.Context(), &grpc.StreamDesc{ServerStreams: true},
		"/shop.Orders/Watch")
	if err != nil {
		t.Fatal(err)
	}
	if err := stream.CloseSend(); err != nil {
		t.Fatal(err)
	}
	for err == nil {
		err = stream.RecvMsg(new(wrapperspb.StringValue))
	}
	if err != io.EOF || <-seen == "" || e.Of("skip")[0]["target"] != "/shop.Orders/Watch" {
		t.Fatal(err, e.Of("skip"))
	}
}

func TestReplayRunsTheRecordedMessage(t *testing.T) {
	e := fakeengine.Start(t, func(e *fakeengine.Engine) {
		e.Replay, e.Payload = true, `"CAI="`
	})
	reproit.Configure(e.Addr(), reproit.Replay)
	defer reproit.Configure("", reproit.Record)
	t.Setenv("REPROIT_REPLAY_OP", "op-1")
	seen := make(chan string, 1)
	server := grpc.NewServer(grpc.UnaryInterceptor(UnaryServerInterceptor()))
	server.RegisterService(orders(seen), struct{}{})
	// Replay exits the process, so the test runs the same job with Run.
	t.Setenv("REPROIT_REPLAY_JOB", "shop.Orders/Get")
	job := reproit.NewJob("shop.Orders/Get",
		func(ctx context.Context, payload []byte, meta reproit.JobMeta) ([]byte, error) {
			return invoke(ctx, server, "/shop.Orders/Get", payload, meta)
		})
	_, err := job.Run(t.Context(), nil, nil)
	if status.Code(err) != codes.Internal {
		t.Fatal(err)
	}
	if op := <-seen; op != "op-1" {
		t.Fatal("the handler ran in", op)
	}
	end := e.Ends(t, 1)[0]
	if end["op"] != "op-1" || fakeengine.At(end, "outcome", "status") != 500.0 {
		t.Fatal(end)
	}
}

func TestOutgoingTargets(t *testing.T) {
	// Outside an op nothing changes.
	for _, target := range []string{"orders:50051", "dns:///orders", "passthrough:///x"} {
		if ctx := context.Background(); outgoing(ctx, target) != ctx {
			t.Fatal(target)
		}
	}
}
