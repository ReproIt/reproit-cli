package reproitpgx

import (
	"context"
	"net"
	"reflect"
	"strings"
	"sync"
	"sync/atomic"
	"testing"

	reproit "github.com/ReproIt/reproit-cli/sdk/go"
	"github.com/ReproIt/reproit-cli/sdk/go/internal/fakeengine"
	"github.com/jackc/pgx/v5/pgproto3"
	"github.com/jackc/pgx/v5/pgtype"
	"github.com/jackc/pgx/v5/pgxpool"
)

// server is a Postgres that takes each statement and notes each message that it gets. A statement
// that starts with "select" has one int4 column and no row. It also counts the writes of the
// client, to tell what goes in one packet.
type server struct {
	addr   string
	writes atomic.Int64

	mu  sync.Mutex
	log []string
}

func startServer(t *testing.T) *server {
	t.Helper()
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = l.Close() })
	s := &server{addr: l.Addr().String()}
	go func() {
		for {
			c, err := l.Accept()
			if err != nil {
				return
			}
			go s.serve(c)
		}
	}()
	return s
}

func (s *server) note(line string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.log = append(s.log, line)
}

// take returns the messages since the last call, and resets the count of writes.
func (s *server) take() []string {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := s.log
	s.log = nil
	s.writes.Store(0)
	return out
}

func (s *server) serve(c net.Conn) {
	defer c.Close()
	b := pgproto3.NewBackend(c, c)
	if _, err := b.ReceiveStartupMessage(); err != nil {
		return
	}
	b.Send(&pgproto3.AuthenticationOk{})
	for name, value := range map[string]string{
		"standard_conforming_strings": "on", "client_encoding": "UTF8"} {
		b.Send(&pgproto3.ParameterStatus{Name: name, Value: value})
	}
	b.Send(&pgproto3.BackendKeyData{ProcessID: 1, SecretKey: []byte{0, 0, 0, 1}})
	status, statements := byte('I'), map[string]string{}
	b.Send(&pgproto3.ReadyForQuery{TxStatus: status})
	for b.Flush() == nil {
		msg, err := b.Receive()
		if err != nil {
			return
		}
		switch m := msg.(type) {
		case *pgproto3.CopyData:
			s.note(strings.TrimPrefix(string(m.Data), "reproit:"))
		case *pgproto3.Query:
			s.note("Query " + m.String)
			if strings.HasPrefix(m.String, "copy ") {
				s.copyIn(b)
			}
			switch {
			case strings.HasSuffix(m.String, "begin"):
				status = 'T'
			case strings.HasSuffix(m.String, "commit"),
				strings.HasSuffix(m.String, "rollback"):
				status = 'I'
			}
			b.Send(&pgproto3.CommandComplete{CommandTag: []byte("OK")})
			b.Send(&pgproto3.ReadyForQuery{TxStatus: status})
		case *pgproto3.Parse:
			s.note("Parse " + m.Name + "|" + m.Query)
			statements[m.Name] = m.Query
			b.Send(&pgproto3.ParseComplete{})
		case *pgproto3.Describe:
			s.note("Describe " + string(m.ObjectType))
			if m.ObjectType == 'S' {
				n := strings.Count(statements[m.Name], "$")
				oids := make([]uint32, n)
				for i := range oids {
					oids[i] = pgtype.Int4OID
				}
				b.Send(&pgproto3.ParameterDescription{ParameterOIDs: oids})
			}
			if strings.HasPrefix(statements[m.Name], "select") {
				b.Send(&pgproto3.RowDescription{Fields: []pgproto3.FieldDescription{
					{Name: []byte("a"), DataTypeOID: pgtype.Int4OID, DataTypeSize: 4}}})
			} else {
				b.Send(&pgproto3.NoData{})
			}
		case *pgproto3.Bind:
			s.note("Bind " + m.PreparedStatement)
			b.Send(&pgproto3.BindComplete{})
		case *pgproto3.Execute:
			s.note("Execute")
			b.Send(&pgproto3.CommandComplete{CommandTag: []byte("OK")})
		case *pgproto3.Close:
			s.note("Close " + m.Name)
			b.Send(&pgproto3.CloseComplete{})
		case *pgproto3.Sync:
			s.note("Sync")
			b.Send(&pgproto3.ReadyForQuery{TxStatus: status})
		case *pgproto3.Terminate:
			return
		}
	}
}

func (s *server) copyIn(b *pgproto3.Backend) {
	b.Send(&pgproto3.CopyInResponse{OverallFormat: 1, ColumnFormatCodes: []uint16{1}})
	if b.Flush() != nil {
		return
	}
	for {
		msg, err := b.Receive()
		if err != nil {
			return
		}
		if _, done := msg.(*pgproto3.CopyDone); done {
			return
		}
	}
}

type counted struct {
	net.Conn
	writes *atomic.Int64
}

func (c counted) Write(p []byte) (int, error) {
	c.writes.Add(1)
	return c.Conn.Write(p)
}

// record turns the SDK on, with the Postgres proxy at addr.
func record(t *testing.T, proxy string) {
	t.Helper()
	e := fakeengine.Start(t)
	reproit.Configure(e.Addr(), reproit.Record)
	t.Cleanup(func() { reproit.Configure("", reproit.Record) })
	t.Setenv("REPROIT_POSTGRES_PROXY", proxy)
}

// open makes a pool of one connection, so that each statement uses the same one.
func (s *server) open(t *testing.T, options string, set ...func(*pgxpool.Config)) *pgxpool.Pool {
	t.Helper()
	config, err := pgxpool.ParseConfig(
		"postgres://app@" + s.addr + "/shop?sslmode=disable&pool_max_conns=1" + options)
	if err != nil {
		t.Fatal(err)
	}
	config.ConnConfig.DialFunc = func(ctx context.Context, n, a string) (net.Conn, error) {
		c, err := (&net.Dialer{}).DialContext(ctx, n, a)
		return counted{c, &s.writes}, err
	}
	for _, f := range set {
		f(config)
	}
	pool, err := pgxpool.NewWithConfig(t.Context(), config)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(pool.Close)
	return pool
}

// inOp runs fn in a new operation.
func inOp(t *testing.T, fn func(ctx context.Context, op string)) {
	t.Helper()
	err := reproit.RunOp(t.Context(), "j", 1, func(ctx context.Context, _ int) error {
		fn(ctx, reproit.CurrentOp(ctx))
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
}

func (s *server) want(t *testing.T, want ...string) {
	t.Helper()
	if got := s.take(); !reflect.DeepEqual(got, want) {
		t.Errorf("messages\n got %q\nwant %q", got, want)
	}
}

func exec(ctx context.Context, t *testing.T, db DBTX, sql string, args ...any) {
	t.Helper()
	if _, err := db.Exec(ctx, sql, args...); err != nil {
		t.Fatal(err)
	}
}
