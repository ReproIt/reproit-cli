namespace ReproitSdk.Tests;

// A frame or an error that cannot be recorded costs a capture and never a request or the connection.
public sealed class FrameGuardTests
{
    private sealed class BadMessage : Exception
    {
        public override string Message => throw new InvalidOperationException("message getter");
        public override string? StackTrace => throw new InvalidOperationException("stack getter");
    }

    private sealed class NullMessage : Exception
    {
        public override string Message => null!;
    }

    public static TheoryData<Exception, string> Errors => new()
    {
        { new BadMessage(), "the message of the error is not readable" },
        { new NullMessage(), "" },
    };

    [Theory]
    [MemberData(nameof(Errors), DisableDiscoveryEnumeration = true)]
    public async Task An_error_with_a_broken_message_reaches_the_app_unchanged(Exception bug, string message)
    {
        using var engine = new FakeEngine();
        Control.Instance = TestControl.New(engine.Address, engine.Mode);
        var middleware = new ReproitMiddleware(_ => throw bug);
        Assert.Same(bug, await Record.ExceptionAsync(() => middleware.InvokeAsync(new DefaultHttpContext { Request = { Path = "/x" } })));
        Assert.Same(bug, await Record.ExceptionAsync(() => ReproitJob.RunAsync("bad-message", 1, Task (int _) => throw bug)));
        var ends = await engine.EndsAsync(2);
        Assert.Equal([message, message], ends.Select(e => (string?)e["outcome"]!["error"]!["message"]));
        Assert.Equal([bug.GetType().FullName, bug.GetType().FullName], ends.Select(e => (string?)e["outcome"]!["error"]!["kind"]));
    }

    [Fact]
    public async Task An_end_over_the_line_limit_still_closes_its_op_and_cannot_become_a_capture()
    {
        var big = new string('x', 3 * 1024 * 1024);
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/v", () =>
            Enumerable.Range(0, 3).Sum(_ => Reproit.RecordValue("v", () => big).Length)));
        Assert.Equal(big.Length * 3, int.Parse(await h.SendAsync("/v"), CultureInfo.InvariantCulture));
        var end = await h.EndFrameAsync();
        Assert.Equal((string?)h.Engine.Of("start").Single()["op"], (string?)end["op"]);
        // The engine refuses a reason over 4000 bytes, so it drops the capture that lost its ticks.
        Assert.Equal((200, 4001, false), ((int)end["outcome"]!["status"]!, ((string)end["outcome"]!["capture_reason"]!).Length, end.ContainsKey("ticks")));
    }

    [Fact]
    public async Task A_response_that_does_not_fit_the_line_is_left_out_and_the_ticks_stay()
    {
        await using var h = await Harness.StartAsync(new FakeEngine(captureResponse: true), a => a.MapGet("/v", () =>
            Reproit.RecordValue("v", () => 1) + new string('\0', 2 * 1024 * 1024)));
        Assert.Equal((2 * 1024 * 1024) + 1, (await h.SendAsync("/v")).Length);
        var end = await h.EndFrameAsync();
        Assert.False(end["outcome"]!.AsObject().ContainsKey("response"));
        Assert.Equal("""{"v":[1]}""", end["ticks"]!["values"]!.ToJsonString());
    }

    [Fact]
    public async Task A_frame_that_does_not_encode_keeps_the_connection()
    {
        using var engine = new FakeEngine();
        var control = TestControl.New(engine.Address, engine.Mode);
        // The node holds half of a surrogate pair, which throws only when a writer reads it.
        static JsonNode Bad() => JsonNode.Parse("\"\\ud800\"")!;
        var (link, _) = await control.OpenAsync(() => new JsonObject { ["t"] = "start", ["op"] = "op-1", ["req"] = new JsonObject { ["target"] = "/x", ["body"] = Bad() } });
        var end = new JsonObject { ["t"] = "end", ["op"] = "op-1", ["outcome"] = new JsonObject { ["status"] = 500, ["error"] = null }, ["ticks"] = Bad() };
        await control.EndAsync(link, end, acknowledged: false);
        Assert.Equal(("op-1", "/x"), ((string?)engine.Of("skip").Single()["op"], (string?)engine.Of("skip").Single()["target"]));
        Assert.Equal((500, false), ((int)(await engine.EndsAsync()).Single()["outcome"]!["status"]!, link.Dead));
    }

    [Fact]
    public async Task A_null_name_or_reason_does_not_throw_inside_an_op()
    {
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/v", () =>
        {
            Reproit.Assert(false, null!);
            return Reproit.RecordValue(null!, () => 4);
        }));
        Assert.Equal("4", await h.SendAsync("/v"));
        Assert.Equal("", (string?)(await h.EndFrameAsync())["outcome"]!["capture_reason"]);
    }
}
