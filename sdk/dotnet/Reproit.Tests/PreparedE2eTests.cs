using System.Diagnostics;
using System.Text.RegularExpressions;

namespace ReproitSdk.Tests;

// A failed request that runs statements which Npgsql prepared in an earlier request. The recorded
// connection sends no Parse and no Describe for them, but the fresh replay process does.
public sealed class PreparedE2eTests(Xunit.Abstractions.ITestOutputHelper output)
{
    private static readonly string[] Routes = ["untagged", "tagged", "explicit", "batch"];
    private readonly E2eTests _shell = new(output);

    [Fact]
    public async Task Statements_prepared_by_an_earlier_request_replay_offline()
    {
        var repo = E2eTests.Repo;
        var missing = E2eTests.Tools.FirstOrDefault(t => _shell.Run("which", [t], repo).Code != 0);
        if (missing is not null)
        {
            output.WriteLine($"SKIPPED: {missing} is not installed");
            return;
        }
        var bin = Environment.GetEnvironmentVariable("REPROIT_BIN") ?? Path.Combine(repo, "target/debug/reproit");
        Assert.True(File.Exists(bin), $"reproit binary not found at {bin}: run `cargo build -p reproit-cli` or set REPROIT_BIN");
        var tmp = _shell.Run("realpath", [Directory.CreateTempSubdirectory("reproit-dotnet-pg-").FullName], repo).Out.Trim();
        var (svc, script) = (Path.Combine(tmp, "svc"), Path.Combine(repo, "scripts/e2e-services.sh"));
        Process? proxy = null;
        try
        {
            var started = _shell.Run("bash", [script, "start", svc], repo);
            Assert.Equal(0, started.Code);
            var urls = Regex.Matches(started.Out, @"^(\w+)=(\S+)$", RegexOptions.Multiline)
                .ToDictionary(m => m.Groups[1].Value, m => (string?)m.Groups[2].Value);
            var seed = "CREATE TABLE orders (id int primary key, item text not null, price_cents int, seen int not null default 0); "
                + "INSERT INTO orders VALUES (7,'lamp',NULL),(8,'desk',4900)";
            Assert.Equal(0, _shell.Run("psql", [urls["DATABASE_URL"]!, "-v", "ON_ERROR_STOP=1", "-c", seed], tmp).Code);
            var proj = Directory.CreateDirectory(Path.Combine(tmp, "proj")).FullName;
            var fixture = Path.Combine(repo, "sdk/dotnet/Reproit.Tests/Fixtures/E2ePrepared");
            File.WriteAllText(Path.Combine(proj, "E2ePrepared.csproj"), File.ReadAllText(Path.Combine(fixture, "E2ePrepared.csproj"))
                .Replace("../../../Reproit/Reproit.csproj", Path.Combine(repo, "sdk/dotnet/Reproit/Reproit.csproj"), StringComparison.Ordinal));
            File.Copy(Path.Combine(fixture, "Program.cs"), Path.Combine(proj, "Program.cs"));
            var built = _shell.Run(E2eTests.Dotnet, ["build", proj, "-nologo", "-o", Path.Combine(proj, "out")], proj);
            Assert.True(built.Code == 0, built.Out);
            string[] app = [E2eTests.Dotnet, Path.Combine(proj, "out", "E2ePrepared.dll")];
            Assert.Equal(0, _shell.Run(bin, ["init", "--", .. app], proj).Code);
            var config = Path.Combine(proj, ".reproit", "config.toml");
            File.WriteAllText(config, Regex.Replace(File.ReadAllText(config),
                @"(?m)^(control|http|postgres|redis) = ""127\.0\.0\.1:\d+""", "$1 = \"127.0.0.1:0\""));
            var port = E2eTests.FreePort();
            urls["PORT"] = port.ToString(CultureInfo.InvariantCulture);
            proxy = _shell.Start(bin, ["proxy", "--", .. app], proj, urls, out _);
            using var client = new HttpClient { BaseAddress = new Uri($"http://127.0.0.1:{port}") };
            await E2eTests.WaitForPort(proxy, port);
            foreach (var route in Routes)
            {
                for (var i = 0; i < 4; i++)
                    Assert.Equal(HttpStatusCode.OK, (await client.GetAsync($"/{route}/8")).StatusCode);
                Assert.Equal(HttpStatusCode.InternalServerError, (await client.GetAsync($"/{route}/7")).StatusCode);
            }
            _shell.Run("kill", ["-TERM", proxy.Id.ToString(CultureInfo.InvariantCulture)], proj);
            Assert.True(proxy.WaitForExit(30_000), "reproit proxy did not exit on SIGTERM");
            _shell.Run("bash", [script, "stop", svc], repo);
            var bugs = JsonNode.Parse(_shell.Run(bin, ["bugs", "--json"], proj).Out)!["bugs"]!.AsArray();
            output.WriteLine(bugs.ToJsonString());
            Assert.Equal(Routes.Length, bugs.Count);
            var offline = new Dictionary<string, string?> { ["DATABASE_URL"] = null, ["REDIS_URL"] = null };
            var results = bugs.Select(bug => JsonNode.Parse(_shell.Run(bin, [(string)bug!["id"]!, "--json"], proj, offline).Out)!).ToList();
            results.ForEach(result => output.WriteLine(result.ToJsonString()));
            Assert.All(results, result => Assert.Equal(("still_fails", 0, "System.InvalidCastException"),
                ((string?)result["result"], (int)result["upstream_sockets"]!, (string?)result["error"]!["kind"])));
        }
        finally
        {
            if (proxy is { HasExited: false }) proxy.Kill(true);
            _shell.Run("bash", [script, "stop", svc], repo);
            Directory.Delete(tmp, true);
        }
    }
}
