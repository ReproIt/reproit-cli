package com.reproit.lettuce;

import com.reproit.internal.Redis;
import io.lettuce.core.RedisChannelWriter;
import io.lettuce.core.codec.StringCodec;
import io.lettuce.core.output.StatusOutput;
import io.lettuce.core.protocol.Command;
import io.lettuce.core.protocol.CommandArgs;
import io.lettuce.core.protocol.ProtocolKeyword;
import io.lettuce.core.protocol.RedisCommand;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collection;
import java.util.List;

// Writes `REPROIT.OP` and its command as one batch, so no command of another thread gets between
// them. The calling thread writes, so it has the op.
final class TaggingWriter implements InvocationHandler {
    private static final ProtocolKeyword TAG = new ProtocolKeyword() {
        private final byte[] bytes = Redis.TAG.getBytes(StandardCharsets.US_ASCII);

        @Override
        public byte[] getBytes() {
            return bytes.clone();
        }

        @Override
        public String toString() {
            return Redis.TAG;
        }
    };

    private final RedisChannelWriter target;
    private volatile boolean transaction;

    private TaggingWriter(RedisChannelWriter target) {
        this.target = target;
    }

    static RedisChannelWriter wrap(RedisChannelWriter target) {
        return (RedisChannelWriter) Proxy.newProxyInstance(TaggingWriter.class.getClassLoader(),
                new Class<?>[] {RedisChannelWriter.class}, new TaggingWriter(target));
    }

    @Override
    public Object invoke(Object self, Method method, Object[] args) throws Throwable {
        switch (method.getName()) {
            case "equals":
                return args[0] == self;
            case "hashCode":
                return System.identityHashCode(self);
            case "write":
                return write(method, args[0]);
            default:
                return call(method, args);
        }
    }

    private Object call(Method method, Object[] args) throws Throwable {
        try {
            return method.invoke(target, args);
        } catch (InvocationTargetException e) {
            throw e.getCause();
        }
    }

    @SuppressWarnings({"unchecked", "rawtypes"})
    private Object write(Method method, Object written) throws Throwable {
        boolean single = written instanceof RedisCommand;
        Collection<RedisCommand> commands = single
                ? List.of((RedisCommand) written) : (Collection<RedisCommand>) written;
        List<RedisCommand> batch = new ArrayList<>();
        boolean tagged = false;
        for (RedisCommand command : commands) {
            String name = command.getType().toString();
            String op = transaction ? null : Redis.tagFor(name);
            if (op != null) {
                batch.add(new Command<>(TAG, new StatusOutput<>(StringCodec.UTF8),
                        new CommandArgs<>(StringCodec.UTF8).add(op)));
                tagged = true;
            }
            batch.add(command);
            if (name.equalsIgnoreCase("MULTI")) {
                transaction = true;
            } else if (name.equalsIgnoreCase("EXEC") || name.equalsIgnoreCase("DISCARD")) {
                transaction = false;
            }
        }
        if (!tagged) {
            return call(method, new Object[] {written});
        }
        target.write((Collection) batch);
        return written;
    }
}
