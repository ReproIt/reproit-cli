using Microsoft.Data.SqlClient;
using Microsoft.EntityFrameworkCore;
using ReproitSdk;
using ReproitSdk.EfCore;

var builder = WebApplication.CreateBuilder(args);
builder.Services.AddReproit(); // records each request as one op and hooks every HttpClient
var cs = Environment.GetEnvironmentVariable("MSSQL_URL")!; // ADO.NET: Server=host,port;...
builder.Services.AddDbContext<ShopContext>(o =>
    o.UseSqlServer(cs).AddInterceptors(new ReproitCommandInterceptor()));
var app = builder.Build();
app.UseReproit();

if (Environment.GetEnvironmentVariable("SEED") == "1")
{
    await Seed(cs); // replay never runs this, because SEED is unset there
}

app.MapGet("/orders/{id:int}", async (int id) =>
{
    await using var conn = new SqlConnection(cs);
    await conn.OpenAsync();
    // Reproit.TagSql adds the op ID as a comment. A parameterized query goes out as sp_executesql.
    await using var cmd = new SqlCommand(
        Reproit.TagSql("SELECT id, total_cents FROM orders WHERE id = @id"), conn);
    cmd.Parameters.AddWithValue("@id", id);
    await using var rows = await cmd.ExecuteReaderAsync();
    if (!await rows.ReadAsync())
    {
        return Results.NotFound();
    }
    var total = rows.GetInt32(1);
    // Assert never throws: production keeps its answer, and Repro It keeps the capture.
    Reproit.Assert(total >= 0, $"order {id} has a negative total");
    return Results.Json(new { id, total_cents = total });
});

app.MapGet("/ef/orders/{id:int}", async (int id, ShopContext db) =>
{
    var order = await db.Orders.AsNoTracking().FirstOrDefaultAsync(o => o.Id == id);
    if (order is null)
    {
        return Results.NotFound();
    }
    Reproit.Assert(order.TotalCents >= 0, $"order {id} has a negative total");
    return Results.Json(new { id, total_cents = order.TotalCents });
});

app.MapPost("/ef/orders", async (NewOrder body, ShopContext db) =>
{
    // SaveChanges sends one batched INSERT ... OUTPUT inside an implicit transaction.
    db.Orders.Add(new Order
    {
        Id = body.Id,
        Customer = body.Customer,
        TotalCents = body.TotalCents,
    });
    await db.SaveChangesAsync();
    return Results.Json(new { id = body.Id });
});

app.Run($"http://127.0.0.1:{Environment.GetEnvironmentVariable("PORT")}");

static async Task Seed(string cs)
{
    // The target database may not exist yet, so create it through master first.
    var target = new SqlConnectionStringBuilder(cs);
    var master = new SqlConnectionStringBuilder(cs) { InitialCatalog = "master" };
    await Run(master.ConnectionString, $"IF DB_ID(N'{target.InitialCatalog}') IS NULL " +
        $"CREATE DATABASE [{target.InitialCatalog}]");
    await Run(cs, """
        IF OBJECT_ID(N'orders', N'U') IS NULL
        BEGIN
            CREATE TABLE orders (
                id int NOT NULL PRIMARY KEY,
                customer nvarchar(50) NOT NULL,
                total_cents int NOT NULL);
            INSERT INTO orders (id, customer, total_cents)
            VALUES (1, N'ann', 4900), (2, N'bob', -500);
        END
        """);
}

static async Task Run(string cs, string sql)
{
    await using var conn = new SqlConnection(cs);
    await conn.OpenAsync();
    await using var cmd = new SqlCommand(sql, conn);
    await cmd.ExecuteNonQueryAsync();
}

record NewOrder(int Id, string Customer, int TotalCents);

class Order
{
    public int Id { get; set; }
    public string Customer { get; set; } = "";
    public int TotalCents { get; set; }
}

class ShopContext(DbContextOptions<ShopContext> options) : DbContext(options)
{
    public DbSet<Order> Orders => Set<Order>();

    protected override void OnModelCreating(ModelBuilder model) =>
        model.Entity<Order>(e =>
        {
            e.ToTable("orders");
            e.Property(o => o.Id).HasColumnName("id").ValueGeneratedNever(); // client picks the id
            e.Property(o => o.Customer).HasColumnName("customer").HasMaxLength(50);
            e.Property(o => o.TotalCents).HasColumnName("total_cents");
        });
}
