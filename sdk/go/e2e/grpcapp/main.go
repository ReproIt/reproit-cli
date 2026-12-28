// The gRPC app of the end-to-end test, with a service that needs no generated code.
package main

import (
	"context"
	"log"
	"net"
	"os"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/ReproIt/reproit-cli/sdk/go/reproitgrpc"
	"github.com/ReproIt/reproit-cli/sdk/go/reproitpgx"
	"github.com/jackc/pgx/v5/pgxpool"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/types/known/wrapperspb"
)

func main() {
	ctx := context.Background()
	config, err := pgxpool.ParseConfig(os.Getenv("DATABASE_URL"))
	if err != nil {
		log.Fatal(err)
	}
	reproitpgx.ConfigurePool(config)
	pool, err := pgxpool.NewWithConfig(ctx, config)
	if err != nil {
		log.Fatal(err)
	}
	get := func(ctx context.Context, req any) (any, error) {
		var price *int
		err := reproitpgx.Wrap(pool).QueryRow(ctx, "SELECT price_cents FROM orders WHERE id = $1",
			req.(*wrapperspb.Int32Value).Value).Scan(&price)
		if err != nil {
			return nil, err
		}
		reproit.NewUUID(ctx)
		return describe(price), nil
	}
	recovery := func(
		ctx context.Context, req any, _ *grpc.UnaryServerInfo, next grpc.UnaryHandler,
	) (resp any, err error) {
		defer func() {
			if v := recover(); v != nil {
				err = status.Errorf(codes.Internal, "recovered: %v", v)
			}
		}()
		return next(ctx, req)
	}
	server := grpc.NewServer(
		grpc.ChainUnaryInterceptor(recovery, reproitgrpc.UnaryServerInterceptor()))
	server.RegisterService(&grpc.ServiceDesc{
		ServiceName: "shop.Orders",
		HandlerType: (*any)(nil),
		Methods: []grpc.MethodDesc{{MethodName: "Get", Handler: func(
			_ any, ctx context.Context, decode func(any) error, chain grpc.UnaryServerInterceptor,
		) (any, error) {
			in := new(wrapperspb.Int32Value)
			if err := decode(in); err != nil {
				return nil, err
			}
			return chain(ctx, in, &grpc.UnaryServerInfo{FullMethod: "/shop.Orders/Get"}, get)
		}}},
	}, struct{}{})
	reproitgrpc.Replay(ctx, server)
	listener, err := net.Listen("tcp", "127.0.0.1:"+os.Getenv("PORT"))
	if err != nil {
		log.Fatal(err)
	}
	log.Fatal(server.Serve(listener))
}
