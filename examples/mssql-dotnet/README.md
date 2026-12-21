# SQL Server .NET example

An ASP.NET Core service that reads and writes `orders` in SQL Server. Order 2 has a negative total, so `Reproit.Assert` records a capture while the response stays 200. Needs .NET 8 and Docker.

| Route | Path in the app |
|---|---|
| `GET /orders/{id}` | `Microsoft.Data.SqlClient`, one tagged parameterized query (an `sp_executesql` RPC) |
| `GET /ef/orders/{id}` | EF Core with `ReproitCommandInterceptor` |
| `POST /ef/orders` | EF Core `SaveChangesAsync` with body `{"id":3,"customer":"cy","totalCents":100}` (a batched INSERT in an implicit transaction) |

The app reads an ADO.NET connection string from `MSSQL_URL`. The proxy changes only the host and port in `Server=host,port`. The default env name for SQL Server is `[env] mssql = "MSSQL_URL"`. `SEED=1` creates the `shop` database and fills the table at startup. Leave it unset in replay.

```sh
dotnet build
docker run -d --name orders-mssql -e ACCEPT_EULA=Y -e MSSQL_SA_PASSWORD=Reproit_Pw1 -p 127.0.0.1:14331:1433 mcr.microsoft.com/mssql/server:2022-latest
export MSSQL_URL='Server=127.0.0.1,14331;Database=shop;User Id=sa;Password=Reproit_Pw1;Encrypt=False;TrustServerCertificate=True' PORT=3004
reproit init -- dotnet run --no-build
SEED=1 reproit proxy -- dotnet run --no-build & sleep 20   # record, SQL Server needs time to start
curl localhost:3004/orders/2   # 200, and a capture is written
curl localhost:3004/ef/orders/2
curl -X POST localhost:3004/ef/orders -H 'content-type: application/json' -d '{"id":3,"customer":"cy","totalCents":100}'
kill %1; docker rm -f orders-mssql   # stop the app and every dependency
reproit list   # copy the capture <id>
reproit <id>   # replays offline: still_fails
```

`reproit init` writes `.reproit/config.toml`. The parts that matter for this app:

```toml
[app]
command = ["dotnet", "run", "--no-build"]

[env]
mssql = "MSSQL_URL"
```

SDK setup and hooks: [docs/sdks.md](../../docs/sdks.md).
