using Meta = System.Collections.Generic.IReadOnlyDictionary<string, string>;

namespace ReproitSdk.Tests;

// Registered jobs, job results, and job replay. Each test takes its own job names, because the registry is global.
public sealed class JobTests
{
    private sealed record Order(int Id);

    private sealed class Broken
    {
        public int Value => throw new NotSupportedException($"no value for {GetType().Name}");
    }

    private static FakeEngine Use(FakeEngine engine)
    {
        Control.Instance = new Control(engine.Address, engine.Mode);
        return engine;
    }

    private static KeyValuePair<string, string>[] Id(string value) => [KeyValuePair.Create("id", value)];

    private static async Task WithReplayJob(string name, Func<Task> test)
    {
        Environment.SetEnvironmentVariable("REPROIT_REPLAY_JOB", name);
        Environment.SetEnvironmentVariable("REPROIT_REPLAY_OP", "op-7");
        try
        {
            await test();
        }
        finally
        {
            Environment.SetEnvironmentVariable("REPROIT_REPLAY_JOB", null);
            Environment.SetEnvironmentVariable("REPROIT_REPLAY_OP", null);
        }
    }

    [Fact]
    public async Task A_registered_job_records_metadata_and_the_result_the_engine_asks_for()
    {
        using var engine = Use(new FakeEngine(captureResponse: true));
        var run = ReproitJob.Register<Order, int>("result", async order =>
        {
            await Task.Yield();
            return order.Id * 2;
        });
        Assert.Equal(14, await run(new Order(7), Id("m-1")));
        ReproitJob.Register<Order>("void", async order => await Task.Delay(order.Id));
        await ReproitJob.RunAsync("void", new Order(1));
        await Reproit.RunOp("old", 1, async _ => await Task.Yield());

        var req = engine.Of("start")[0]["req"]!;
        Assert.Equal(("JOB", "/result", """{"Id":7}""", """[["id","m-1"]]"""),
            ((string?)req["method"], (string?)req["target"], (string?)req["body"]!["text"], req["headers"]!.ToJsonString()));
        var ends = await engine.EndsAsync(3);
        Assert.Equal(["14", "null", "null"], ends.Select(e => (string?)e["outcome"]!["response"]!["body"]!["text"]));
        Assert.Equal(200, (int)ends[0]["outcome"]!["response"]!["status"]!);
        Assert.Empty(ends[0]["outcome"]!["response"]!["headers"]!.AsArray());
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task No_response_goes_out_unasked_or_for_a_result_that_is_not_json_or_too_big(bool asked)
    {
        using var engine = Use(new FakeEngine(captureResponse: asked));
        if (!asked) await ReproitJob.RunAsync("unasked", 1, n => Task.FromResult(n));
        else
        {
            Assert.NotNull(await ReproitJob.RunAsync("broken", 1, _ => Task.FromResult(new Broken())));
            var big = await ReproitJob.RunAsync("big", 4 * 1024 * 1024, n => Task.FromResult(new string('x', n)));
            Assert.Equal(4 * 1024 * 1024, big.Length);
        }
        var ends = await engine.EndsAsync(asked ? 2 : 1);
        Assert.All(ends, e => Assert.Equal((200, false),
            ((int)e["outcome"]!["status"]!, e["outcome"]!.AsObject().ContainsKey("response"))));
    }

    [Fact]
    public async Task Errors_pass_unchanged_and_an_assert_marks_the_job()
    {
        using var engine = Use(new FakeEngine(captureResponse: true));
        var bug = new InvalidOperationException("bad job");
        ReproitJob.Register<int>("throws", Task (int _) => throw bug);
        Assert.Same(bug, await Assert.ThrowsAsync<InvalidOperationException>(() => ReproitJob.RunAsync("throws", 1)));
        await ReproitJob.RunAsync("asserts", 1, Task (int n) =>
        {
            Reproit.Assert(n > 1, "count too low");
            return Task.CompletedTask;
        });
        var ends = await engine.EndsAsync(2);
        Assert.Equal((500, "bad job"), ((int)ends[0]["outcome"]!["status"]!, (string?)ends[0]["outcome"]!["error"]!["message"]));
        Assert.False(ends[0]["outcome"]!.AsObject().ContainsKey("response"));
        Assert.Equal("count too low", (string?)ends[1]["outcome"]!["capture_reason"]);
    }

    [Fact]
    public async Task Concurrent_jobs_keep_their_own_ops_and_the_last_registration_wins()
    {
        using var engine = Use(new FakeEngine());
        var both = new TaskCompletionSource();
        var waiting = 0;
        var seen = new System.Collections.Concurrent.ConcurrentDictionary<string, string?>();
        ReproitJob.Register<int>("pair", Task (int _) => throw new InvalidOperationException("replaced"));
        ReproitJob.Register<int>("pair", async (int n, Meta meta) =>
        {
            var before = Reproit.CurrentOp;
            if (Interlocked.Increment(ref waiting) == 2) both.SetResult();
            await both.Task;
            Assert.Equal(before, Reproit.CurrentOp);
            seen[meta["id"]] = before;
        });
        await Task.WhenAll(ReproitJob.RunAsync("pair", 1, Id("a")), ReproitJob.RunAsync("pair", 2, Id("b")));
        Assert.NotEqual(seen["a"], seen["b"]);
        Assert.Equal(seen.Values.Order(), engine.Of("start").Select(s => (string?)s["op"]).Order());
        Assert.Null(Reproit.CurrentOp);
    }

    [Fact]
    public async Task Unknown_names_and_wrong_payload_types_throw()
    {
        var missing = await Assert.ThrowsAsync<InvalidOperationException>(() => ReproitJob.RunAsync("nobody", 1));
        Assert.Contains("'nobody'", missing.Message, StringComparison.Ordinal);
        ReproitJob.Register<Order>("typed", _ => Task.CompletedTask);
        await Assert.ThrowsAsync<InvalidOperationException>(() => ReproitJob.RunAsync("typed", "text"));
    }

    [Fact]
    public async Task A_job_over_the_cap_or_with_a_payload_that_is_not_json_runs_unrecorded()
    {
        using var engine = Use(new FakeEngine());
        var half = new string('x', 2 * 1024 * 1024);
        var big = await ReproitJob.RunAsync("big", half, _ => Task.FromResult(Reproit.CurrentOp), Id(half));
        var broken = await ReproitJob.RunAsync("broken", new Broken(), _ => Task.FromResult(Reproit.CurrentOp));
        Assert.Empty(engine.Of("start"));
        Assert.Equal([(big, "too_large"), (broken, "unreadable")],
            engine.Of("skip").Select(s => ((string?)s["op"], (string?)s["reason"])));
        // The op around a job that cannot be recorded keeps its calls.
        var (outer, inner) = await ReproitJob.RunAsync("outer", 1, async _ => (Reproit.CurrentOp,
            await ReproitJob.RunAsync("broken", new Broken(), _ => Task.FromResult(Reproit.CurrentOp))));
        Assert.Equal(outer, inner);
        Assert.Equal(2, engine.Of("skip").Count);
    }

    [Fact]
    public async Task Replay_runs_the_recorded_job_once_and_waits_for_the_end()
    {
        var calls = new List<(int, string, string?)>();
        ReproitJob.Register<Order>("replayed", (order, meta) =>
        {
            calls.Add((order.Id, meta["id"], Reproit.CurrentOp));
            throw new InvalidOperationException("still broken");
        });
        await WithReplayJob("replayed", async () =>
        {
            using var engine = Use(new FakeEngine("replay", payload: """{"Id":8}""", metadata: """[["id","m-8"]]"""));
            Assert.True(await ReproitJob.TryReplayAsync());
            // No wait here: the end frame is acknowledged before the replay returns.
            Assert.Equal(500, (int)engine.Of("end").Single()["outcome"]!["status"]!);
            Assert.False(await ReproitJob.TryReplayAsync());
        });
        Assert.Equal([(8, "m-8", "op-7")], calls);
    }

    [Fact]
    public async Task Replay_does_nothing_for_an_unknown_name_or_outside_replay()
    {
        ReproitJob.Register<int>("idle", Task (int _) => throw new InvalidOperationException("must not run"));
        await WithReplayJob("unregistered", async () =>
        {
            using var engine = Use(new FakeEngine("replay"));
            Assert.False(await ReproitJob.TryReplayAsync());
        });
        await WithReplayJob("idle", async () =>
        {
            using var engine = Use(new FakeEngine());
            Assert.False(await ReproitJob.TryReplayAsync());
            Control.Instance = new Control(null, "replay");
            await ReproitJob.ReplayAsync();
        });
    }

    [Fact]
    public async Task Replay_without_a_recorded_payload_fails_closed()
    {
        var ran = false;
        ReproitJob.Register<int>("no-payload", _ => Task.FromResult(ran = true));
        await WithReplayJob("no-payload", async () =>
        {
            using var engine = Use(new FakeEngine("replay"));
            var error = await Assert.ThrowsAsync<InvalidOperationException>(ReproitJob.TryReplayAsync);
            Assert.Equal("replay has no recorded data for this request. Run it with \"reproit <id>\".", error.Message);
            Control.Instance = new Control("127.0.0.1:1", "replay");
            var dead = await Assert.ThrowsAsync<InvalidOperationException>(ReproitJob.TryReplayAsync);
            Assert.Equal(error.Message, dead.Message);
        });
        Assert.False(ran);
    }
}
