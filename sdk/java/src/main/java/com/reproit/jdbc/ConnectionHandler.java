package com.reproit.jdbc;

import java.lang.reflect.InvocationHandler;
import java.lang.reflect.Method;
import java.sql.CallableStatement;
import java.sql.Connection;
import java.sql.PreparedStatement;
import java.sql.Statement;
import java.util.function.Supplier;

// Hands out statements that carry the tag of their operation.
final class ConnectionHandler implements InvocationHandler {
    private final Connection target;
    private final Supplier<Dialect> dialect;

    ConnectionHandler(Connection target, Supplier<Dialect> dialect) {
        this.target = target;
        this.dialect = dialect;
    }

    @Override
    public Object invoke(Object self, Method method, Object[] args) throws Throwable {
        Delegation.Result common = Delegation.common(self, target, method, args);
        if (common != null) {
            return common.value();
        }
        Connection connection = (Connection) self;
        switch (method.getName()) {
            case "createStatement":
                return StatementHandler.plain(Statement.class, connection, dialect.get(),
                        (Statement) Delegation.call(target, method, args));
            case "prepareStatement":
                return StatementHandler.prepared(PreparedStatement.class, connection,
                        dialect.get(), target, method, args);
            case "prepareCall":
                return StatementHandler.prepared(CallableStatement.class, connection,
                        dialect.get(), target, method, args);
            default:
                return Delegation.call(target, method, args);
        }
    }
}
