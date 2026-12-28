package com.reproit.jdbc;

import com.reproit.Reproit;

// The tag goes in front of the whole statement, so it cannot land in a literal, a dollar-quoted
// string, a quoted name, or another comment.
final class SqlTag {
    private SqlTag() {}

    static String apply(String sql, String op) {
        if (op == null || sql == null || sql.startsWith("/*reproit:")) {
            return sql;
        }
        // Drivers read the JDBC escape `{call f(?)}` only when the text starts with the brace,
        // so it goes unchanged.
        if (sql.stripLeading().startsWith("{")) {
            return sql;
        }
        return Reproit.tagSql(sql);
    }
}
