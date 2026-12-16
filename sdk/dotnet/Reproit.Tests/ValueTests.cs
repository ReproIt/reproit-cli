namespace ReproitSdk.Tests;

public sealed class ValueTests
{
    private sealed class Loop
    {
        public Loop? Self { get; set; }
    }

    [Fact]
    public async Task Record_sends_values_in_the_end_frame_in_read_order()
    {
        var n = 0;
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/v", () => string.Join(",",
            Reproit.RecordValue("flags", () => new { beta = true }).beta, Reproit.RecordValue("cache", () => ++n),
            Reproit.RecordValue("cache", () => ++n), Reproit.RecordValue("cache", () => (string?)null))));
        Assert.Equal("True,1,2,", await h.SendAsync("/v"));
        var values = (await h.EndFrameAsync())["ticks"]!["values"]!;
        Assert.Equal("""{"flags":[{"beta":true}],"cache":[1,2,null]}""", values.ToJsonString());
    }

    [Fact]
    public async Task Record_leaves_values_out_when_the_op_read_none()
    {
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/v", () => "ok"));
        await h.SendAsync("/v");
        Assert.Null((await h.EndFrameAsync())["ticks"]!["values"]);
    }

    [Fact]
    public async Task Replay_serves_recorded_values_then_falls_back_to_the_function()
    {
        var ticks = (JsonObject)JsonNode.Parse("""{"values":{"cache":[5,"x"],"flags":[{"beta":true}]}}""")!;
        var live = 0;
        await using var h = await Harness.StartAsync(new FakeEngine("replay", ticks), a => a.MapGet("/v", () => string.Join(",",
            Reproit.RecordValue("cache", () => { live++; return 100; }), Reproit.RecordValue("cache", () => { live++; return 200; }),
            Reproit.RecordValue("cache", () => { live++; return 300; }), Reproit.RecordValue("flags", () => new { beta = false }).beta,
            Reproit.RecordValue("flags", () => new { beta = false }).beta, Reproit.RecordValue("never", () => 7), live)));
        // The second "cache" read holds a string, which does not fit int, so it runs live.
        Assert.Equal("5,200,300,True,False,7,2", await h.SendAsync("/v", "op-1"));
        Assert.Empty((JsonObject)(await h.EndFrameAsync())["ticks"]!);
    }

    [Fact]
    public async Task Replay_serves_a_recorded_null_to_a_nullable_type_without_calling_the_function()
    {
        var ticks = (JsonObject)JsonNode.Parse("""{"values":{"user":[null]}}""")!;
        await using var h = await Harness.StartAsync(new FakeEngine("replay", ticks), a => a.MapGet("/v", () =>
            Reproit.RecordValue<string?>("user", () => throw new InvalidOperationException("called")) ?? "null"));
        Assert.Equal("null", await h.SendAsync("/v", "op-1"));
    }

    [Fact]
    public async Task Outside_an_op_only_the_function_runs_and_nothing_is_sent()
    {
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/v", () => "ok"));
        Assert.Equal(3, Reproit.RecordValue("x", () => 3));
        await h.SendAsync("/v");
        Assert.Equal(0, (await h.EndFrameAsync())["ticks"]!["values"]?.AsArray().Count ?? 0);
        Assert.Single(h.Engine.Of("end"));
    }

    [Fact]
    public async Task A_value_that_does_not_serialize_records_as_null_and_keeps_later_reads_in_order()
    {
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/v", () =>
        {
            var loop = new Loop();
            loop.Self = loop;
            var same = ReferenceEquals(loop, Reproit.RecordValue("g", () => loop));
            return $"{same},{Reproit.RecordValue("g", () => 9)}";
        }));
        Assert.Equal("True,9", await h.SendAsync("/v"));
        Assert.Equal("""{"g":[null,9]}""", (await h.EndFrameAsync())["ticks"]!["values"]!.ToJsonString());
    }

    [Theory]
    [InlineData("")]
    [InlineData("bad\nname")]
    [InlineData("bad\u0000name")]
    public async Task A_bad_name_is_never_recorded_and_stays_live_in_replay(string name)
    {
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/v", () =>
            Reproit.RecordValue(name, () => 1) + Reproit.RecordValue(new string('n', 257), () => 2) + Reproit.RecordValue("ok", () => 3)));
        Assert.Equal(6, int.Parse(await h.SendAsync("/v"), CultureInfo.InvariantCulture));
        Assert.Equal("""{"ok":[3]}""", (await h.EndFrameAsync())["ticks"]!["values"]!.ToJsonString());

        var ticks = (JsonObject)JsonNode.Parse(new JsonObject { [name] = new JsonArray(50) }.ToJsonString())!;
        await using var r = await Harness.StartAsync(new FakeEngine("replay", ticks), a => a.MapGet("/v", () => Reproit.RecordValue(name, () => 1)));
        Assert.Equal("1", await r.SendAsync("/v", "op-1"));
    }
}
