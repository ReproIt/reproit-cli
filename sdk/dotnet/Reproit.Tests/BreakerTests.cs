using System.Diagnostics;

namespace ReproitSdk.Tests;

// An engine that hangs costs one request one wait, and not every request.
public sealed class BreakerTests
{
    private const int CooldownMs = 1000;
    // A caller that waits for the engine takes at least the budget, less the error of the timer.
    private const int WaitedMs = TestControl.BudgetMs - 50;
    private const int FastMs = WaitedMs - 1;

    private static async Task<long> TimeAsync(Func<Task> run)
    {
        var clock = Stopwatch.StartNew();
        await run();
        return clock.ElapsedMilliseconds;
    }

    private static async Task<Harness> StartAsync(FakeEngine engine, int cooldownMs = CooldownMs)
    {
        var h = await Harness.StartAsync(engine, a =>
        {
            a.MapGet("/v", () => "ran");
            a.MapPost("/v", () => "ran");
        });
        Control.Instance = TestControl.New(engine.Address, engine.Mode, cooldownMs);
        // The first request of an app is slow without the SDK too.
        Assert.Equal("ran", await h.SendAsync("/v", op: "op-1"));
        return h;
    }

    // Each kind of caller that opens an op.
    private static Func<Task> Caller(string kind, Harness h) => kind == "request"
        ? async () => Assert.Equal("ran", await h.SendAsync("/v"))
        : async () => Assert.Equal(2, await ReproitJob.RunAsync("job", 1, n => Task.FromResult(n + 1)));

    [Theory]
    [InlineData("request")]
    [InlineData("job")]
    public async Task A_hung_engine_costs_one_budget_then_one_probe_and_recording_resumes(string kind)
    {
        await using var h = await StartAsync(new FakeEngine());
        var call = Caller(kind, h);
        await call();
        h.Engine.Silent = ["start", "end"];
        Assert.InRange(await TimeAsync(call), WaitedMs, TestControl.BudgetMs * 3);
        for (var i = 0; i < 5; i++) Assert.InRange(await TimeAsync(call), 0, FastMs);
        Assert.Equal(3, h.Engine.Of("start").Count);

        await Task.Delay(CooldownMs);
        var times = await Task.WhenAll(Enumerable.Range(0, 8).Select(_ => TimeAsync(call)));
        Assert.Equal(4, h.Engine.Of("start").Count);
        Assert.Single(times, t => t >= WaitedMs);
        Assert.InRange(await TimeAsync(call), 0, FastMs);

        h.Engine.Silent = [];
        await Task.Delay(CooldownMs);
        await call();
        await call();
        Assert.Equal(6, h.Engine.Of("start").Count);
        // The connection stayed open, and each start has its end, also the two that got no reply.
        var ends = await h.Engine.EndsAsync(6);
        Assert.Equal(h.Engine.Of("start").Select(s => (string?)s["op"]).Order(), ends.Select(e => (string?)e["op"]).Order());
        Assert.Equal(2, ends.Count(e => (int)e["outcome"]!["status"]! == 499));
        Assert.Single(h.Engine.Of("hello"));
    }

    [Fact]
    public async Task An_engine_that_accepts_and_never_says_hello_costs_one_budget()
    {
        using var engine = new FakeEngine { Silent = ["hello"] };
        await using var h = await Harness.StartAsync(engine, a => a.MapGet("/v", () => "ran"), address: "127.0.0.1:1");
        await h.SendAsync("/v");
        Control.Instance = TestControl.New(engine.Address, engine.Mode);
        Assert.InRange(await TimeAsync(Caller("request", h)), WaitedMs, TestControl.BudgetMs * 3);
        for (var i = 0; i < 5; i++) Assert.InRange(await TimeAsync(Caller("request", h)), 0, FastMs);
        Assert.Single(engine.Of("hello"));
    }

    [Fact]
    public async Task An_engine_that_stops_reading_blocks_no_request_and_keeps_its_connection()
    {
        var reading = new TaskCompletionSource();
        await using var h = await StartAsync(new FakeEngine(), CooldownMs);
        h.Engine.Reading = reading.Task;
        // More bytes than the socket buffers hold, from concurrent requests, so that later writes wait.
        var body = new byte[3 * 1024 * 1024];
        Array.Fill(body, (byte)'x');
        var burst = Enumerable.Range(0, 6).Select(_ => TimeAsync(async () =>
            Assert.Equal("ran", await h.SendAsync("/v", body: new ByteArrayContent(body)))));
        Assert.All(await Task.WhenAll(burst), t => Assert.InRange(t, 0, TestControl.BudgetMs * 3));
        for (var i = 0; i < 5; i++) Assert.InRange(await TimeAsync(Caller("request", h)), 0, FastMs);
        // The probe sees the full socket at once and sends nothing.
        await Task.Delay(CooldownMs);
        Assert.InRange(await TimeAsync(Caller("request", h)), 0, FastMs);

        reading.SetResult();
        var ends = await h.Engine.EndsAsync(7);
        Assert.Equal(h.Engine.Of("start").Select(s => (string?)s["op"]).Order(), ends.Select(e => (string?)e["op"]).Order());
        await Task.Delay(CooldownMs);
        await h.SendAsync("/v");
        Assert.Equal((8, 1), (h.Engine.Of("start").Count, h.Engine.Of("hello").Count));
    }

    [Fact]
    public async Task An_op_that_started_before_the_hang_ends_without_a_wait_while_the_breaker_is_open()
    {
        var (entered, release) = (new TaskCompletionSource(), new TaskCompletionSource());
        await using var h = await StartAsync(new FakeEngine());
        var slow = ReproitJob.RunAsync("slow", 1, async _ =>
        {
            entered.SetResult();
            await release.Task;
        });
        await entered.Task;
        h.Engine.Silent = ["start", "end"];
        await h.SendAsync("/v");
        release.SetResult();
        Assert.InRange(await TimeAsync(() => slow), 0, FastMs);
        Assert.Equal(3, (await h.Engine.EndsAsync(3)).Count);
    }

    [Fact]
    public async Task Replay_waits_each_time_and_fails_closed()
    {
        await using var h = await StartAsync(new FakeEngine("replay"));
        h.Engine.Silent = ["start"];
        for (var i = 0; i < 2; i++)
        {
            var time = await TimeAsync(async () => Assert.StartsWith("reproit: replay has no", await h.SendAsync("/v", "op-1"), StringComparison.Ordinal));
            Assert.InRange(time, WaitedMs, TestControl.BudgetMs * 3);
        }
        Assert.Equal(3, h.Engine.Of("start").Count);
        // An end for a start that got no reply would be a verdict.
        Assert.Single(h.Engine.Of("end"));
    }
}
