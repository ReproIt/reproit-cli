# Java example

A Spring Boot service with `GET /orders/{id}`. Order 2 has a negative total, so `Reproit.assertCondition` records a capture while the response stays 200. Needs Java 17, Maven, and Docker.

```sh
mvn -f ../../sdk/java/pom.xml install -DskipTests   # only until the SDK is on Maven Central
mvn package
docker run -d --name orders-db -e POSTGRES_PASSWORD=secret -e POSTGRES_DB=shop -p 5433:5432 postgres:17
until docker exec orders-db pg_isready -q -h 127.0.0.1; do sleep 1; done
docker exec orders-db psql -U postgres shop -c "CREATE TABLE orders (id int PRIMARY KEY, total_cents int NOT NULL); INSERT INTO orders VALUES (1, 4900), (2, -500)"
export DATABASE_URL=postgres://postgres:secret@127.0.0.1:5433/shop PORT=3003
reproit init -- java -jar target/orders.jar
reproit proxy -- java -jar target/orders.jar & sleep 10   # record
curl localhost:3003/orders/2   # 200, and a capture is written
kill %1; docker rm -f orders-db   # stop the app and every dependency
reproit list   # copy the capture <id>
reproit <id>   # replays offline: still_fails
```

Fix it: add this line above the `Reproit.assertCondition` call in `App.java`, run `mvn package`, then replay and keep it.

```java
        if (total < 0) return ResponseEntity.unprocessableEntity().build();
```

```sh
reproit <id>   # fixed
reproit keep <id> --name negative-total
reproit check   # PASS, or REGRESSION if you undo the fix
```

SDK setup and hooks: [docs/sdks.md](../../docs/sdks.md).
