package com.reproit.jedis;

import com.reproit.internal.Redis;
import java.nio.charset.StandardCharsets;
import java.util.ArrayDeque;
import java.util.Deque;
import java.util.Locale;
import redis.clients.jedis.CommandArguments;
import redis.clients.jedis.Connection;
import redis.clients.jedis.HostAndPort;
import redis.clients.jedis.JedisClientConfig;
import redis.clients.jedis.commands.ProtocolCommand;
import redis.clients.jedis.exceptions.JedisDataException;

// Sends `REPROIT.OP` before each command of an operation and takes its reply out of the stream.
// One thread uses a Jedis connection at a time.
final class TaggedConnection extends Connection {
    private static final ProtocolCommand TAG =
            () -> Redis.TAG.getBytes(StandardCharsets.US_ASCII);

    // For each reply that is still to come: whether a tag reply comes before it. Null until the
    // constructor of the base class, which already sends commands, is done.
    private Deque<Boolean> replies;
    private boolean transaction;
    private final boolean proxied;

    TaggedConnection(HostAndPort server, JedisClientConfig config) {
        super(server, config);
        proxied = Redis.proxied(server.getHost(), server.getPort());
        replies = new ArrayDeque<>();
    }

    @Override
    public void sendCommand(CommandArguments args) {
        if (replies == null || !proxied) {
            super.sendCommand(args);
            return;
        }
        String name = new String(args.getCommand().getRaw(), StandardCharsets.US_ASCII)
                .toUpperCase(Locale.ROOT);
        String op = transaction ? null : Redis.tagFor(name);
        if (op != null) {
            super.sendCommand(new CommandArguments(TAG).add(op));
        }
        super.sendCommand(args);
        replies.add(op != null);
        if (name.equals("MULTI")) {
            transaction = true;
        } else if (name.equals("EXEC") || name.equals("DISCARD")) {
            transaction = false;
        }
    }

    // Every reply comes through this method, in Jedis 5 to 8. The parser below it changed its
    // parameters in Jedis 8, so it is no place to hook.
    @Override
    protected Object readProtocolWithCheckingBroken() {
        if (replies != null && Boolean.TRUE.equals(replies.poll())) {
            try {
                super.readProtocolWithCheckingBroken();
            } catch (JedisDataException refused) {
                // The server does not know the tag. The reply of the command comes next.
            }
        }
        return super.readProtocolWithCheckingBroken();
    }

    // A new socket has no pending reply.
    @Override
    public void disconnect() {
        if (replies != null) {
            replies.clear();
            transaction = false;
        }
        super.disconnect();
    }
}
