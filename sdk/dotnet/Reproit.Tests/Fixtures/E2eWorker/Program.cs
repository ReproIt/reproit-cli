// A queue worker: it drains a Redis list and prices one order per message.
using System.Text.Json;
using Npgsql;
using ReproitSdk;
using StackExchange.Redis;

static async Task<IDatabase> ConnectAsync(string variable)
{
    var uri = new Uri(Environment.GetEnvironmentVariable(variable)!);
    var redis = await ConnectionMultiplexer.ConnectAsync(new ConfigurationOptions
    {
        EndPoints = { { uri.Host, uri.Port } },
        SetClientLibrary = false,
        ClientName = "e2e",
        TieBreaker = "",
        CommandMap = CommandMap.Create(["INFO", "CONFIG", "CLUSTER", "SUBSCRIBE", "ECHO", "SET"], available: false),
    });
    return redis.GetDatabase();
}

var discounts = new Lazy<Task<IDatabase>>(() => ConnectAsync("REDIS_URL"));

ReproitJob.Register<Order, int>("price-order", async (order, metadata) =>
{
    var pg = new Uri(Environment.GetEnvironmentVariable("DATABASE_URL")!);
    var login = pg.UserInfo.Split(':');
    await using var db = NpgsqlDataSource.Create(new NpgsqlConnectionStringBuilder
    {
        Host = pg.Host,
        Port = pg.Port,
        Username = login[0],
        Password = login[1],
        Database = pg.AbsolutePath.TrimStart('/'),
    });
    await using var cmd = db.CreateCommand(Reproit.TagSql("SELECT price_cents FROM orders WHERE id = $1"));
    cmd.Parameters.Add(new NpgsqlParameter { Value = order.Id });
    await using var rows = await cmd.ExecuteReaderAsync();
    await rows.ReadAsync();
    var discount = (int?)await (await discounts.Value).StringGetAsync($"discount:{order.Id}") ?? 0;
    var price = rows.GetInt32(0);
    Console.WriteLine($"priced {metadata["message"]}");
    return price - discount;
});

await ReproitJob.ReplayAsync();

// The queue has its own variable, so the recorder leaves it alone and replay has no queue.
var queue = await ConnectAsync("QUEUE_URL");
while ((string?)await queue.ListLeftPopAsync("orders") is { } text)
{
    var message = JsonSerializer.Deserialize<Message>(text)!;
    try
    {
        await ReproitJob.RunAsync("price-order", new Order(message.Order), [KeyValuePair.Create("message", message.Id)]);
    }
    catch (Exception ex)
    {
        Console.Error.WriteLine($"{message.Id} failed: {ex.Message}");
    }
}

internal sealed record Order(int Id);
internal sealed record Message(string Id, int Order);
