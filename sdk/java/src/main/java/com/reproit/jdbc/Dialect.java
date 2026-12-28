package com.reproit.jdbc;

import java.sql.Connection;
import java.sql.SQLException;
import java.sql.Statement;
import java.util.Locale;

// What the wrapper must do for one database server.
enum Dialect {
    POSTGRES,
    SQL_SERVER,
    OTHER;

    static Dialect of(Connection connection) {
        try {
            String product = connection.getMetaData().getDatabaseProductName()
                    .toLowerCase(Locale.ROOT);
            if (product.contains("postgres")) {
                return POSTGRES;
            }
            return product.contains("microsoft sql server") ? SQL_SERVER : OTHER;
        } catch (SQLException | RuntimeException e) {
            return OTHER;
        }
    }

    // A named server statement does not replay, because the tag changes with every operation. The
    // Postgres driver makes one after a few runs, so a tagged statement turns this off.
    void prepared(Statement statement) {
        if (this != POSTGRES) {
            return;
        }
        try {
            Class<?> type = Class.forName("org.postgresql.PGStatement", false,
                    statement.getClass().getClassLoader());
            Object driver = statement.unwrap(type.asSubclass(Object.class));
            type.getMethod("setPrepareThreshold", int.class).invoke(driver, 0);
        } catch (ReflectiveOperationException | SQLException | RuntimeException e) {
            // Another driver for the same server has no such setting.
        }
    }
}
