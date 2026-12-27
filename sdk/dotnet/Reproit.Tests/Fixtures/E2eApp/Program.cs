using Npgsql;
using ReproitSdk;
using StackExchange.Redis;

var builder = WebApplication.CreateBuilder(args);
builder.Services.AddReproit();
builder.Services.AddHttpClient();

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

var redisUri = new Uri(Environment.GetEnvironmentVariable("REDIS_URL")!);
ConfigurationOptions Redis(string? name = null) =>
    new() { EndPoints = { { redisUri.Host, redisUri.Port } }, AbortOnConnectFail = false, ClientName = name };
var redis = await ConnectionMultiplexer.ConnectAsync(Redis());
builder.Services.AddReproitLease<IDatabase>(
    shared: _ => redis.GetDatabase(),
    connect: async name => (await ConnectionMultiplexer.ConnectAsync(Redis(name))).GetDatabase(),
    command: (cache, command, op) => cache.ExecuteAsync(command, op),
    close: cache => cache.Multiplexer.CloseAsync());

var app = builder.Build();
app.UseReproit();

app.MapGet("/orders/{id:int}", async (int id, IHttpClientFactory http, IDatabase cache) =>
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
    var discount = (int?)await cache.StringGetAsync($"discount:{id}") ?? 0;
    var rates = await http.CreateClient().GetFromJsonAsync<Rates>($"{Environment.GetEnvironmentVariable("MOCK_URL")}/rates");
    var price = rows.GetInt32(2);
    return Results.Json(new { id, item = rows.GetString(1), price_cents = price, discount, rate = rates!.Rate, request_id = requestId, at = now });
});

app.Run($"http://127.0.0.1:{Environment.GetEnvironmentVariable("PORT")}");

internal sealed record Rates(double Rate);
