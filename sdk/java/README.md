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

An app that holds a JDBC URL, such as `SPRING_DATASOURCE_URL`, gets a JDBC URL from `reproit` too. Name the variable under `[env]` in `.reproit/config.toml`, for example `database = "SPRING_DATASOURCE_URL"`. The URL of a replay holds no login, so give the user and the password apart from the URL.

At most 8 requests at a time wait for a body that is not all there, because a wait holds a request thread of the server. A request over that limit runs at once and has no capture.

The full guide and the limits are in [docs/sdks.md](../../docs/sdks.md). A working app is in [examples/java](../../examples/java).

## Build and test

```sh
mvn -B verify -DexcludedGroups=e2e,livedb   # no other program needed
cargo build -p reproit-cli                  # in the repository root
mvn -B verify                               # adds end-to-end tests: needs initdb, pg_ctl, psql, redis-server
```

- `-Dtest.jvm=/path/to/java21/bin/java` runs the tests on a newer Java, with virtual threads.
- `-Platest` uses the newest releases of the optional libraries, with Servlet 6.1, Tomcat 11, and Jetty 12.1.
- `-Pboot4` runs the tests on Spring Boot 4.
- `mvn -B test -DexcludedGroups=e2e` runs the database tests. Set `REPROIT_TEST_PG_URL`, `REPROIT_TEST_MYSQL_URL`, and `REPROIT_TEST_MSSQL_URL` to JDBC URLs with a login. The URL for Postgres needs `escapeSyntaxCallMode=callIfNoReturn`.

## Tested versions

| Library | Default build | `-Platest` | `-Pboot4` |
|---|---|---|---|
| Spring Boot | 3.5.16 | 3.5.16 | 4.2.1 |
| Servlet API | 6.0.0 | 6.1.0 | 6.1.0 |
| Tomcat | 10.1.63 | 11.0.30 | 11.0.30 |
| Jetty | 12.0.42 | 12.1.16 | 12.0.42 |
| Undertow | 2.3.27 | 2.3.27 | 2.3.27 |
| HikariCP | 7.1.0 | 7.1.0 | 7.1.0 |
| Jedis | 5.2.0 | 8.1.0 | 5.2.0 |
| Lettuce | 6.5.1 | 7.9.0 | 6.5.1 |
| gRPC | 1.68.2 | 1.86.0 | 1.68.2 |
| Kafka client | 3.9.0 | 4.4.0 | 3.9.0 |
| RabbitMQ client | 5.22.0 | 5.39.0 | 5.22.0 |

The default versions of the Redis, gRPC, Kafka, and RabbitMQ libraries are the oldest that were tested. The container tests also ran on Tomcat 10.1.20, 10.1.31, 10.1.34, 10.1.36, 10.1.50, 10.1.55, 11.0.2, and 11.0.5. The tested database drivers are PostgreSQL 42.7.15, MySQL Connector/J 26.10.0, and SQL Server 13.6.3, with PostgreSQL 17, MySQL 8.4, and SQL Server 2022.

## License

MIT
