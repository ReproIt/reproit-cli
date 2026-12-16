using Npgsql;
using ReproitSdk;

var builder = WebApplication.CreateBuilder(args);
builder.Services.AddReproit(); // records each request as one op and hooks every HttpClient
builder.Services.AddHttpClient();
var app = builder.Build();
app.UseReproit();

var db = NpgsqlDataSource.Create(Environment.GetEnvironmentVariable("DATABASE_URL")!);

app.MapGet("/orders/{id:int}", async (int id, IHttpClientFactory http) =>
{
    // Reproit.TagSql adds the op ID as a comment, so replay can answer this query.
    await using var cmd = db.CreateCommand(Reproit.TagSql("SELECT id, total_cents FROM orders WHERE id = @id"));
    cmd.Parameters.AddWithValue("id", id);
    await using var rows = await cmd.ExecuteReaderAsync();
    if (!await rows.ReadAsync())
    {
        return Results.NotFound();
    }
    var total = rows.GetInt32(1);
    // Assert never throws: production keeps its answer, and Repro It keeps the capture.
    Reproit.Assert(total >= 0, $"order {id} has a negative total");
    var tax = await http.CreateClient().GetFromJsonAsync<Rates>($"{Environment.GetEnvironmentVariable("TAX_URL")}/rates");
    return Results.Json(new { id, total_cents = total, rate = tax!.Rate });
});

app.Run($"http://127.0.0.1:{Environment.GetEnvironmentVariable("PORT")}");

internal sealed record Rates(double Rate);
