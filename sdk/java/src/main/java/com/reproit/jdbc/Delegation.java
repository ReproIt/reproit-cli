package com.reproit.jdbc;

import java.lang.reflect.InvocationHandler;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.sql.SQLException;
import java.sql.Wrapper;

// What the connection and statement proxies share.
final class Delegation {
    private Delegation() {}

    static <T> T proxy(Class<T> type, InvocationHandler handler) {
        return type.cast(Proxy.newProxyInstance(
                Delegation.class.getClassLoader(), new Class<?>[] {type}, handler));
    }

    // The call on the real object, with its own exception unchanged.
    static Object call(Object target, Method method, Object[] args) throws Throwable {
        try {
            return method.invoke(target, args);
        } catch (InvocationTargetException e) {
            throw e.getCause();
        }
    }

    // equals, hashCode, unwrap, and isWrapperFor, or null when the method is none of them.
    static Result common(Object self, Wrapper target, Method method, Object[] args)
            throws SQLException {
        switch (method.getName()) {
            case "equals":
                return new Result(args.length == 1 && args[0] == self);
            case "hashCode":
                return new Result(System.identityHashCode(self));
            case "toString":
                return args == null ? new Result("reproit " + target) : null;
            case "unwrap": {
                Class<?> type = (Class<?>) args[0];
                return new Result(type.isInstance(self) ? self : target.unwrap(type));
            }
            case "isWrapperFor": {
                Class<?> type = (Class<?>) args[0];
                return new Result(type.isInstance(self) || target.isWrapperFor(type));
            }
            default:
                return null;
        }
    }

    record Result(Object value) {}
}
