# Reproit

Repro It SDK for .NET 8: record a failed request and replay it offline.

## Install

```bash
dotnet add package Reproit
dotnet add package Reproit.EfCore   # EF Core only: ReproitCommandInterceptor
curl -fsSL https://reproit.com/install.sh | sh   # the reproit CLI
```

## Quickstart

```csharp
using ReproitSdk;

var builder = WebApplication.CreateBuilder(args);
builder.Services.AddReproit(); // IHttpClientFactory headers and clock
var app = builder.Build();
app.UseReproit(); // first, before other middleware
app.MapGet("/", () => "ok");
var port = Environment.GetEnvironmentVariable("PORT"); // replay picks a free port
app.Run(port is null ? null : $"http://127.0.0.1:{port}");
```

```bash
export DATABASE_URL=postgres://...    # your real server
reproit init -- dotnet run            # once per project
reproit proxy -- dotnet run           # record
reproit list                          # find the capture id
reproit <id>                          # replay offline
```

Without `REPROIT_CONTROL`, which the proxy sets, the SDK does nothing. Npgsql takes no `postgres://` URL: see [ASP.NET Core and EF Core](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#aspnet-core-and-ef-core) for the conversion and SQL Server.

## Background jobs

```csharp
ReproitJob.Register<Order, Receipt>("charge", async (order, metadata) => await Charge(order));
await ReproitJob.ReplayAsync(); // before the consumer starts
// in the consumer
await ReproitJob.RunAsync("charge", order, new Dictionary<string, string> { ["id"] = messageId });
```

A queue has nothing to deliver offline, so `ReplayAsync` runs the recorded job. A script that calls its job directly uses `ReproitJob.RunAsync("report", payload, handler)`. See [background jobs](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md#background-jobs).

## Links

- [SDK documentation](https://github.com/ReproIt/reproit-cli/blob/main/docs/sdks.md)
- [Examples](https://github.com/ReproIt/reproit-cli/tree/main/examples)
- [Source](https://github.com/ReproIt/reproit-cli)

MIT license.
