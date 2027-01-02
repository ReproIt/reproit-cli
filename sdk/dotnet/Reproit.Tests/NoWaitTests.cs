using System.Diagnostics;

namespace ReproitSdk.Tests;

// The engine can let a handler run before the reply to its `start`.
public sealed class NoWaitTests
{
    private static async Task<long> TimeAsync(Func<Task> run)
    {
        var clock = Stopwatch.StartNew();
        await run();
        return clock.ElapsedMilliseconds;
    }

    private static Task JobAsync() => ReproitJob.RunAsync("job", 1, _ => Task.CompletedTask);

    // The `no_wait` of each start frame in wire order, null when the frame has none.
    private static List<bool?> Fields(FakeEngine engine) => engine.Of("start").Select(s => (bool?)s["no_wait"]).ToList();

    private static async Task<Harness> StartAsync(FakeEngine engine, int budgetMs = TestControl.BudgetMs)
    {
        var h = await Harness.StartAsync(engine, a => a.MapGet("/v", () => "ran"));
        Control.Instance = new Control(engine.Address, engine.Mode)
        {
            RecordTimeout = TimeSpan.FromMilliseconds(budgetMs),
            ReplayTimeout = TimeSpan.FromMilliseconds(budgetMs),
        };
        return h;
    }

    // The reply is read on another thread than the one that runs the next handler.
    private static Task ReadAsync() => Task.Delay(100);

    [Fact]
    public async Task With_the_permission_a_handler_ends_before_the_reply_to_its_start()
    {
        await using var h = await StartAsync(new FakeEngine { NoWait = _ => true }, budgetMs: 5000);
        Assert.Equal("ran", await h.SendAsync("/v"));
        await ReadAsync();
        h.Engine.Silent = ["start"];
        Assert.InRange(await TimeAsync(async () => Assert.Equal("ran", await h.SendAsync("/v"))), 0, 900);
        await JobAsync();
        await h.Engine.EndsAsync(3);
        var frames = h.Engine.Lines.Select(l => JsonNode.Parse(l)!).Where(f => (string?)f["t"] != "hello").ToList();
        Assert.Equal(["start", "end", "start", "end", "start", "end"], frames.Select(f => (string?)f["t"]));
        Assert.Equal([null, true, true], Fields(h.Engine));
        Assert.Equal((string?)frames[2]["op"], (string?)frames[3]["op"]);
    }

    [Fact]
    public async Task A_reply_without_the_permission_makes_the_next_handler_wait()
    {
        var starts = 0;
        await using var h = await StartAsync(new FakeEngine { NoWait = _ => Interlocked.Increment(ref starts) == 1 ? true : null });
        await h.SendAsync("/v");
        await ReadAsync();
        await h.SendAsync("/v");
        await ReadAsync();
        h.Engine.Silent = ["start"];
        Assert.InRange(await TimeAsync(JobAsync), TestControl.BudgetMs - 50, TestControl.BudgetMs * 3);
        Assert.Equal([null, true, false], Fields(h.Engine));
    }

    [Fact]
    public async Task A_silent_engine_is_found_when_the_permission_is_old()
    {
        await using var h = await StartAsync(new FakeEngine { NoWait = _ => true }, budgetMs: 2000);
        await h.SendAsync("/v");
        await ReadAsync();
        h.Engine.Silent = ["start"];
        Assert.InRange(await TimeAsync(JobAsync), 0, 900);
        await Task.Delay(1100);
        Assert.InRange(await TimeAsync(JobAsync), 1950, 6000);
        // The breaker is open, so no frame goes out and nothing waits.
        Assert.InRange(await TimeAsync(JobAsync), 0, 900);
        Assert.Equal([null, true, true], Fields(h.Engine));
    }

    [Fact]
    public async Task A_reply_that_never_comes_trips_the_breaker_at_the_next_start()
    {
        await using var h = await StartAsync(new FakeEngine { NoWait = _ => true });
        await h.SendAsync("/v");
        await ReadAsync();
        h.Engine.Silent = ["start"];
        await JobAsync();
        await Task.Delay(TestControl.BudgetMs + 100);
        Assert.InRange(await TimeAsync(JobAsync), 0, TestControl.BudgetMs - 51);
        Assert.True(Control.Instance.Breaker.Blocks);
        Assert.Equal(2, Fields(h.Engine).Count);
    }

    [Fact]
    public async Task Replay_never_sends_the_field()
    {
        await using var h = await StartAsync(new FakeEngine("replay") { NoWait = _ => true });
        for (var i = 0; i < 3; i++) await h.SendAsync("/v", op: $"op-{i}");
        Assert.Equal([null, null, null], Fields(h.Engine));
    }

    // Once the permission is gone for good, no frame with true can follow one with false on the wire.
    [Fact]
    public async Task No_frame_that_waits_passes_one_that_does_not()
    {
        for (var round = 0; round < 10; round++)
        {
            var starts = 0;
            await using var h = await StartAsync(new FakeEngine { NoWait = _ => Interlocked.Increment(ref starts) == 1 ? true : null }, 5000);
            await JobAsync();
            await ReadAsync();
            await Task.WhenAll(Enumerable.Range(0, 200).Select(_ => Task.Run(JobAsync)));
            await h.Engine.EndsAsync(201);
            var fields = Fields(h.Engine).Skip(1).ToList();
            Assert.Equal(200, fields.Count);
            Assert.DoesNotContain(true, fields.SkipWhile(f => f == true));
        }
    }
}
