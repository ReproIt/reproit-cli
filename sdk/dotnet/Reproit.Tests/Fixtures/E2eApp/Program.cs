using Npgsql;
using ReproitSdk;
using StackExchange.Redis;

var builder = WebApplication.CreateBuilder(args);
builder.Services.AddReproit();
builder.Services.AddHttpClient();
var app = builder.Build();
app.UseReproit();

var pgUri = new Uri(Environment.GetEnvironmentVariable("DATABASE_URL")!);
var login = pgUri.UserInfo.Split(':');
var db = NpgsqlDataSource.Create(new NpgsqlConnectionStringBuilder
{
    Host = pgUri.Host,
    Port = pgUri.Port,
    Username = login[0],
    Password = login[1],
    Database = pgUri.AbsolutePath.TrimStart('/'),
});

// Only GET and SET-style commands cross the recording proxy: skip the setup chatter that a
// replay without a server could not answer.
var redisUri = new Uri(Environment.GetEnvironmentVariable("REDIS_URL")!);
var redis = await ConnectionMultiplexer.ConnectAsync(new ConfigurationOptions
{
    EndPoints = { { redisUri.Host, redisUri.Port } },
    AbortOnConnectFail = false,
    SetClientLibrary = false,
    ClientName = "e2e",
    TieBreaker = "",
    CommandMap = CommandMap.Create(["INFO", "CONFIG", "CLUSTER", "SUBSCRIBE", "ECHO", "SET"], available: false),
});

app.MapGet("/orders/{id:int}", async (int id, IHttpClientFactory http) =>
{
    var now = Reproit.UtcNow();
    var requestId = Reproit.NewGuid();
    await using var cmd = db.CreateCommand(Reproit.TagSql("SELECT id, item, price_cents FROM orders WHERE id = $1"));
    cmd.Parameters.Add(new NpgsqlParameter { Value = id });
    await using var rows = await cmd.ExecuteReaderAsync();
    if (!await rows.ReadAsync())
    {
        return Results.NotFound();
    }
    var discount = (int?)await redis.GetDatabase().StringGetAsync($"discount:{id}") ?? 0;
    var rates = await http.CreateClient().GetFromJsonAsync<Rates>($"{Environment.GetEnvironmentVariable("MOCK_URL")}/rates");
    var price = rows.GetInt32(2);
    return Results.Json(new { id, item = rows.GetString(1), price_cents = price, discount, rate = rates!.Rate, request_id = requestId, at = now });
});

app.Run($"http://127.0.0.1:{Environment.GetEnvironmentVariable("PORT")}");

internal sealed record Rates(double Rate);
