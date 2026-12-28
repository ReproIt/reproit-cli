package com.reproit.rabbit;

import com.rabbitmq.client.AMQP;
import com.rabbitmq.client.MessageProperties;
import com.reproit.Reproit;
import java.util.HashMap;
import java.util.Map;

/** Tags a RabbitMQ publish with the operation that sends it. */
public final class ReproitRabbit {
    private ReproitRabbit() {}

    /**
     * The properties for {@code basicPublish}, with the header {@code reproit-op} inside an
     * operation. {@code null} properties are the default ones.
     */
    public static AMQP.BasicProperties tag(AMQP.BasicProperties properties) {
        String op = Reproit.currentOp();
        if (op == null) {
            return properties;
        }
        AMQP.BasicProperties base = properties == null ? MessageProperties.MINIMAL_BASIC
                : properties;
        Map<String, Object> headers = new HashMap<>();
        if (base.getHeaders() != null) {
            headers.putAll(base.getHeaders());
        }
        headers.put("reproit-op", op);
        return base.builder().headers(headers).build();
    }
}
