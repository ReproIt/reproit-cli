package com.reproit.jdbc;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertTrue;

import com.reproit.FakeEngine;
import com.reproit.Ops;
import com.reproit.Reproit;
import com.zaxxer.hikari.HikariConfig;
import com.zaxxer.hikari.HikariDataSource;
import java.sql.CallableStatement;
import java.sql.Connection;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.sql.Statement;
import java.sql.Types;
import java.util.ArrayList;
import java.util.List;
import java.util.UUID;
import org.junit.jupiter.api.Tag;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.EnumSource;

/**
 * The wrapper with real drivers and servers. Set {@code REPROIT_TEST_PG_URL},
 * {@code REPROIT_TEST_MYSQL_URL}, and {@code REPROIT_TEST_MSSQL_URL} to JDBC URLs with the login
 * in them. Each statement asks the server for its own text, so the tag is seen as it arrives.
 */
@Tag("livedb")
@Timeout(120)
class JdbcLiveTest {
    enum Server {
        PG("SELECT current_query() || ?", "SELECT current_query()",
                "CREATE OR REPLACE PROCEDURE reproit_twice(IN x int, INOUT y text) "
                        + "LANGUAGE plpgsql AS $$ BEGIN y := (x * 2)::text; END $$"),
        MYSQL("SELECT CONCAT(info, ?) FROM information_schema.processlist "
                + "WHERE id = connection_id()",
                "SELECT info FROM information_schema.processlist WHERE id = connection_id()",
                "CREATE PROCEDURE reproit_twice(IN x int, OUT y varchar(20)) SET y = x * 2"),
        MSSQL("SELECT t.text + ? FROM sys.dm_exec_requests r CROSS APPLY "
                + "sys.dm_exec_sql_text(r.sql_handle) t WHERE r.session_id = @@SPID",
                "SELECT t.text FROM sys.dm_exec_requests r CROSS APPLY "
                        + "sys.dm_exec_sql_text(r.sql_handle) t WHERE r.session_id = @@SPID",
                "CREATE OR ALTER PROCEDURE reproit_twice @x int, @y varchar(20) OUTPUT AS "
                        + "SET @y = CAST(@x * 2 AS varchar(20))");

        final String prepared;
        final String text;
        final String procedure;

        Server(String prepared, String text, String procedure) {
            this.prepared = prepared;
            this.text = text;
            this.procedure = procedure;
        }

        String url() {
            String url = System.getenv("REPROIT_TEST_" + name() + "_URL");
            assertNotNull(url, "set REPROIT_TEST_" + name() + "_URL, or leave out the tag livedb");
            return url;
        }

        HikariDataSource pool() {
            HikariConfig config = new HikariConfig();
            config.setJdbcUrl(url());
            config.setMaximumPoolSize(1);
            return new HikariDataSource(config);
        }
    }

    private static String tag(String op) {
        return "/*reproit:" + op + "*/ ";
    }

    private static String one(ResultSet rows) throws SQLException {
        try (rows) {
            assertTrue(rows.next());
            return rows.getString(1);
        }
    }

    // The text that the server saw holds the tag of this op and no other.
    private static void tagged(String seen) {
        assertTrue(seen.contains(tag(Reproit.currentOp())), seen);
        assertEquals(seen.indexOf("/*reproit:"), seen.lastIndexOf("/*reproit:"), seen);
    }

    @ParameterizedTest
    @EnumSource(Server.class)
    void aStatementIsTaggedForTheOperationThatRunsIt(Server server) throws Exception {
        try (FakeEngine engine = new FakeEngine();
                HikariDataSource pool = server.pool();
                ReproitDataSource source = new ReproitDataSource(pool);
                Connection db = source.getConnection();
                // Made outside any op, as a repository that keeps its statements does.
                PreparedStatement kept = db.prepareStatement(server.prepared)) {
            kept.setString(1, "|a");
            assertTrue(!one(kept.executeQuery()).contains("reproit:"));
            List<String> ops = new ArrayList<>();
            for (int i = 0; i < 4; i++) {
                Ops.inOp(() -> {
                    ops.add(Reproit.currentOp());
                    // More runs than the server prepare threshold of the Postgres driver.
                    for (int run = 0; run < 8; run++) {
                        String seen = one(kept.executeQuery());
                        tagged(seen);
                        assertTrue(seen.endsWith("|a"), seen);
                    }
                    try (Statement plain = db.createStatement()) {
                        tagged(one(plain.executeQuery(server.text)));
                        assertSame(db, plain.getConnection());
                    }
                    try (PreparedStatement own = db.prepareStatement(server.prepared)) {
                        own.setString(1, "|b");
                        for (int run = 0; run < 8; run++) {
                            tagged(one(own.executeQuery()));
                        }
                    }
                    return null;
                });
            }
            assertEquals(4, ops.stream().distinct().count());
            assertTrue(!one(kept.executeQuery()).contains("reproit:"));
            assertTrue(db.isWrapperFor(Connection.class));
            assertNotNull(db.unwrap(Connection.class));
            assertEquals(1, engine.frames("hello").size());
        }
    }

    @ParameterizedTest
    @EnumSource(Server.class)
    void literalsCommentsBatchesAndCallsStayCorrect(Server server) throws Exception {
        String table = "reproit_" + UUID.randomUUID().toString().replace("-", "");
        try (FakeEngine engine = new FakeEngine();
                HikariDataSource pool = server.pool();
                ReproitDataSource source = new ReproitDataSource(pool);
                Connection db = source.getConnection();
                Statement setup = db.createStatement()) {
            setup.execute("CREATE TABLE " + table + " (id int, note varchar(200))");
            if (server == Server.MYSQL) {
                setup.execute("DROP PROCEDURE IF EXISTS reproit_twice");
            }
            setup.execute(server.procedure);
            try (PreparedStatement kept =
                    db.prepareStatement("INSERT INTO " + table + " VALUES (?, ?)")) {
                kept.setInt(1, 1);
                kept.setString(2, "outside");
                kept.addBatch();
                Ops.inOp(() -> {
                    // The batch row from before the op goes with the new statement.
                    kept.setInt(1, 2);
                    kept.setString(2, "inside");
                    kept.addBatch();
                    assertArrayEquals(new int[] {1, 1}, kept.executeBatch());
                    kept.setInt(1, 3);
                    assertEquals(1, kept.executeUpdate());
                    String literal = "'/*reproit:x*/ $$ -- '' /*'";
                    try (Statement batch = db.createStatement()) {
                        batch.addBatch("INSERT INTO " + table + " VALUES (4, " + literal + ")");
                        batch.addBatch(
                                "/* own */ INSERT INTO " + table + " VALUES (5, 'x') -- end");
                        assertArrayEquals(new int[] {1, 1}, batch.executeBatch());
                    }
                    try (CallableStatement call = db.prepareCall("{call reproit_twice(?, ?)}")) {
                        call.setInt(1, 21);
                        call.registerOutParameter(2, Types.VARCHAR);
                        call.execute();
                        assertEquals("42", call.getString(2));
                    }
                    return null;
                });
            }
            try (ResultSet rows =
                    setup.executeQuery("SELECT id, note FROM " + table + " ORDER BY id")) {
                List<String> seen = new ArrayList<>();
                while (rows.next()) {
                    seen.add(rows.getInt(1) + " " + rows.getString(2));
                }
                assertEquals(List.of("1 outside", "2 inside", "3 inside",
                        "4 /*reproit:x*/ $$ -- ' /*", "5 x"), seen);
            }
            setup.execute("DROP TABLE " + table);
        }
    }
}
