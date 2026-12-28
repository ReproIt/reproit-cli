package com.reproit.jdbc;

import com.reproit.Reproit;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.Method;
import java.sql.Connection;
import java.sql.PreparedStatement;
import java.sql.SQLException;
import java.sql.Statement;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;

/**
 * Tags a statement for the operation that runs it. The text of a prepared statement is fixed when
 * it is prepared, so a statement that another operation runs is prepared again, with the same
 * settings, parameters, and batch.
 */
final class StatementHandler implements InvocationHandler {
    // A call that sets something up, which a new statement needs again.
    private record Setting(Method method, Object[] args) {
        void apply(Statement to) throws Throwable {
            Delegation.call(to, method, args);
        }
    }

    private final Connection connection;
    private final Dialect dialect;
    // Null for a plain statement.
    private final String sql;
    private final Method factory;
    private final Object[] factoryArgs;
    private final Map<String, Setting> settings = new LinkedHashMap<>();
    private final Map<Object, Setting> outputs = new LinkedHashMap<>();
    private Map<Object, Setting> parameters = new LinkedHashMap<>();
    private final List<Map<Object, Setting>> batch = new ArrayList<>();
    private final List<String> plainBatch = new ArrayList<>();
    private final Object raw;
    private Statement target;
    private String tag;
    private boolean executed;

    private StatementHandler(Connection connection, Dialect dialect, Object raw, String sql,
            Method factory, Object[] factoryArgs, Statement target, String tag) {
        this.connection = connection;
        this.dialect = dialect;
        this.raw = raw;
        this.sql = sql;
        this.factory = factory;
        this.factoryArgs = factoryArgs;
        this.target = target;
        this.tag = tag;
    }

    static <T extends Statement> T plain(Class<T> type, Connection connection, Dialect dialect,
            Statement target) {
        return Delegation.proxy(type,
                new StatementHandler(connection, dialect, null, null, null, null, target, null));
    }

    static <T extends PreparedStatement> T prepared(Class<T> type, Connection connection,
            Dialect dialect, Object raw, Method factory, Object[] args) throws Throwable {
        String op = Reproit.currentOp();
        StatementHandler handler = new StatementHandler(connection, dialect, raw,
                (String) args[0], factory, args.clone(), null, op);
        handler.target = handler.prepare(op);
        return Delegation.proxy(type, handler);
    }

    private PreparedStatement prepare(String op) throws Throwable {
        Object[] args = factoryArgs.clone();
        args[0] = SqlTag.apply(sql, op, dialect);
        PreparedStatement statement =
                (PreparedStatement) Delegation.call(raw, factory, args);
        if (op != null) {
            dialect.prepared(statement);
        }
        return statement;
    }

    // Before a run: the statement must carry the tag of the operation of this thread.
    private void retag() throws Throwable {
        String op = Reproit.currentOp();
        // The proxy reads only sp_executesql, which SQL Server uses for the first run.
        boolean again = dialect == Dialect.SQL_SERVER && executed && op != null;
        if ((Objects.equals(op, tag) && !again) || target.isClosed()) {
            return;
        }
        PreparedStatement fresh = prepare(op);
        try {
            for (Setting setting : settings.values()) {
                setting.apply(fresh);
            }
            for (Setting output : outputs.values()) {
                output.apply(fresh);
            }
            for (Map<Object, Setting> row : batch) {
                for (Setting parameter : row.values()) {
                    parameter.apply(fresh);
                }
                fresh.addBatch();
            }
            for (Setting parameter : parameters.values()) {
                parameter.apply(fresh);
            }
        } catch (Throwable t) {
            fresh.close();
            throw t;
        }
        Statement old = target;
        target = fresh;
        tag = op;
        executed = false;
        old.close();
    }

    private void retagPlainBatch() throws SQLException {
        String op = Reproit.currentOp();
        if (plainBatch.isEmpty() || Objects.equals(op, tag)) {
            return;
        }
        target.clearBatch();
        for (String text : plainBatch) {
            target.addBatch(SqlTag.apply(text, op, dialect));
        }
        tag = op;
    }

    @Override
    public Object invoke(Object self, Method method, Object[] args) throws Throwable {
        Delegation.Result common = Delegation.common(self, target, method, args);
        if (common != null) {
            return common.value();
        }
        String name = method.getName();
        int count = args == null ? 0 : args.length;
        if (name.equals("getConnection")) {
            // The driver reports a closed statement with its own error.
            Delegation.call(target, method, args);
            return connection;
        }
        if (name.startsWith("execute")) {
            return execute(method, args);
        }
        if (name.equals("addBatch") && count == 1) {
            String text = (String) args[0];
            retagPlainBatch();
            String op = Reproit.currentOp();
            Object[] tagged = {SqlTag.apply(text, op, dialect)};
            Object result = Delegation.call(target, method, tagged);
            plainBatch.add(text);
            tag = op;
            return result;
        }
        if (sql != null && (name.equals("getMetaData") || name.equals("getParameterMetaData"))) {
            retag();
        }
        Object result = Delegation.call(target, method, args);
        remember(method, name, args, count);
        return result;
    }

    private Object execute(Method method, Object[] args) throws Throwable {
        String name = method.getName();
        boolean batched = name.endsWith("Batch");
        if (args != null && args.length > 0 && args[0] instanceof String text) {
            Object[] tagged = args.clone();
            tagged[0] = SqlTag.apply(text, Reproit.currentOp(), dialect);
            return Delegation.call(target, method, tagged);
        }
        if (sql != null) {
            retag();
        } else if (batched) {
            retagPlainBatch();
        }
        try {
            return Delegation.call(target, method, args);
        } finally {
            executed = true;
            if (batched) {
                batch.clear();
                plainBatch.clear();
            }
        }
    }

    // Only a call that the driver took is kept.
    private void remember(Method method, String name, Object[] args, int count) {
        if (name.equals("addBatch") && count == 0) {
            batch.add(parameters);
            parameters = new LinkedHashMap<>(parameters);
        } else if (name.equals("clearBatch")) {
            batch.clear();
            plainBatch.clear();
        } else if (name.equals("clearParameters")) {
            parameters = new LinkedHashMap<>();
        } else if (name.equals("registerOutParameter")) {
            outputs.put(args[0], new Setting(method, args.clone()));
        } else if (name.startsWith("set") && count >= 2) {
            parameters.put(args[0], new Setting(method, args.clone()));
        } else if (name.startsWith("set") && count == 1 || name.equals("closeOnCompletion")) {
            settings.put(name, new Setting(method, args == null ? null : args.clone()));
        }
    }
}
