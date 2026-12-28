package reproit

import (
	"context"
	"slices"
	"strings"
)

// MessageHeaderName is the NATS, AMQP, or Kafka header that tags a publish with its operation.
// The proxy leaves the header in the message.
const MessageHeaderName = "reproit-op"

func isOpHeader(name string) bool {
	return strings.EqualFold(name, MessageHeaderName) || strings.EqualFold(name, OpHeader)
}

// TagHeader returns a copy of NATS headers with the operation of ctx. Outside an operation it
// returns h itself.
//
//	msg.Header = reproit.TagHeader(ctx, msg.Header)
func TagHeader[H ~map[string][]string](ctx context.Context, h H) H {
	id := CurrentOp(ctx)
	if id == "" {
		return h
	}
	out := make(H, len(h)+1)
	for name, v := range h {
		if !isOpHeader(name) {
			out[name] = v
		}
	}
	out[MessageHeaderName] = []string{id}
	return out
}

// TagTable returns a copy of AMQP headers with the operation of ctx. Outside an operation it
// returns t itself.
//
//	msg.Headers = reproit.TagTable(ctx, msg.Headers)
func TagTable[M ~map[string]any](ctx context.Context, t M) M {
	id := CurrentOp(ctx)
	if id == "" {
		return t
	}
	out := make(M, len(t)+1)
	for name, v := range t {
		if !isOpHeader(name) {
			out[name] = v
		}
	}
	out[MessageHeaderName] = id
	return out
}

// KafkaHeaders returns a copy of the record headers with the operation of ctx, for the header
// types of kafka-go, franz-go, and confluent-kafka-go.
//
//	msg.Headers = reproit.KafkaHeaders(ctx, msg.Headers)
func KafkaHeaders[H ~struct {
	Key   string
	Value []byte
}](ctx context.Context, headers []H) []H {
	id := CurrentOp(ctx)
	if id == "" {
		return headers
	}
	type plain = struct {
		Key   string
		Value []byte
	}
	out := slices.DeleteFunc(slices.Clone(headers), func(h H) bool {
		return isOpHeader(plain(h).Key)
	})
	return append(out, H(plain{Key: MessageHeaderName, Value: []byte(id)}))
}

// SaramaHeaders is KafkaHeaders for the RecordHeader type of sarama, whose keys are bytes.
func SaramaHeaders[H ~struct {
	Key   []byte
	Value []byte
}](ctx context.Context, headers []H) []H {
	id := CurrentOp(ctx)
	if id == "" {
		return headers
	}
	type plain = struct {
		Key   []byte
		Value []byte
	}
	out := slices.DeleteFunc(slices.Clone(headers), func(h H) bool {
		return isOpHeader(string(plain(h).Key))
	})
	return append(out, H(plain{Key: []byte(MessageHeaderName), Value: []byte(id)}))
}
