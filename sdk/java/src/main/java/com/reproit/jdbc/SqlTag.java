package com.reproit.jdbc;

import com.reproit.Reproit;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

// The tag goes in front of the whole statement, so it cannot land in a literal, a dollar-quoted
// string, a quoted name, or another comment. A JDBC call escape is the exception: no driver reads
// one with text in front of it.
final class SqlTag {
    private static final Pattern CALL =
            Pattern.compile("^\\s*\\{\\s*(\\?\\s*=\\s*)?call\\s+", Pattern.CASE_INSENSITIVE);

    private SqlTag() {}

    static String apply(String sql, String op, Dialect dialect) {
        if (op == null || sql == null || sql.startsWith("/*reproit:")) {
            return sql;
        }
        if (!sql.stripLeading().startsWith("{")) {
            return Reproit.tagSql(sql);
        }
        Matcher call = CALL.matcher(sql);
        if (!call.find() || sql.contains("/*reproit:" + op + "*/")) {
            return sql;
        }
        String tag = "/*reproit:" + op + "*/";
        // The SQL Server driver takes a comment only after the escape, the others only inside.
        return dialect == Dialect.SQL_SERVER
                ? sql + " " + tag
                : sql.substring(0, call.end()) + tag + " " + sql.substring(call.end());
    }
}
