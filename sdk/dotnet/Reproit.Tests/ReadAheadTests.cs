using System.Diagnostics;
using System.Net.Sockets;

namespace ReproitSdk.Tests;

// How long the read of the request body can hold back the handler.
public sealed class ReadAheadTests
{
    // Sends the head and `parts` with a pause before each one, and returns the time from the head to the start of the handler.
    private static async Task<(long HandlerMs, FakeEngine Engine)> RunAsync(FakeEngine engine, TimeSpan budget, bool chunked, int parts, int pauseMs)
    {
        var started = new TaskCompletionSource<long>();
        await using var h = await Harness.StartAsync(engine, a => a.MapPost("/x", (HttpContext c) =>
        {
            started.TrySetResult(Stopwatch.GetTimestamp());
            return c.Request.Body.CopyToAsync(Stream.Null);
        }));
        // The first request of an app is slow without the SDK too.
        await h.SendAsync("/warm", op: "op-1");
        Control.Instance = new Control(engine.Address, engine.Mode) { RecordTimeout = budget, ReplayTimeout = budget };
        using var client = new TcpClient { NoDelay = true };
        await client.ConnectAsync(IPAddress.Loopback, h.Client.BaseAddress!.Port);
        var stream = client.GetStream();
        var framing = chunked ? "Transfer-Encoding: chunked" : $"Content-Length: {parts}";
        var clock = Stopwatch.GetTimestamp();
        await stream.WriteAsync(Encoding.ASCII.GetBytes($"POST /x HTTP/1.1\r\nHost: a\r\nx-reproit-op: op-2\r\n{framing}\r\n\r\n"));
        for (var i = 0; i < parts && !started.Task.IsCompleted; i++)
        {
            await stream.WriteAsync(Encoding.ASCII.GetBytes(chunked ? "1\r\nx\r\n" : "x"));
            await ((Task)started.Task).WaitAsync(TimeSpan.FromMilliseconds(pauseMs))
                .ConfigureAwait(ConfigureAwaitOptions.SuppressThrowing | ConfigureAwaitOptions.ContinueOnCapturedContext);
        }
        if (chunked && !started.Task.IsCompleted) await stream.WriteAsync("0\r\n\r\n"u8.ToArray());
        var at = await started.Task.WaitAsync(TimeSpan.FromSeconds(10));
        return ((long)Stopwatch.GetElapsedTime(clock, at).TotalMilliseconds, engine);
    }

    [Theory]
    [InlineData(true)]
    [InlineData(false)]
    public async Task A_duplex_client_waits_for_one_short_pause_and_not_for_the_budget(bool chunked)
    {
        // One byte, and then nothing until the handler answers.
        var (time, engine) = await RunAsync(new FakeEngine(), TimeSpan.FromSeconds(2), chunked, parts: 2, pauseMs: 5000);
        Assert.InRange(time, 200, 1000);
        Assert.Equal("unreadable", (string?)engine.Of("skip").Single(s => (string?)s["target"] == "/x")["reason"]);
    }

    [Theory]
    [InlineData(true)]
    [InlineData(false)]
    public async Task A_client_that_sends_a_little_all_the_time_waits_for_the_budget_at_most(bool chunked)
    {
        var (time, _) = await RunAsync(new FakeEngine(), TimeSpan.FromMilliseconds(600), chunked, parts: 100, pauseMs: 50);
        Assert.InRange(time, 500, 1800);
    }

    [Fact]
    public async Task Replay_waits_through_a_pause_because_it_needs_the_whole_body()
    {
        var (_, engine) = await RunAsync(new FakeEngine("replay"), TimeSpan.FromSeconds(8), chunked: true, parts: 2, pauseMs: 600);
        Assert.Equal("xx", (string?)engine.Of("start").Single(s => (string?)s["op"] == "op-2")["req"]!["body"]!["text"]);
    }
}
