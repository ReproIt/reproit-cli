package com.reproit.lettuce;

import com.reproit.internal.Redis;
import io.lettuce.core.RedisChannelWriter;
import io.lettuce.core.RedisClient;
import io.lettuce.core.RedisURI;
import io.lettuce.core.StatefulRedisConnectionImpl;
import io.lettuce.core.codec.RedisCodec;
import io.lettuce.core.protocol.PushHandler;
import io.lettuce.core.resource.ClientResources;
import java.time.Duration;

/**
 * A Lettuce client whose connections tag each command with the operation that sends it. It covers
 * the sync and async APIs. A reactive command is tagged only when it is subscribed on the thread
 * of the operation. Pub/sub, cluster, and sentinel connections are not tagged.
 */
public final class ReproitRedisClient extends RedisClient {
    private final boolean proxied;

    private ReproitRedisClient(ClientResources resources, RedisURI uri) {
        super(resources, uri);
        this.proxied = Redis.proxied(uri.getHost(), uri.getPort());
    }

    /** As {@link RedisClient#create(RedisURI)}. */
    public static RedisClient create(RedisURI uri) {
        return new ReproitRedisClient(null, uri);
    }

    /** As {@link RedisClient#create(String)}. */
    public static RedisClient create(String uri) {
        return create(RedisURI.create(uri));
    }

    /** As {@link RedisClient#create(ClientResources, RedisURI)}. */
    public static RedisClient create(ClientResources resources, RedisURI uri) {
        return new ReproitRedisClient(resources, uri);
    }

    @Override
    protected <K, V> StatefulRedisConnectionImpl<K, V> newStatefulRedisConnection(
            RedisChannelWriter writer, PushHandler pushes, RedisCodec<K, V> codec,
            Duration timeout) {
        return super.newStatefulRedisConnection(
                proxied ? TaggingWriter.wrap(writer) : writer, pushes, codec, timeout);
    }
}
