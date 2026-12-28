package com.reproit.kafka;

import com.reproit.Reproit;
import java.nio.charset.StandardCharsets;
import java.util.Map;
import org.apache.kafka.clients.producer.ProducerInterceptor;
import org.apache.kafka.clients.producer.ProducerRecord;
import org.apache.kafka.clients.producer.RecordMetadata;
import org.apache.kafka.common.header.Headers;
import org.apache.kafka.common.header.internals.RecordHeaders;

/**
 * Tags each record with the operation that sends it, in the header {@code reproit-op}. Set
 * {@code interceptor.classes} to this class.
 */
public final class ReproitProducerInterceptor<K, V> implements ProducerInterceptor<K, V> {
    private static final String HEADER = "reproit-op";

    @Override
    public ProducerRecord<K, V> onSend(ProducerRecord<K, V> record) {
        String op = Reproit.currentOp();
        if (op == null) {
            return record;
        }
        // A copy, because a record that was sent once has read-only headers.
        Headers headers = new RecordHeaders(record.headers().toArray());
        headers.remove(HEADER);
        headers.add(HEADER, op.getBytes(StandardCharsets.US_ASCII));
        return new ProducerRecord<>(record.topic(), record.partition(), record.timestamp(),
                record.key(), record.value(), headers);
    }

    @Override
    public void onAcknowledgement(RecordMetadata metadata, Exception exception) {
        // Nothing to do.
    }

    @Override
    public void close() {
        // Nothing to close.
    }

    @Override
    public void configure(Map<String, ?> configs) {
        // Nothing to configure.
    }
}
