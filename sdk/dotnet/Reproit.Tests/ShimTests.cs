using System.Runtime.CompilerServices;

namespace ReproitSdk.Tests;

// A control with short waits. `cooldownMs` is the time that a hung engine is left alone.
internal static class TestControl
{
    public const int BudgetMs = 400;

    public static Control New(string? address, string? mode, int cooldownMs = 60_000) => new(address, mode)
    {
        RecordTimeout = TimeSpan.FromMilliseconds(BudgetMs),
        ReplayTimeout = TimeSpan.FromMilliseconds(BudgetMs),
        Breaker = new(TimeSpan.FromMilliseconds(cooldownMs)),
    };
}

// An app on a random loopback port with the shim pointed at a fake engine.
internal sealed class Harness : IAsyncDisposable
{
    private readonly WebApplication _app;

    private Harness(WebApplication app, FakeEngine engine)
    {
        (_app, Engine) = (app, engine);
        Client = new HttpClient { BaseAddress = new Uri(app.Urls.First()) };
    }

    public FakeEngine Engine { get; }
    public HttpClient Client { get; }

    public static async Task<Harness> StartAsync(FakeEngine engine, Action<WebApplication> routes,
        Action<IServiceCollection>? services = null, string? address = "")
    {
        Control.Instance = TestControl.New(address == "" ? engine.Address : address, engine.Mode);
        var builder = WebApplication.CreateBuilder();
        builder.Logging.ClearProviders();
        builder.WebHost.UseUrls("http://127.0.0.1:0");
        builder.Services.AddReproit();
        services?.Invoke(builder.Services);
        var app = builder.Build();
        app.UseReproit();
        routes(app);
        await app.StartAsync();
        return new Harness(app, engine);
    }

    public async ValueTask DisposeAsync()
    {
        Client.Dispose();
        await _app.DisposeAsync();
        Engine.Dispose();
    }

    public async Task<JsonObject> EndFrameAsync() => (await Engine.EndsAsync())[0];

    public async Task<string> SendAsync(string path, string? op = null, string? n = null, HttpContent? body = null)
    {
        using var req = new HttpRequestMessage(body is null ? HttpMethod.Get : HttpMethod.Post, path) { Content = body };
        if (op is not null) req.Headers.Add("x-reproit-op", op);
        if (n is not null) req.Headers.Add("x-n", n);
        return await (await Client.SendAsync(req)).Content.ReadAsStringAsync();
    }
}

public sealed class ShimTests
{
    private static string SourceDir([CallerFilePath] string path = "") => Path.GetDirectoryName(path)!;
    private static string Str(double v) => v.ToString(CultureInfo.InvariantCulture);
    private static async Task<string> ReadAll(HttpRequest r) => Convert.ToBase64String(await ReadBytes(r));

    private static async Task<byte[]> ReadBytes(HttpRequest r)
    {
        using var copy = new MemoryStream();
        await r.Body.CopyToAsync(copy);
        return copy.ToArray();
    }

    [Fact]
    public async Task Record_sends_hello_start_and_end_and_the_app_reads_the_same_body()
    {
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapPost("/echo", async (HttpRequest r) =>
            Encoding.UTF8.GetString(await ReadBytes(r))));
        Assert.Equal("héllo", await h.SendAsync("/echo?a=1", body: new StringContent("héllo", Encoding.UTF8, "text/plain")));
        var hello = h.Engine.Of("hello").Single();
        Assert.Equal(("dotnet", Control.SdkVersion), ((string?)hello["sdk"], (string?)hello["version"]));
        var start = h.Engine.Of("start").Single();
        var req = start["req"]!;
        Assert.Matches("^[0-9a-f]{16}$", (string)start["op"]!);
        Assert.Equal(("POST", "/echo?a=1", "héllo"), ((string?)req["method"], (string?)req["target"], (string?)req["body"]!["text"]));
        Assert.Contains(req["headers"]!.AsArray(), p => (string?)p![0] == "content-type");
        var end = await h.EndFrameAsync();
        Assert.Equal((string?)start["op"], (string?)end["op"]);
        Assert.Equal(200, (int)end["outcome"]!["status"]!);
        Assert.Null(end["outcome"]!["error"]);
    }

    [Fact]
    public async Task Binary_body_is_base64_and_a_body_over_the_limit_runs_unrecorded()
    {
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapPost("/b", async (HttpRequest r) => await ReadAll(r)));
        byte[] bytes = [0xff, 0xfe, 0x00, 0x41];
        Assert.Equal(Convert.ToBase64String(bytes), await h.SendAsync("/b", body: new ByteArrayContent(bytes)));
        Assert.Equal(Convert.ToBase64String(bytes), (string?)h.Engine.Of("start").Single()["req"]!["body"]!["b64"]);
        var big = new byte[(4 * 1024 * 1024) + 1];
        Assert.Equal(Convert.ToBase64String(big), await h.SendAsync("/b", body: new ByteArrayContent(big)));
        // Under the limit, but the JSON line of a body of NUL bytes is over the 8 MiB that the engine reads.
        await h.SendAsync("/b", body: new ByteArrayContent(new byte[2 * 1024 * 1024]));
        Assert.Single(h.Engine.Of("start"));
        // Each one still has an op, or the engine would give its calls to another request in flight.
        var ends = await h.Engine.EndsAsync(3);
        var skips = h.Engine.Of("skip");
        Assert.Equal(2, skips.Count);
        Assert.All(skips, s => Assert.Equal(("/b", "too_large"), ((string?)s["target"], (string?)s["reason"])));
        Assert.Equal(skips.Select(s => (string?)s["op"]), ends.Skip(1).Select(e => (string?)e["op"]));
    }

    // A 6-byte escape for each letter makes a 9 MiB line, which the engine refuses.
    [Fact]
    public async Task Text_outside_ascii_is_sent_as_utf8()
    {
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapPost("/b", async (HttpRequest r) => (await ReadBytes(r)).Length));
        var text = new string('ж', 3 * 1024 * 1024 / 2);
        await h.SendAsync("/b", body: new StringContent(text, Encoding.UTF8, "text/plain"));
        Assert.Equal(text, (string?)h.Engine.Of("start").Single()["req"]!["body"]!["text"]);
        Assert.InRange(h.Engine.LongestLineBytes, 3 * 1024 * 1024, 4 * 1024 * 1024);
    }

    // The handler answers the error, so no exception reaches the shim. Without the identity, replay
    // would take any other 500 for the recorded bug.
    [Theory]
    [InlineData(500, "System.InvalidOperationException")]
    [InlineData(409, null)]
    public async Task UseExceptionHandler_keeps_the_error_identity_of_a_failure(int status, string? kind)
    {
        await using var h = await Harness.StartAsync(new FakeEngine(), a =>
        {
            a.UseExceptionHandler(e => e.Run(ctx =>
            {
                ctx.Response.StatusCode = status;
                return ctx.Response.WriteAsync("handled");
            }));
            a.UseRouting();
            a.MapGet("/boom", Boom);
        });
        Assert.Equal("handled", await h.SendAsync("/boom"));
        var outcome = (await h.EndFrameAsync())["outcome"]!;
        Assert.Equal((status, kind), ((int)outcome["status"]!, (string?)outcome["error"]?["kind"]));
    }

    [Fact]
    public async Task Unhandled_exception_gives_a_500_and_an_error_identity()
    {
        Directory.SetCurrentDirectory(SourceDir());
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/boom", Boom));
        Assert.Equal(HttpStatusCode.InternalServerError, (await h.Client.GetAsync("/boom")).StatusCode);
        var end = await h.EndFrameAsync();
        var error = end["outcome"]!["error"]!;
        Assert.Equal(500, (int)end["outcome"]!["status"]!);
        Assert.Equal("System.InvalidOperationException", (string?)error["kind"]);
        Assert.Equal("boom", (string?)error["message"]);
        Assert.Matches(@"^ShimTests\.cs:\d+$", (string?)error["frame"]);
    }

    private static string Boom() => throw new InvalidOperationException("boom");

    [Fact]
    public async Task Record_keeps_the_ticks_the_op_read()
    {
        Environment.SetEnvironmentVariable("REPROIT_TEST_VAR", "v1");
        Environment.SetEnvironmentVariable("REPROIT_TEST_MISSING", null);
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/t", (TimeProvider time) => string.Join(",",
            Str(Reproit.NextDouble()), Reproit.NewGuid(), Reproit.Env("REPROIT_TEST_VAR"), Reproit.Env("REPROIT_TEST_MISSING"),
            time.GetUtcNow().ToUnixTimeMilliseconds())));
        var parts = (await h.SendAsync("/t")).Split(',');
        var ticks = (await h.EndFrameAsync())["ticks"]!;
        Assert.Equal(parts[0], Str((double)ticks["rand"]![0]!));
        Assert.Equal(parts[1], (string?)ticks["uuid"]![0]);
        Assert.Equal("v1", (string?)ticks["env"]!["REPROIT_TEST_VAR"]);
        Assert.Null(ticks["env"]!["REPROIT_TEST_MISSING"]);
        Assert.Equal(parts[4], Str(Math.Floor((double)ticks["clock"]![0]!)));
    }

    [Fact]
    public async Task Replay_serves_ticks_in_order_then_applies_the_exhaustion_rules()
    {
        Environment.SetEnvironmentVariable("REPROIT_TEST_REAL", "real");
        var ticks = (JsonObject)JsonNode.Parse("""
            {"clock":[1765800000000.5,1765800001000.0],"rand":[0.25],"uuid":["11111111-2222-4333-8444-555555555555"],
             "env":{"REPROIT_TEST_VAR":"recorded","REPROIT_TEST_NULL":null}}
            """)!;
        await using var h = await Harness.StartAsync(new FakeEngine("replay", ticks), a => a.MapGet("/t", () => string.Join("|",
            Reproit.UtcNow().ToUnixTimeMilliseconds(), Reproit.UtcNow().ToUnixTimeMilliseconds(), Reproit.UtcNow().ToUnixTimeMilliseconds(),
            Str(Reproit.NextDouble()), Str(Reproit.NextDouble()), Reproit.NewGuid(), Reproit.NewGuid(),
            Reproit.Env("REPROIT_TEST_VAR") ?? "null", Reproit.Env("REPROIT_TEST_NULL") ?? "null", Reproit.Env("REPROIT_TEST_REAL"))));
        var one = await h.SendAsync("/t", "op-1");
        var f = one.Split('|');
        Assert.Equal(["1765800000000", "1765800001000", "1765800001000", "0.25"], f[..4]);
        Assert.Equal("11111111-2222-4333-8444-555555555555", f[5]);
        Assert.Matches("^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$", f[6]);
        Assert.Equal(["recorded", "null", "real"], f[7..]);
        Assert.Equal(one, await h.SendAsync("/t", "op-1"));
        Assert.NotEqual(f[4], (await h.SendAsync("/t", "op-2")).Split('|')[4]);
        Assert.Equal("op-1", (string?)h.Engine.Of("start")[0]["op"]);
        Assert.Empty((JsonObject)(await h.EndFrameAsync())["ticks"]!);
    }

    [Fact]
    public async Task Replay_fails_closed_without_an_op_header_or_without_an_engine()
    {
        await using var noHeader = await Harness.StartAsync(new FakeEngine("replay"), a => a.MapGet("/", () => "ran"));
        var refused = await noHeader.Client.GetAsync("/");
        Assert.Equal(HttpStatusCode.InternalServerError, refused.StatusCode);
        Assert.Equal("text/plain", refused.Content.Headers.ContentType?.MediaType);
        var none = "reproit: replay has no recorded data for this request. Run it with \"reproit <id>\".";
        Assert.Equal(none, await refused.Content.ReadAsStringAsync());
        await using var dead = await Harness.StartAsync(new FakeEngine("replay"), a => a.MapGet("/", () => "ran"), address: "127.0.0.1:1");
        Assert.Equal(none, await dead.SendAsync("/", "abc"));
    }

    [Theory]
    [InlineData(null, "127.0.0.1:1")]
    [InlineData("{not json", "")]
    [InlineData("""{"id":1,"t":"error","message":"no"}""", "")]
    [InlineData(null, null)]
    public async Task Record_fails_open_when_the_engine_is_absent_or_wrong(string? garbage, string? address)
    {
        await using var h = await Harness.StartAsync(new FakeEngine(garbage: garbage), a => a.MapPost("/x", async (HttpRequest r) =>
            Encoding.UTF8.GetString(await ReadBytes(r))), address: address);
        Assert.Equal("body", await h.SendAsync("/x", body: new StringContent("body")));
        Assert.Empty(h.Engine.Of("end"));
    }

    [Fact]
    public async Task Reconnects_after_the_engine_drops_the_connection()
    {
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/", () => "ok"));
        await h.Client.GetAsync("/");
        h.Engine.DropConnections();
        await Task.Delay(100);
        await h.Client.GetAsync("/");
        Assert.Equal((2, 2), (h.Engine.Of("start").Count, h.Engine.Of("hello").Count));
    }

    [Fact]
    public async Task Concurrent_ops_keep_separate_contexts()
    {
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/c", async (HttpRequest r) =>
        {
            await Task.Delay(Random.Shared.Next(1, 40));
            var op = Reproit.CurrentOp;
            await Task.Yield();
            return $"{r.Headers["x-n"]}={op}={Reproit.TagSql("S")}";
        }));
        var replies = await Task.WhenAll(Enumerable.Range(0, 30).Select(n => h.SendAsync("/c", n: n.ToString(CultureInfo.InvariantCulture))));
        var ops = h.Engine.Of("start").ToDictionary(
            s => (string)s["req"]!["headers"]!.AsArray().First(p => (string?)p![0] == "x-n")![1]!, s => (string)s["op"]!);
        Assert.Equal(30, ops.Count);
        Assert.Equal(("S", null), (Reproit.TagSql("S"), Reproit.CurrentOp));
        foreach (var parts in replies.Select(r => r.Split('=')))
            Assert.Equal((ops[parts[0]], $"/*reproit:{ops[parts[0]]}*/ S"), (parts[1], parts[2]));
    }

    [Fact]
    public async Task Outbound_http_carries_the_op_only_inside_an_op()
    {
        var seen = new List<string?>();
        var stub = new StubHandler(r => seen.Add(r.Headers.TryGetValues("x-reproit-op", out var v) ? v.Single() : null));
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/o", async (IHttpClientFactory f) =>
            (await f.CreateClient("stub").GetAsync(new Uri("http://stub.invalid/"))).StatusCode.ToString()),
            services => services.AddHttpClient("stub").ConfigurePrimaryHttpMessageHandler(() => stub));
        await h.Client.GetAsync("/o");
        Assert.Equal((string)h.Engine.Of("start").Single()["op"]!, seen.Single());
        using var plain = new HttpClient(new ReproitHandler(stub));
        await plain.GetAsync(new Uri("http://stub.invalid/"));
        Assert.Null(seen[1]);
    }

    private sealed record Claims(string Sub);

    [Fact]
    public async Task Record_keeps_claims_and_a_failure_as_null_but_never_the_token()
    {
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/a", () =>
        {
            var ok = Reproit.VerifyAuth("secret-token", _ => new Claims("u1")).Sub;
            try { Reproit.VerifyAuth<Claims>("secret-token", _ => throw new InvalidOperationException("bad")); }
            catch (InvalidOperationException e) { return $"{ok} {e.Message}"; }
            return "no throw";
        }));
        Assert.Equal("u1 bad", await h.SendAsync("/a"));
        var end = await h.EndFrameAsync();
        Assert.Equal("[{\"Sub\":\"u1\"},null]", end["ticks"]!["auth"]!.ToJsonString());
        Assert.DoesNotContain("secret-token", end.ToJsonString());
        Assert.Equal(1, Reproit.VerifyAuth("t", t => t.Length));
    }

    private sealed class CyclicClaims { public CyclicClaims? Self { get; set; } }

    [Fact]
    public async Task Unserializable_claims_are_returned_and_recorded_as_a_failed_check()
    {
        var claims = new CyclicClaims();
        claims.Self = claims;
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/c", () =>
            ReferenceEquals(Reproit.VerifyAuth("t", _ => claims), claims) ? "same" : "other"));
        Assert.Equal("same", await h.SendAsync("/c"));
        var end = await h.EndFrameAsync();
        Assert.Equal("[null]", end["ticks"]!["auth"]!.ToJsonString());
        var ticks = (JsonObject)JsonNode.Parse("""{"auth":[null]}""")!;
        await using var r = await Harness.StartAsync(new FakeEngine("replay", ticks), a => a.MapGet("/r", () =>
        {
            try { return Reproit.VerifyAuth<CyclicClaims>("t", _ => claims) is null ? "null" : "served"; }
            catch (AuthReplayException e) { return e.Message; }
        }));
        Assert.Equal("the recorded auth verification failed", await r.SendAsync("/r", "op-1"));
    }

    [Fact]
    public async Task Replay_serves_claims_without_verify_and_fails_closed()
    {
        var ticks = (JsonObject)JsonNode.Parse("""{"auth":[{"Sub":"u2"},null]}""")!;
        await using var h = await Harness.StartAsync(new FakeEngine("replay", ticks), a => a.MapGet("/r", () => string.Join("|",
            Enumerable.Range(0, 3).Select(i =>
            {
                try { return Reproit.VerifyAuth<Claims>("t", t => throw new InvalidOperationException("called")).Sub; }
                catch (AuthReplayException e) { return e.Message; }
            }))));
        var failed = "the recorded auth verification failed";
        Assert.Equal($"u2|{failed}|{failed}", await h.SendAsync("/r", "op-1"));
    }

    internal sealed class StubHandler(Action<HttpRequestMessage> seen) : HttpMessageHandler
    {
        protected override Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken cancellationToken)
        {
            seen(request);
            return Task.FromResult(new HttpResponseMessage(HttpStatusCode.OK));
        }
    }
}
