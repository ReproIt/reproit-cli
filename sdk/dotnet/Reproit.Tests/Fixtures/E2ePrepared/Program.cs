using Npgsql;
using ReproitSdk;

// Statements that Npgsql prepares in one request and runs in later ones, on one connection.
var builder = WebApplication.CreateBuilder(args);
builder.Services.AddReproit();

var pgUri = new Uri(Environment.GetEnvironmentVariable("DATABASE_URL")!);
var login = pgUri.UserInfo.Split(':');
var db = NpgsqlDataSource.Create(new NpgsqlConnectionStringBuilder
{
    Host = pgUri.Host,
    Port = pgUri.Port,
    Username = login[0],
    Password = login[1],
    Database = pgUri.AbsolutePath.TrimStart('/'),
    MaxPoolSize = 1,
    MaxAutoPrepare = 20,
    AutoPrepareMinUsages = 2,
});

var app = builder.Build();
app.UseReproit();

const string Select = "SELECT id, item, price_cents, 'eur' AS currency FROM orders WHERE id = $1";

static async Task<IResult> Price(NpgsqlDataReader rows)
{
    await rows.ReadAsync();
    var price = rows.GetInt32(2);
    return Results.Json(new { item = rows.GetString(rows.GetOrdinal("item")), price });
}

async Task<IResult> Query(string sql, int id, bool prepare)
{
    await using var connection = await db.OpenConnectionAsync();
    await using var cmd = new NpgsqlCommand(sql, connection) { Parameters = { new() { Value = id } } };
    if (prepare)
        await cmd.PrepareAsync();
    await using var rows = await cmd.ExecuteReaderAsync();
    return await Price(rows);
}

app.MapGet("/untagged/{id:int}", (int id) => Query(Select, id, prepare: false));
app.MapGet("/tagged/{id:int}", (int id) => Query(Reproit.TagSql(Select + " /* t */"), id, prepare: false));
app.MapGet("/explicit/{id:int}", (int id) => Query(Select + " AND item <> 'x'", id, prepare: true));
app.MapGet("/batch/{id:int}", async (int id) =>
{
    await using var batch = db.CreateBatch();
    batch.BatchCommands.Add(new("UPDATE orders SET seen = seen + 1 WHERE id = $1") { Parameters = { new() { Value = id } } });
    batch.BatchCommands.Add(new(Select + " LIMIT 1") { Parameters = { new() { Value = id } } });
    await using var rows = await batch.ExecuteReaderAsync();
    return await Price(rows);
});

app.Run($"http://127.0.0.1:{Environment.GetEnvironmentVariable("PORT")}");
