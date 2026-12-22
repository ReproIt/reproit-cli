using System.Text.RegularExpressions;

namespace ReproitSdk.Tests;

// The queue worker fixture: the real process exit, then the golden flow with the real `reproit` binary.
public sealed class JobE2eTests(Xunit.Abstractions.ITestOutputHelper output)
{
    private readonly E2eTests _shell = new(output);

    // Copies the worker into `proj` and returns a build step for a version of its source.
    private (string Source, Action<string> Build, string[] App) Worker(string proj)
    {
        var fixture = Path.Combine(E2eTests.Repo, "sdk/dotnet/Reproit.Tests/Fixtures/E2eWorker");
        var sdk = Path.Combine(E2eTests.Repo, "sdk/dotnet/Reproit/Reproit.csproj");
        File.WriteAllText(Path.Combine(proj, "E2eWorker.csproj"), File.ReadAllText(Path.Combine(fixture, "E2eWorker.csproj"))
            .Replace("../../../Reproit/Reproit.csproj", sdk, StringComparison.Ordinal));
        void Build(string source)
        {
            File.WriteAllText(Path.Combine(proj, "Program.cs"), source);
            var built = _shell.Run(E2eTests.Dotnet, ["build", proj, "-nologo", "-o", Path.Combine(proj, "out")], proj);
            Assert.True(built.Code == 0, built.Out);
        }
        return (File.ReadAllText(Path.Combine(fixture, "Program.cs")), Build,
            [E2eTests.Dotnet, Path.Combine(proj, "out", "E2eWorker.dll")]);
    }

    [Fact]
    public async Task ReplayAsync_exits_0_after_a_failed_job_and_1_without_ticks()
    {
        var proj = Directory.CreateTempSubdirectory("reproit-dotnet-exit-").FullName;
        try
        {
            var (source, build, app) = Worker(proj);
            build(source);
            // No queue and no database: a worker that goes past ReplayAsync, or waits for a consumer, fails.
            (int Code, string Out) Replay(FakeEngine engine) => _shell.Run(app[0], app[1..], proj, new()
            {
                ["REPROIT_MODE"] = "replay",
                ["REPROIT_CONTROL"] = engine.Address,
                ["REPROIT_REPLAY_JOB"] = "price-order",
                ["REPROIT_REPLAY_OP"] = "op-1",
                ["DATABASE_URL"] = "postgres://a:b@127.0.0.1:1/none",
                ["QUEUE_URL"] = null,
            });
            using var good = new FakeEngine("replay", payload: """{"Id":7}""");
            Assert.Equal(0, Replay(good).Code);
            Assert.Equal(500, (int)(await good.EndsAsync()).Single()["outcome"]!["status"]!);
            using var bad = new FakeEngine("replay");
            Assert.Equal(1, Replay(bad).Code);
            Assert.Empty(bad.Of("end"));
        }
        finally
        {
            Directory.Delete(proj, true);
        }
    }

    [Fact]
    public void Queue_job_record_replay_fix_keep_check()
    {
        // The services script needs bash and the recorder stops on Unix signals.
        if (OperatingSystem.IsWindows())
        {
            output.WriteLine("SKIPPED: needs a Unix shell");
            return;
        }
        var repo = E2eTests.Repo;
        var missing = E2eTests.Tools.FirstOrDefault(t => _shell.Run("which", [t], repo).Code != 0);
        if (missing is not null)
        {
            output.WriteLine($"SKIPPED: {missing} is not installed");
            return;
        }
        var bin = Environment.GetEnvironmentVariable("REPROIT_BIN") ?? Path.Combine(repo, "target/debug/reproit");
        Assert.True(File.Exists(bin), $"reproit binary not found at {bin}: run `cargo build -p reproit-cli` or set REPROIT_BIN");
        var created = Directory.CreateTempSubdirectory("reproit-dotnet-job-").FullName;
        var tmp = _shell.Run("realpath", [created], repo).Out.Trim();
        var svc = Path.Combine(tmp, "svc");
        var script = Path.Combine(repo, "scripts/e2e-services.sh");
        try
        {
            var started = _shell.Run("bash", [script, "start", svc], repo);
            Assert.Equal(0, started.Code);
            var urls = Regex.Matches(started.Out, @"^(\w+)=(\S+)$", RegexOptions.Multiline)
                .ToDictionary(m => m.Groups[1].Value, m => (string?)m.Groups[2].Value);
            urls["QUEUE_URL"] = urls["REDIS_URL"];
            var seed = "CREATE TABLE orders (id int primary key, price_cents int); INSERT INTO orders VALUES (7,NULL),(8,4900)";
            Assert.Equal(0, _shell.Run("psql", [urls["DATABASE_URL"]!, "-v", "ON_ERROR_STOP=1", "-c", seed], tmp).Code);
            string[][] commands =
            [
                ["SET", "discount:7", "10"],
                ["RPUSH", "orders", """{"Id":"m-1","Order":7}""", """{"Id":"m-2","Order":8}"""],
            ];
            foreach (var command in commands)
                Assert.Equal(0, _shell.Run("redis-cli", ["-u", urls["REDIS_URL"]!, .. command], tmp).Code);
            var proj = Directory.CreateDirectory(Path.Combine(tmp, "proj")).FullName;
            var (buggy, build, app) = Worker(proj);
            var fixedSource = buggy.Replace("rows.GetInt32(0);", "rows.IsDBNull(0) ? 0 : rows.GetInt32(0);", StringComparison.Ordinal);
            Assert.NotEqual(buggy, fixedSource);
            build(buggy);
            Assert.Equal(0, _shell.Run(bin, ["init", "--", .. app], proj).Code);
            var config = Path.Combine(proj, ".reproit", "config.toml");
            File.WriteAllText(config, Regex.Replace(File.ReadAllText(config),
                @"(?m)^(control|http|postgres|redis) = ""127\.0\.0\.1:\d+""", "$1 = \"127.0.0.1:0\""));
            // The worker drains the queue and exits, which ends the recording.
            var recorded = _shell.Run(bin, ["proxy", "--", .. app], proj, urls);
            Assert.True(recorded.Out.Contains("priced m-2", StringComparison.Ordinal), recorded.Out);
            _shell.Run("bash", [script, "stop", svc], repo);
            var id = (string)JsonNode.Parse(_shell.Run(bin, ["bugs", "--json"], proj).Out)!["bugs"]!.AsArray().Single()!["id"]!;
            var offline = new Dictionary<string, string?> { ["DATABASE_URL"] = null, ["REDIS_URL"] = null, ["QUEUE_URL"] = null };
            JsonNode Replay() => JsonNode.Parse(_shell.Run(bin, [id, "--json"], proj, offline).Out)!;
            var failing = Replay();
            Assert.Equal(("still_fails", 0, "System.InvalidCastException"),
                ((string?)failing["result"], (int)failing["upstream_sockets"]!, (string?)failing["error"]!["kind"]));
            build(fixedSource);
            Assert.Equal("fixed", (string?)Replay()["result"]);
            Assert.Equal(0, _shell.Run(bin, ["keep", id], proj, offline).Code);
            var pass = _shell.Run(bin, ["check"], proj, offline);
            Assert.True(pass.Code == 0 && pass.Out.Contains("PASS", StringComparison.Ordinal), pass.Out);
            build(buggy);
            var regression = _shell.Run(bin, ["check"], proj, offline);
            Assert.True(regression.Code == 1 && regression.Out.Contains("REGRESSION", StringComparison.Ordinal), regression.Out);
        }
        finally
        {
            _shell.Run("bash", [script, "stop", svc], repo);
            Directory.Delete(tmp, true);
        }
    }
}
