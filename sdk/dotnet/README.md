# Reproit

Repro It SDK for .NET 8. It tags each request and database call so a failed request can be replayed offline.

## Install

```sh
dotnet add package Reproit
```

For EF Core, also add `Reproit.EfCore`. It has `ReproitCommandInterceptor`.

## Quickstart (ASP.NET Core)

```csharp
using ReproitSdk;

builder.Services.AddReproit(); // records each request and hooks HttpClient
var app = builder.Build();
app.UseReproit(); // first, before other middleware
```

Start the app with the proxy, with your real servers in the environment:

```sh
DATABASE_URL=postgres://... reproit proxy -- dotnet run
```

Without `REPROIT_CONTROL` set, the SDK does nothing.

## Needs the CLI

This package needs the `reproit` CLI:

```sh
curl -fsSL https://reproit.com/install.sh | sh
```

## More

Docs, examples, and source: https://github.com/ReproIt/reproit-cli

MIT license.
