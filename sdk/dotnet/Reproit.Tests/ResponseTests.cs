namespace ReproitSdk.Tests;

public sealed class ResponseTests
{
    private static async Task<(JsonObject Outcome, int Got)> RunAsync(FakeEngine engine, int pad)
    {
        await using var h = await Harness.StartAsync(engine, a => a.MapGet("/r", (HttpContext c) =>
        {
            c.Response.Headers["x-app"] = "1";
            return Results.Json(new { pad = new string('x', pad) });
        }));
        var got = (await h.SendAsync("/r", op: "op1")).Length;
        return ((JsonObject)(await h.EndFrameAsync())["outcome"]!, got);
    }

    [Fact]
    public async Task Flag_on_sends_the_exact_response()
    {
        var (outcome, _) = await RunAsync(new FakeEngine(captureResponse: true), 3);
        var response = (JsonObject)outcome["response"]!;
        Assert.Equal(200, (int)response["status"]!);
        Assert.Equal("""{"pad":"xxx"}""", (string?)response["body"]!["text"]);
        var headers = ((JsonArray)response["headers"]!).Select(h => $"{h![0]}={h[1]}").ToList();
        Assert.Contains("x-app=1", headers);
        Assert.Contains(headers, h => h.StartsWith("content-type=application/json", StringComparison.Ordinal));
    }

    [Theory]
    [InlineData(null)]
    [InlineData(false)]
    public async Task Flag_off_sends_no_response(bool? flag)
    {
        var (outcome, _) = await RunAsync(new FakeEngine(captureResponse: flag), 3);
        Assert.False(outcome.ContainsKey("response"));
    }

    [Fact]
    public async Task Over_the_cap_sends_no_response_and_serves_the_whole_body()
    {
        var (outcome, got) = await RunAsync(new FakeEngine(captureResponse: true), 4 * 1024 * 1024);
        Assert.False(outcome.ContainsKey("response"));
        Assert.Equal((4 * 1024 * 1024) + 10, got);
    }

    [Fact]
    public async Task Replay_always_captures()
    {
        var (outcome, _) = await RunAsync(new FakeEngine("replay"), 3);
        Assert.Equal("""{"pad":"xxx"}""", (string?)outcome["response"]!["body"]!["text"]);
    }
}
