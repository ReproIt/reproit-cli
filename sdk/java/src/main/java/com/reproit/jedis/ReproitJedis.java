package com.reproit.jedis;

import com.reproit.internal.Control;
import org.apache.commons.pool2.PooledObject;
import org.apache.commons.pool2.impl.DefaultPooledObject;
import redis.clients.jedis.Connection;
import redis.clients.jedis.ConnectionFactory;
import redis.clients.jedis.HostAndPort;
import redis.clients.jedis.JedisClientConfig;

/** Jedis connections that tag each command with the operation that sends it. */
public final class ReproitJedis {
    private ReproitJedis() {}

    /** One connection, for {@code new Jedis(connection)}. */
    public static Connection connection(HostAndPort server, JedisClientConfig config) {
        return Control.get().enabled()
                ? new TaggedConnection(server, config) : new Connection(server, config);
    }

    /**
     * The factory of a pool: {@code new JedisPooled(poolConfig, factory)} or
     * {@code new ConnectionPool(factory)}.
     */
    public static ConnectionFactory factory(HostAndPort server, JedisClientConfig config) {
        return new ConnectionFactory(server, config) {
            @Override
            public PooledObject<Connection> makeObject() throws Exception {
                return Control.get().enabled()
                        ? new DefaultPooledObject<>(new TaggedConnection(server, config))
                        : super.makeObject();
            }
        };
    }
}
