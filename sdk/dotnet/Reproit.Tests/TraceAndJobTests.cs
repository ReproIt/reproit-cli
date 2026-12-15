namespace ReproitSdk.Tests;

// Traces, jobs, and forced captures (protocol v2.2).
public sealed class TraceAndJobTests
{
    private sealed record Order(int Id, int Total);
    private static readonly string[] Urls = ["http://billing.internal:9000/", "http://other.invalid/", "http://[::1]:8001/"];

    private static async Task<List<JsonObject>> Ends(FakeEngine engine, int count)
    {
        for (var i = 0; i < 100 && engine.Of("end").Count < count; i++) await Task.Delay(20);
        return engine.Of("end");
    }

    [Fact]
    public async Task RunOp_records_a_job_and_nested_jobs_share_the_trace()
    {
        using var engine = new FakeEngine();
        Control.Instance = new Control(engine.Address, "record");
        var inner = await Reproit.RunOp("charge", new Order(7, 900), o =>
            Reproit.RunOp("receipt", o.Id, id => Task.FromResult($"{id}:{Reproit.CurrentOp}")));
        var (outer, child) = (engine.Of("start")[0], engine.Of("start")[1]);
        Assert.Equal($"7:{child["op"]}", inner);
        Assert.Equal(("JOB", "/charge", """{"Id":7,"Total":900}"""),
            ((string?)outer["req"]!["method"], (string?)outer["req"]!["target"], (string?)outer["req"]!["body"]!["text"]));
        Assert.Empty(outer["req"]!["headers"]!.AsArray());
        Assert.Matches("^[0-9a-f]{32}$", (string?)outer["trace"]);
        Assert.Null(outer["parent"]);
        Assert.Equal(((string?)outer["trace"], (string?)outer["op"]), ((string?)child["trace"], (string?)child["parent"]));
        await Assert.ThrowsAsync<InvalidOperationException>(() =>
            Reproit.RunOp("fail", 1, Task (int _) => throw new InvalidOperationException("bad job")));
        var ends = await Ends(engine, 3);
        Assert.Equal([200, 200, 500], ends.Select(e => (int)e["outcome"]!["status"]!));
        Assert.Equal("bad job", (string?)ends[2]["outcome"]!["error"]!["message"]);
        Assert.Null(Reproit.CurrentOp);
    }

    [Fact]
    public async Task RunOp_replays_the_recorded_payload_for_the_first_call_of_the_job_only()
    {
        Environment.SetEnvironmentVariable("REPROIT_REPLAY_JOB", "charge");
        Environment.SetEnvironmentVariable("REPROIT_REPLAY_OP", "op-9");
        try
        {
            using var engine = new FakeEngine("replay", (JsonObject)JsonNode.Parse("""{"rand":[0.5]}""")!, payload: """{"Id":8,"Total":1}""");
            Control.Instance = new Control(engine.Address, "replay");
            static Task<string> Fn(Order o) => Task.FromResult($"{o.Id}|{Reproit.CurrentOp}|{Reproit.NextDouble()}");
            Assert.StartsWith("7||", await Reproit.RunOp("other", new Order(7, 900), Fn), StringComparison.Ordinal);
            Assert.Equal("8|op-9|0.5", await Reproit.RunOp("charge", new Order(7, 900), Fn));
            Assert.StartsWith("7||", await Reproit.RunOp("charge", new Order(7, 900), Fn), StringComparison.Ordinal);
            Assert.Equal("op-9", (string?)engine.Of("start").Single()["op"]);
            Assert.Empty((JsonObject)(await Ends(engine, 1)).Single()["ticks"]!);
        }
        finally
        {
            Environment.SetEnvironmentVariable("REPROIT_REPLAY_JOB", null);
            Environment.SetEnvironmentVariable("REPROIT_REPLAY_OP", null);
        }
    }

    private static void Twice(string reason) => Array.ForEach([reason, "second reason"], Reproit.CaptureNow);

    [Fact]
    public async Task CaptureNow_sends_the_first_reason_on_a_2xx_and_cuts_a_long_reason()
    {
        Reproit.CaptureNow("outside an op does nothing");
        await using var h = await Harness.StartAsync(new FakeEngine(), a =>
        {
            a.MapGet("/charge", () => Twice("charge 900 does not match total 1000"));
            a.MapGet("/long", () => Twice(new string('x', 999) + "\U0001F600" + "tail"));
            a.MapGet("/plain", () => "ok");
        });
        await h.SendAsync("/charge");
        await h.SendAsync("/long");
        await h.SendAsync("/plain");
        var outcomes = (await Ends(h.Engine, 3)).Select(e => e["outcome"]!.AsObject()).ToList();
        Assert.Equal([200, 200, 200], outcomes.Select(o => (int)o["status"]!));
        Assert.Equal("charge 900 does not match total 1000", (string?)outcomes[0]["capture_reason"]);
        Assert.Equal(new string('x', 999), (string?)outcomes[1]["capture_reason"]);
        Assert.False(outcomes[2].ContainsKey("capture_reason"));
    }

    [Fact]
    public async Task Assert_and_Unreachable_set_capture_reason_only_on_failure()
    {
        Reproit.Assert(false, "outside an op does nothing");
        Reproit.Unreachable("outside an op does nothing");
        await using var h = await Harness.StartAsync(new FakeEngine(), a =>
        {
            a.MapGet("/holds", () => Reproit.Assert(true, "holds"));
            a.MapGet("/fails", () => Reproit.Assert(false, "negative balance"));
            a.MapGet("/never", () => Reproit.Unreachable("unknown state"));
        });
        foreach (var path in new[] { "/holds", "/fails", "/never" }) await h.SendAsync(path);
        var outcomes = (await Ends(h.Engine, 3)).Select(e => e["outcome"]!.AsObject()).ToList();
        Assert.Equal([200, 200, 200], outcomes.Select(o => (int)o["status"]!));
        Assert.Equal([null, "negative balance", "unknown state"], outcomes.Select(o => (string?)o["capture_reason"]));
    }

    [Fact]
    public async Task Inbound_trace_headers_reach_start_and_only_internal_hosts_get_them()
    {
        var seen = new List<(string Host, string? Trace, string? Parent, string? Op)>();
        static string? Header(HttpRequestMessage r, string name) => r.Headers.TryGetValues(name, out var v) ? v.Single() : null;
        var stub = new ShimTests.StubHandler(r => seen.Add((r.RequestUri!.Authority, Header(r, "x-reproit-trace"),
            Header(r, "x-reproit-parent"), Header(r, "x-reproit-op"))));
        Environment.SetEnvironmentVariable("REPROIT_INTERNAL_HOSTS", " Billing.Internal , [::1]:8001");
        try
        {
            await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/o", async (IHttpClientFactory f) =>
            {
                foreach (var url in Urls)
                    await f.CreateClient("stub").GetAsync(new Uri(url));
            }), services => services.AddHttpClient("stub").ConfigurePrimaryHttpMessageHandler(() => stub));
            using var traced = new HttpRequestMessage(HttpMethod.Get, "/o");
            traced.Headers.Add("x-reproit-trace", "trace-1");
            traced.Headers.Add("x-reproit-parent", "parent-1");
            await h.Client.SendAsync(traced);
            var start = h.Engine.Of("start").Single();
            var op = (string?)start["op"];
            Assert.Equal(("trace-1", "parent-1"), ((string?)start["trace"], (string?)start["parent"]));
            Assert.Equal([("billing.internal:9000", "trace-1", op, op), ("other.invalid", null, null, op), ("[::1]:8001", "trace-1", op, op)], seen);
            using var bad = new HttpRequestMessage(HttpMethod.Get, "/o");
            bad.Headers.Add("x-reproit-trace", "not a trace!");
            await h.Client.SendAsync(bad);
            Assert.Matches("^[0-9a-f]{32}$", (string?)h.Engine.Of("start")[1]["trace"]);
            Assert.Null(h.Engine.Of("start")[1]["parent"]);
        }
        finally
        {
            Environment.SetEnvironmentVariable("REPROIT_INTERNAL_HOSTS", null);
        }
    }

    [Theory]
    [InlineData("a:8080", "http://A:8080/", true)]
    [InlineData("a:80", "http://a/", true)]
    [InlineData("a:443", "https://a/", true)]
    [InlineData("a:80", "https://a/", false)]
    [InlineData("x,[::1]", "http://[::1]:5/", true)]
    [InlineData("", "http://a/", false)]
    public void Internal_host_matching_follows_the_contract(string hosts, string url, bool expected) =>
        Assert.Equal(expected, ReproitHandler.IsInternal(new Uri(url), hosts));
}
