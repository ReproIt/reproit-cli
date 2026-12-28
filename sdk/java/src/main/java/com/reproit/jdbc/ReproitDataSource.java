package com.reproit.jdbc;

import com.reproit.internal.Control;
import java.io.Closeable;
import java.io.IOException;
import java.io.PrintWriter;
import java.sql.Connection;
import java.sql.SQLException;
import java.sql.SQLFeatureNotSupportedException;
import java.util.Objects;
import java.util.logging.Logger;
import javax.sql.DataSource;

/**
 * A {@code DataSource} whose statements carry the tag of the operation that runs them. Wrap the
 * pool, not the source below it: {@code new ReproitDataSource(hikariDataSource)}. Without
 * {@code REPROIT_CONTROL} it hands out the connections of the pool unchanged.
 */
public final class ReproitDataSource implements DataSource, Closeable {
    private final DataSource target;
    private volatile Dialect dialect;

    public ReproitDataSource(DataSource target) {
        this.target = Objects.requireNonNull(target);
    }

    /** One connection with the same tags, for code that has no {@code DataSource}. */
    public static Connection wrap(Connection connection) {
        if (!Control.get().enabled() || connection == null) {
            return connection;
        }
        return Delegation.proxy(Connection.class,
                new ConnectionHandler(connection, () -> Dialect.of(connection)));
    }

    private Connection tagged(Connection connection) {
        if (!Control.get().enabled() || connection == null) {
            return connection;
        }
        return Delegation.proxy(Connection.class, new ConnectionHandler(connection, () -> {
            Dialect known = dialect;
            if (known == null) {
                known = Dialect.of(connection);
                dialect = known;
            }
            return known;
        }));
    }

    @Override
    public Connection getConnection() throws SQLException {
        return tagged(target.getConnection());
    }

    @Override
    public Connection getConnection(String username, String password) throws SQLException {
        return tagged(target.getConnection(username, password));
    }

    @Override
    public PrintWriter getLogWriter() throws SQLException {
        return target.getLogWriter();
    }

    @Override
    public void setLogWriter(PrintWriter out) throws SQLException {
        target.setLogWriter(out);
    }

    @Override
    public void setLoginTimeout(int seconds) throws SQLException {
        target.setLoginTimeout(seconds);
    }

    @Override
    public int getLoginTimeout() throws SQLException {
        return target.getLoginTimeout();
    }

    @Override
    public Logger getParentLogger() throws SQLFeatureNotSupportedException {
        return target.getParentLogger();
    }

    @Override
    public <T> T unwrap(Class<T> type) throws SQLException {
        return type.isInstance(this) ? type.cast(this) : target.unwrap(type);
    }

    @Override
    public boolean isWrapperFor(Class<?> type) throws SQLException {
        return type.isInstance(this) || target.isWrapperFor(type);
    }

    /** Closes the pool, when it can be closed. */
    @Override
    public void close() throws IOException {
        if (target instanceof Closeable closeable) {
            closeable.close();
        }
    }
}
