using System.Diagnostics;
using System.Text.RegularExpressions;

namespace ReproitSdk.Tests;

// Many overlapping requests against the real `reproit proxy`, which lets handlers run before the reply to their
// `start`. Each capture must hold exactly the calls of its own request, and no failure may be dropped.
public sealed class NoWaitE2eTests(Xunit.Abstractions.ITestOutputHelper output)
{
    private const int Requests = 300;
    private const int Concurrency = 10;
    private const int FirstBroken = 100;
    private const int Broken = 20;
    private readonly E2eTests _shell = new(output);

    [Fact]
    public async Task Overlapping_requests_that_do_not_wait_keep_their_own_calls()
    {
        var repo = E2eTests.Repo;
        var missing = E2eTests.Tools.FirstOrDefault(t => _shell.Run("which", [t], repo).Code != 0);
        if (missing is not null)
        {
            output.WriteLine($"SKIPPED: {missing} is not installed");
            return;
        }
        var bin = Environment.GetEnvironmentVariable("REPROIT_BIN") ?? Path.Combine(repo, "target/debug/reproit");
        Assert.True(File.Exists(bin), $"reproit binary not found at {bin}: run `cargo build -p reproit-cli` or set REPROIT_BIN");
        var tmp = _shell.Run("realpath", [Directory.CreateTempSubdirectory("reproit-dotnet-nowait-").FullName], repo).Out.Trim();
        var (svc, script) = (Path.Combine(tmp, "svc"), Path.Combine(repo, "scripts/e2e-services.sh"));
        Process? proxy = null;
        WebApplication? mock = null;
        try
        {
            var started = _shell.Run("bash", [script, "start", svc], repo);
            Assert.Equal(0, started.Code);
            var urls = Regex.Matches(started.Out, @"^(\w+)=(\S+)$", RegexOptions.Multiline)
                .ToDictionary(m => m.Groups[1].Value, m => (string?)m.Groups[2].Value);
            var seed = "CREATE TABLE orders (id int primary key, item text not null, price_cents int); INSERT INTO orders VALUES (8,'desk',4900); "
                + $"INSERT INTO orders SELECT n, 'lamp', NULL FROM generate_series({FirstBroken},{FirstBroken + Broken - 1}) n";
            Assert.Equal(0, _shell.Run("psql", [urls["DATABASE_URL"]!, "-v", "ON_ERROR_STOP=1", "-c", seed], tmp).Code);
            var builder = WebApplication.CreateBuilder();
            builder.Logging.ClearProviders();
            builder.WebHost.UseUrls("http://127.0.0.1:0");
            mock = builder.Build();
            mock.MapGet("/rates", async () =>
            {
                await Task.Delay(20);
                return Results.Json(new { rate = 1.5 });
            });
            await mock.StartAsync();
            var (proj, app) = Build(tmp, repo);
            Assert.Equal(0, _shell.Run(bin, ["init", "--", .. app], proj).Code);
            var config = Path.Combine(proj, ".reproit", "config.toml");
            var text = Regex.Replace(File.ReadAllText(config), @"(?m)^(control|http|postgres|redis) = ""127\.0\.0\.1:\d+""", "$1 = \"127.0.0.1:0\"");
            // Each failure has the same shape, and each one must be captured.
            File.WriteAllText(config, Regex.IsMatch(text, @"(?m)^\[record\]")
                ? Regex.Replace(text, @"(?m)^\[record\]", "[record]\ncooldown_secs = 0") : text + "\n[record]\ncooldown_secs = 0\n");
            var port = E2eTests.FreePort();
            urls["MOCK_URL"] = mock.Urls.First();
            urls["PORT"] = port.ToString(CultureInfo.InvariantCulture);
            proxy = _shell.Start(bin, ["proxy", "--", .. app], proj, urls, out _);
            using var client = new HttpClient { BaseAddress = new Uri($"http://127.0.0.1:{port}") };
            await E2eTests.WaitForPort(proxy, port);
            await SendAsync(client);
            _shell.Run("kill", ["-TERM", proxy.Id.ToString(CultureInfo.InvariantCulture)], proj);
            Assert.True(proxy.WaitForExit(30_000), "reproit proxy did not exit on SIGTERM");
            _shell.Run("bash", [script, "stop", svc], repo);
            AssertOwnCalls(bin, proj);
        }
        finally
        {
            if (proxy is { HasExited: false }) proxy.Kill(true);
            if (mock is not null) await mock.DisposeAsync();
            _shell.Run("bash", [script, "stop", svc], repo);
            Directory.Delete(tmp, true);
        }
    }

    // The example app, which here connects to Postgres before its first request. Else the driver reads the types
    // of the database inside a request, untagged, and the engine then never lets a handler run ahead.
    private (string Project, string[] App) Build(string tmp, string repo)
    {
        var proj = Directory.CreateDirectory(Path.Combine(tmp, "proj")).FullName;
        var example = Path.Combine(repo, "sdk/dotnet/Reproit.Tests/Fixtures/E2eApp");
        File.WriteAllText(Path.Combine(proj, "E2eApp.csproj"), File.ReadAllText(Path.Combine(example, "E2eApp.csproj"))
            .Replace("../../../Reproit/Reproit.csproj", Path.Combine(repo, "sdk/dotnet/Reproit/Reproit.csproj"), StringComparison.Ordinal));
        var source = File.ReadAllText(Path.Combine(example, "Program.cs"));
        var warm = source.Replace("var app = builder.Build();", "await (await db.OpenConnectionAsync()).DisposeAsync();\nvar app = builder.Build();",
            StringComparison.Ordinal);
        Assert.NotEqual(source, warm);
        File.WriteAllText(Path.Combine(proj, "Program.cs"), warm);
        var built = _shell.Run(E2eTests.Dotnet, ["build", proj, "-nologo", "-o", Path.Combine(proj, "out")], proj);
        Assert.True(built.Code == 0, built.Out);
        return (proj, [E2eTests.Dotnet, Path.Combine(proj, "out", "E2eApp.dll")]);
    }

    // Every 15th request fails, each one for an order of its own.
    private static async Task SendAsync(HttpClient client)
    {
        using var slots = new SemaphoreSlim(Concurrency);
        await Task.WhenAll(Enumerable.Range(0, Requests).Select(async i =>
        {
            await slots.WaitAsync();
            try
            {
                var broken = i % (Requests / Broken) == 7;
                var path = broken ? $"/orders/{FirstBroken + i / (Requests / Broken)}" : "/orders/8";
                using var response = await client.GetAsync(path);
                Assert.Equal(broken ? HttpStatusCode.InternalServerError : HttpStatusCode.OK, response.StatusCode);
            }
            finally
            {
                slots.Release();
            }
        }));
    }

    private void AssertOwnCalls(string bin, string proj)
    {
        var bugs = JsonNode.Parse(_shell.Run(bin, ["bugs", "--json"], proj).Out)!["bugs"]!.AsArray();
        Assert.Equal(Broken, bugs.Count);
        var orders = new List<int>();
        foreach (var bug in bugs)
        {
            var capture = JsonNode.Parse(_shell.Run(bin, ["show", (string)bug!["id"]!, "--json", "--full"], proj).Out)!;
            var order = int.Parse(((string)capture["request"]!["target"]!).Split('/')[^1], CultureInfo.InvariantCulture);
            var calls = capture["calls"]!.AsArray().Select(c => c!["call"]!).ToList();
            Assert.Equal(3, calls.Count);
            Assert.Equal($"0x{order:x8}", (string?)calls[0]["statements"]![0]!["params"]![0]);
            Assert.Equal(["GET", $"discount:{order}"], calls[1]["args"]!.AsArray().Select(a => (string?)a));
            Assert.EndsWith("/rates", (string?)calls[2]["url"], StringComparison.Ordinal);
            orders.Add(order);
        }
        Assert.Equal(Enumerable.Range(FirstBroken, Broken), orders.Order());
    }
}
