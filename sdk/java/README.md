# Repro It SDK for Java

`com.reproit:reproit` records a failing request behind the `reproit` proxies and replays it offline.

It needs Java 17 or later. It has no required dependency. The servlet, gRPC, Redis, Kafka, and RabbitMQ helpers use the library that your app already has.

## Setup

```java
// The first filter, for REQUEST and ASYNC dispatches.
new com.reproit.servlet.ReproitFilter();
// Around the connection pool.
new com.reproit.jdbc.ReproitDataSource(pool);
// For outbound calls.
com.reproit.http.ReproitHttpClient.wrap(com.reproit.http.ReproitHttp.newBuilder().build());
```

The full guide and the limits are in [docs/sdks.md](../../docs/sdks.md). A working app is in [examples/java](../../examples/java).

## Build and test

```sh
mvn -B verify -DexcludedGroups=e2e,livedb   # no other program needed
cargo build -p reproit-cli                  # in the repository root
mvn -B verify                               # adds end-to-end tests: needs initdb, pg_ctl, psql, redis-server
```

- `-Dtest.jvm=/path/to/java21/bin/java` runs the tests on a newer Java, with virtual threads.
- `-Dtomcat.version=11.0.2` runs the container tests on Tomcat 11.
- `mvn -B test -DexcludedGroups=e2e` runs the database tests. Set `REPROIT_TEST_PG_URL`, `REPROIT_TEST_MYSQL_URL`, and `REPROIT_TEST_MSSQL_URL` to JDBC URLs with a login. The URL for Postgres needs `escapeSyntaxCallMode=callIfNoReturn`.

## License

MIT
