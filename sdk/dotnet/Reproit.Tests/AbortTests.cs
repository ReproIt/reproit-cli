using System.Net.Sockets;
using Microsoft.AspNetCore.Http.Timeouts;

namespace ReproitSdk.Tests;

// A client that goes away before it has the whole response. Record ends the op with 499, which is no failure and
// no success. Replay sends no `end`, because the replayed request got no answer.
public sealed class AbortTests
{
    private static async Task Left(HttpContext c)
    {
        try { await Task.Delay(Timeout.Infinite, c.RequestAborted); }
        catch (OperationCanceledException) { }
    }

    private static Task Throws(HttpContext c) => Task.Delay(Timeout.Infinite, c.RequestAborted);

    private static async Task Streams(HttpContext c)
    {
        c.Response.StatusCode = c.Request.Query.ContainsKey("bad") ? 502 : 200;
        while (!c.RequestAborted.IsCancellationRequested)
        {
            await c.Response.WriteAsync("tick");
            await c.Response.Body.FlushAsync();
            await Task.Delay(5);
        }
    }

    private static async Task Bug(HttpContext c)
    {
        await Left(c);
        throw new KeyNotFoundException("a bug");
    }

    private static async Task Sized(HttpContext c)
    {
        c.Response.ContentLength = 2;
        await c.Response.WriteAsync("ok");
        await c.Response.Body.FlushAsync();
        await Throws(c);
    }

    // Kestrel does not cancel the token once the response is complete.
    private static async Task Completes(HttpContext c)
    {
        await c.Response.WriteAsync("ok");
        await c.Response.CompleteAsync();
        await Task.Delay(100);
    }

    private static async Task Head(HttpContext c)
    {
        await c.Response.Body.FlushAsync();
        await Left(c);
    }

    // The timeout middleware of ASP.NET Core cancels the same token, and its client still waits.
    private static async Task TimedOut(HttpContext c)
    {
        c.Features.Set<IHttpRequestTimeoutFeature>(new TimeoutFeature());
        await Throws(c);
    }

    private sealed class TimeoutFeature : IHttpRequestTimeoutFeature
    {
        public CancellationToken RequestTimeoutToken => new(true);
        public void DisableTimeout() { }
    }

    // The status and error kind of the op whose client left after it had `read`, or null without an `end`.
    private static async Task<string?> OutcomeAsync(string mode, string request, string? read)
    {
        await using var h = await Harness.StartAsync(new FakeEngine(mode, captureResponse: true), a =>
        {
            a.Map("/left", Left);
            a.Map("/throws", Throws);
            a.Map("/streams", Streams);
            a.Map("/bug", Bug);
            a.Map("/sized", Sized);
            a.Map("/completes", Completes);
            a.Map("/head", Head);
            a.Map("/timeout", TimedOut);
        });
        using (var client = new TcpClient())
        {
            await client.ConnectAsync(IPAddress.Loopback, h.Client.BaseAddress!.Port);
            var stream = client.GetStream();
            await stream.WriteAsync(Encoding.ASCII.GetBytes($"{request} HTTP/1.1\r\nhost: a\r\nx-reproit-op: op1\r\n\r\n"));
            for (var i = 0; i < 100 && h.Engine.Of("start").Count == 0; i++) await Task.Delay(20);
            var (got, buffer) = ("", new byte[4096]);
            while (read is not null && !got.Contains(read, StringComparison.Ordinal))
                got += Encoding.ASCII.GetString(buffer, 0, await stream.ReadAsync(buffer).AsTask().WaitAsync(TimeSpan.FromSeconds(5)));
        }
        for (var i = 0; i < 25 && h.Engine.Of("end").Count == 0; i++) await Task.Delay(20);
        if (h.Engine.Of("end") is not [var end]) return null;
        var outcome = (JsonObject)end["outcome"]!;
        // Never a cut-off body.
        Assert.Equal((int)outcome["status"]! is 200 or 204, outcome.ContainsKey("response"));
        return $"{outcome["status"]} {outcome["error"]?["kind"]}".TrimEnd();
    }

    [Theory]
    [InlineData("GET /left", null)]
    [InlineData("GET /throws", null)]
    [InlineData("GET /streams", "tick")]
    public async Task A_client_that_leaves_early_is_never_a_success(string request, string? read)
    {
        Assert.Equal("499", await OutcomeAsync("record", request, read));
        Assert.Null(await OutcomeAsync("replay", request, read));
    }

    [Theory]
    [InlineData("GET /bug", null, "500 System.Collections.Generic.KeyNotFoundException")]
    [InlineData("GET /timeout", null, "500 System.Threading.Tasks.TaskCanceledException")]
    [InlineData("GET /completes", "0\r\n\r\n", "200")]
    [InlineData("GET /sized", "ok", "200")]
    [InlineData("HEAD /head", "\r\n\r\n", "200")]
    public async Task It_hides_no_failure_and_no_whole_response(string request, string? read, string want)
    {
        Assert.Equal(want, await OutcomeAsync("record", request, read));
        Assert.Equal(want, await OutcomeAsync("replay", request, read));
    }

    [Fact]
    public async Task A_failure_with_a_cut_off_body_stays_a_failure() =>
        Assert.Equal("502", await OutcomeAsync("record", "GET /streams?bad", "tick"));
}
