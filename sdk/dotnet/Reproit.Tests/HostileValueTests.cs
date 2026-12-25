using System.Collections;
using System.Numerics;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Threading.Tasks.Sources;

namespace ReproitSdk.Tests;

// The shared table of host values that must never break a live request, and the async values that only .NET has.
public sealed class HostileValueTests
{
    private sealed class AppError(string message) : Exception(message);
    private sealed class Cycle { public Cycle? Self { get; set; } }
    private sealed class User { public string Name { get; set; } = "u1"; }
    private sealed class BadGetter { public string Name => throw new AppError(GetType().Name); }
    [JsonConverter(typeof(BadConverter))]
    private sealed class BadSerializer;
    private sealed class BadConverter : JsonConverter<BadSerializer>
    {
        public override BadSerializer Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => throw new AppError("read");
        public override void Write(Utf8JsonWriter writer, BadSerializer value, JsonSerializerOptions options) => throw new AppError("write");
    }

    // A ValueTask source that allows one read of its result, as the pooled ones do.
    private sealed class OneShotSource : IValueTaskSource<int>
    {
        public int Reads;
        public int GetResult(short token) => ++Reads == 1 ? 7 : throw new AppError("read twice");
        public ValueTaskSourceStatus GetStatus(short token) => ValueTaskSourceStatus.Succeeded;
        public void OnCompleted(Action<object?> continuation, object? state, short token, ValueTaskSourceOnCompletedFlags flags) => continuation(state);
    }

    private sealed class OneShotSequence : IEnumerable<int>
    {
        public int Reads;
        public IEnumerator<int> GetEnumerator() { Reads++; yield return 1; }
        IEnumerator IEnumerable.GetEnumerator() => GetEnumerator();
    }

    private static readonly TaskCompletionSource<int> Never = new();

    // Runs one value through both hooks and tells whether the app got the same value back.
    private static Func<bool> Both<T>(T value) => () =>
    {
        var claims = Reproit.VerifyAuth("t", _ => value);
        var read = Reproit.RecordValue("v", () => value);
        return typeof(T).IsValueType
            ? value!.Equals(claims) && value.Equals(read)
            : ReferenceEquals(value, claims) && ReferenceEquals(value, read);
    };

    private static Cycle NewCycle()
    {
        var cycle = new Cycle();
        return cycle.Self = cycle;
    }

    private static List<object> Deep()
    {
        var deep = new List<object>();
        for (var i = 0; i < 100_000; i++) deep = [deep];
        return deep;
    }

    private static async IAsyncEnumerable<int> Stream()
    {
        await Task.Yield();
        yield return 1;
    }

    private static readonly Dictionary<string, Func<Func<bool>>> Shared = new()
    {
        ["big_integer"] = () => Both(BigInteger.Pow(10, 40)),
        ["cycle"] = () => Both(NewCycle()),
        ["custom_object"] = () => Both(new User()),
        ["throwing_serializer"] = () => Both(new BadSerializer()),
        ["throwing_getter"] = () => Both(new BadGetter()),
        ["date"] = () => Both(DateTimeOffset.UtcNow),
        ["not_a_number"] = () => Both(double.NaN),
        ["bytes"] = () => Both<byte[]>([0, 255]),
        ["function"] = () => Both(() => 1),
        ["deep_nesting"] = () => Both(Deep()),
        ["lone_surrogate"] = () => Both("a\ud800b"),
        ["pending_async"] = () => Both(Never.Task),
    };

    private static readonly Dictionary<string, (Func<Func<bool>> Build, string Json)> Local = new()
    {
        ["done_task"] = (() => Both(Task.FromResult(new User())), """{"Name":"u1"}"""),
        ["task_as_object"] = (() => Both<object>(Never.Task), "null"),
        ["plain_task"] = (() => Both(Task.CompletedTask), "null"),
        ["pending_value_task"] = (() => Both(new ValueTask<int>(Never.Task)), "null"),
        ["async_sequence"] = (() => Both(Stream()), "null"),
        ["task_in_an_object"] = (() => Both(new { Late = Never.Task }), "null"),
        ["query"] = (() => Both<IEnumerable<int>>(new OneShotSequence()), "null"),
        ["list_as_sequence"] = (() => Both<IEnumerable<int>>(new List<int> { 1 }), "[1]"),
        ["number_out_of_range"] = (() => Both(JsonDocument.Parse("1e999").RootElement.Clone()), "null"),
        ["escaped_lone_surrogate"] = (() => Both(JsonNode.Parse("\"\\ud800\"")!), "null"),
        ["null"] = (() => Both<User?>(null), "null"),
    };

    // Runs `body` in a request and returns the end frame. A blocked request fails the test in 5 s.
    private static async Task<JsonObject> EndAsync(Func<bool> body)
    {
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/v", () => body() ? "same" : "changed"));
        Assert.Equal("same", await h.SendAsync("/v").WaitAsync(TimeSpan.FromSeconds(5)));
        var end = (await h.Engine.EndsAsync()).Single();
        // The next request uses the same connection, so the frame did not cost it.
        Assert.Equal("same", await h.SendAsync("/v").WaitAsync(TimeSpan.FromSeconds(5)));
        Assert.Single(h.Engine.Of("hello"));
        Assert.All(h.Engine.Lines, AssertStrict);
        return end;
    }

    // The engine refuses a number over the range of a double and an escaped half of a surrogate pair.
    private static void AssertStrict(string line)
    {
        var reader = new Utf8JsonReader(Encoding.UTF8.GetBytes(line));
        while (reader.Read())
        {
            if (reader.TokenType == JsonTokenType.Number) Assert.True(double.IsFinite(reader.GetDouble()));
            if (reader.TokenType is JsonTokenType.String or JsonTokenType.PropertyName) Assert.NotNull(reader.GetString());
        }
    }

    public static TheoryData<string, string> SharedCases()
    {
        var file = JsonNode.Parse(File.ReadAllText(Path.Combine(E2eTests.Repo, "sdk", "hostile_values.json")))!;
        var data = new TheoryData<string, string>();
        foreach (var c in file["cases"]!.AsArray()) data.Add((string)c!["name"]!, (string)c["recorded"]!);
        return data;
    }

    [Fact]
    public void Every_shared_case_has_a_builder() =>
        Assert.Equal(SharedCases().Select(c => (string)c[0]).Order(), Shared.Keys.Order());

    [Theory]
    [MemberData(nameof(SharedCases))]
    public async Task A_shared_hostile_value_reaches_the_app_unchanged(string name, string recorded)
    {
        var ticks = (await EndAsync(Shared[name]()))["ticks"]!;
        var (auth, value) = (ticks["auth"]!.AsArray().Single(), ticks["values"]!["v"]!.AsArray().Single());
        Assert.True(recorded is "null" or "json");
        if (recorded == "null") Assert.Equal((null, null), (auth, value));
    }

    [Theory]
    [InlineData("done_task")]
    [InlineData("task_as_object")]
    [InlineData("plain_task")]
    [InlineData("pending_value_task")]
    [InlineData("async_sequence")]
    [InlineData("task_in_an_object")]
    [InlineData("query")]
    [InlineData("list_as_sequence")]
    [InlineData("number_out_of_range")]
    [InlineData("escaped_lone_surrogate")]
    [InlineData("null")]
    public async Task An_async_or_unreadable_value_reaches_the_app_unchanged(string name)
    {
        var (build, json) = Local[name];
        var ticks = (await EndAsync(build()))["ticks"]!;
        Assert.Equal($"[{json}]", ticks["auth"]!.ToJsonString());
        Assert.Equal($"[{json}]", ticks["values"]!["v"]!.ToJsonString());
    }

    [Fact]
    public async Task A_task_keeps_its_place_and_records_its_result_and_its_failure_stays_with_the_app()
    {
        var bug = new AppError("expired");
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/v", async () =>
        {
            var gate = new TaskCompletionSource();
            async Task<User> Verify(Exception? error)
            {
                await gate.Task;
                return error is null ? new User() : throw error;
            }
            var (good, bad) = (Reproit.VerifyAuth("t", _ => Verify(null)), Reproit.VerifyAuth("t", _ => Verify(bug)));
            var sync = Reproit.VerifyAuth("t", _ => 3);
            gate.SetResult();
            var error = await Record.ExceptionAsync(() => bad);
            return $"{(await good).Name},{ReferenceEquals(error, bug)},{sync}";
        }));
        Assert.Equal("u1,True,3", await h.SendAsync("/v").WaitAsync(TimeSpan.FromSeconds(5)));
        Assert.Equal("""[{"Name":"u1"},null,3]""", (await h.EndFrameAsync())["ticks"]!["auth"]!.ToJsonString());
    }

    [Fact]
    public async Task A_value_that_can_be_read_once_is_left_to_the_app()
    {
        var source = new OneShotSource();
        var sequence = new OneShotSequence();
        await using var h = await Harness.StartAsync(new FakeEngine(), a => a.MapGet("/v", async () =>
        {
            var number = await Reproit.VerifyAuth("t", _ => new ValueTask<int>(source, 0));
            return number + Reproit.RecordValue<IEnumerable<int>>("v", () => sequence).Sum();
        }));
        Assert.Equal("8", await h.SendAsync("/v"));
        Assert.Equal((1, 1), (source.Reads, sequence.Reads));
    }

    [Fact]
    public async Task Replay_serves_a_settled_task_and_names_what_it_cannot_serve()
    {
        var ticks = (JsonObject)JsonNode.Parse("""{"auth":[{"Name":"u2"},null,null,"text"],"values":{"n":[5,null],"v":[null]}}""")!;
        static T Called<T>() => throw new AppError("called");
        await using var h = await Harness.StartAsync(new FakeEngine("replay", ticks), a => a.MapGet("/v", async () =>
        {
            var name = (await Reproit.VerifyAuth("t", _ => Called<Task<User>>())).Name;
            var failed = Reproit.VerifyAuth("t", _ => Called<Task<User>>());
            var failure = await Record.ExceptionAsync(() => failed);
            var other = await Record.ExceptionAsync(async () => await Reproit.VerifyAuth("t", _ => Called<ValueTask<User>>()));
            var unfit = Record.Exception(() => Reproit.VerifyAuth("t", _ => Called<User>()));
            var served = await Reproit.RecordValue("n", () => Called<Task<int>>());
            var live = await Reproit.RecordValue("n", () => Task.FromResult(6)) + await Reproit.RecordValue("v", () => ValueTask.FromResult(7));
            return string.Join("|", name, ((AuthReplayException)failure!).Message, ((AuthReplayException)other!).Message,
                ((AuthReplayException)unfit!).Message, served, live);
        }));
        var parts = (await h.SendAsync("/v", "op-1")).Split('|');
        Assert.Equal(["u2", "the recorded auth verification failed"], parts[..2]);
        Assert.StartsWith("VerifyAuth does not record System.Threading.Tasks.ValueTask", parts[2], StringComparison.Ordinal);
        Assert.StartsWith("the recorded auth claims do not fit", parts[3], StringComparison.Ordinal);
        Assert.Equal(["5", "13"], parts[4..]);
    }
}
