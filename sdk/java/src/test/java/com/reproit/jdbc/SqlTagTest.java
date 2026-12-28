package com.reproit.jdbc;

import static org.junit.jupiter.api.Assertions.assertEquals;

import com.reproit.FakeEngine;
import com.reproit.Ops;
import com.reproit.Reproit;
import java.util.List;
import org.junit.jupiter.api.Test;

/** The tag never lands inside a literal, a quoted string, or a comment of the app. */
class SqlTagTest {
    @Test
    void theTagGoesInFrontOfHostileSql() throws Exception {
        List<String> hostile = List.of(
                "SELECT '/*reproit:x*/'", "SELECT $$ /* $$", "SELECT $tag$ -- $tag$",
                "-- comment\nSELECT 1", "/* open /* nested */ */ SELECT 1", "SELECT \"a/*\" FROM t",
                "SELECT 1 -- trailing", "SELECT E'\\' /*'", "", "  SELECT 'é\ud83d\ude00'",
                "SELECT '{call x()}'", "[dbo].[a{b]");
        try (FakeEngine engine = new FakeEngine()) {
            Ops.inOp(() -> {
                String tag = "/*reproit:" + Reproit.currentOp() + "*/";
                for (Dialect dialect : Dialect.values()) {
                    for (String sql : hostile) {
                        String tagged = SqlTag.apply(sql, Reproit.currentOp(), dialect);
                        assertEquals(tag + " " + sql, tagged);
                        assertEquals(tagged, SqlTag.apply(tagged, Reproit.currentOp(), dialect));
                    }
                }
                String op = Reproit.currentOp();
                assertEquals("{call " + tag + " f(?, '}')}",
                        SqlTag.apply("{call f(?, '}')}", op, Dialect.POSTGRES));
                assertEquals(" { ? = CALL " + tag + " f}",
                        SqlTag.apply(" { ? = CALL f}", op, Dialect.OTHER));
                assertEquals("{call f(?)} " + tag,
                        SqlTag.apply("{call f(?)}", op, Dialect.SQL_SERVER));
                // Another escape has no place that every driver takes, so it stays as it is.
                assertEquals("{fn now()}", SqlTag.apply("{fn now()}", op, Dialect.OTHER));
                return null;
            });
        }
    }

    @Test
    void aDatabaseUrlGetsItsJdbcForm() {
        assertEquals("jdbc:postgresql://h:5/shop?user=app&password=a%40b%2Bc",
                ReproitDataSource.jdbcUrl("postgres://app:a@b+c@h:5/shop"));
        assertEquals("jdbc:mysql://h/app?ssl=no&user=u",
                ReproitDataSource.jdbcUrl("jdbc:mysql://u@h/app?ssl=no"));
        for (String same : java.util.Arrays.asList("jdbc:postgresql://h/db?user=a", null,
                "Server=h;Database=d", "jdbc:sqlserver://h;user=a")) {
            assertEquals(same, ReproitDataSource.jdbcUrl(same));
        }
    }

    @Test
    void outsideAnOpTheSqlIsUnchanged() {
        assertEquals("SELECT 1", SqlTag.apply("SELECT 1", null, Dialect.OTHER));
        assertEquals(null, SqlTag.apply(null, "op", Dialect.OTHER));
    }
}
