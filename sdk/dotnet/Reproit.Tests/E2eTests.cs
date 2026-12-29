using System.Diagnostics;
using System.Net.Sockets;
using System.Runtime.CompilerServices;
using System.Text.RegularExpressions;

namespace ReproitSdk.Tests;

// The golden flow against the real `reproit` binary, a real Postgres and Redis, and the example app.
public sealed class E2eTests(Xunit.Abstractions.ITestOutputHelper output)
{
    internal static readonly string Repo = Path.GetFullPath(Path.Combine(Path.GetDirectoryName(Src())!, "..", "..", ".."));
    internal static readonly string Dotnet = Environment.GetEnvironmentVariable("DOTNET_HOST_PATH") ?? "dotnet";
    private const int Overlapping = 10;
    internal static readonly string[] Tools = ["initdb", "pg_ctl", "psql", "redis-server", "redis-cli"];
    private static string Src([CallerFilePath] string path = "") => path;

    internal Process Start(string file, string[] args, string cwd, Dictionary<string, string?>? env, out Func<string> stdout)
    {
        var psi = new ProcessStartInfo(file) { WorkingDirectory = cwd, RedirectStandardOutput = true, RedirectStandardError = true };
        args.ToList().ForEach(psi.ArgumentList.Add);
        foreach (var (key, value) in env ?? [])
            if (value is null) psi.Environment.Remove(key); else psi.Environment[key] = value;
        var process = Process.Start(psi)!;
        var text = new StringBuilder();
        process.OutputDataReceived += (_, e) => text.AppendLine(e.Data);
        process.ErrorDataReceived += (_, e) => output.WriteLine(e.Data ?? "");
        process.BeginOutputReadLine();
        process.BeginErrorReadLine();
        stdout = text.ToString;
        return process;
    }

    internal (int Code, string Out) Run(string file, string[] args, string cwd, Dictionary<string, string?>? env = null)
    {
        using var process = Start(file, args, cwd, env, out var stdout);
        Assert.True(process.WaitForExit(600_000), $"{file} {string.Join(' ', args)} timed out");
        process.WaitForExit();
        return (process.ExitCode, stdout());
    }

    /// <summary>From the range of <c>free_port</c> in scripts/e2e-services.sh: the OS never gives it to a
    /// <c>listen(0)</c> of the proxy or to a connection before the app binds it.</summary>
    internal static int FreePort()
    {
        for (var tries = 0; tries < 200; tries++)
        {
            using var probe = new TcpListener(IPAddress.Loopback, Random.Shared.Next(2000, 10000));
            try
            {
                probe.Start();
                return ((IPEndPoint)probe.LocalEndpoint).Port;
            }
            catch (SocketException)
            {
                // In use, so try another one.
            }
        }
        throw new InvalidOperationException("no free port from 2000 to 9999");
    }

    internal static async Task WaitForPort(Process proxy, int port)
    {
        for (var i = 0; i < 300 && !proxy.HasExited; i++)
        {
            using var probe = new TcpClient();
            var connect = probe.ConnectAsync(IPAddress.Loopback, port);
            await Task.WhenAny(connect);
            if (connect.IsCompletedSuccessfully)
                break;
            await Task.Delay(200);
        }
    }

    [Fact]
    public async Task Golden_flow_record_replay_fix_keep_check()
    {
        var missing = Tools.FirstOrDefault(t => Run("which", [t], Repo).Code != 0);
        if (missing is not null)
        {
            output.WriteLine($"SKIPPED: {missing} is not installed");
            return;
        }
        var bin = Environment.GetEnvironmentVariable("REPROIT_BIN") ?? Path.Combine(Repo, "target/debug/reproit");
        Assert.True(File.Exists(bin), $"reproit binary not found at {bin}: run `cargo build -p reproit-cli` or set REPROIT_BIN");
        var tmp = Run("realpath", [Directory.CreateTempSubdirectory("reproit-dotnet-e2e-").FullName], Repo).Out.Trim();
        var svc = Path.Combine(tmp, "svc");
        var script = Path.Combine(Repo, "scripts/e2e-services.sh");
        Process? proxy = null;
        WebApplication? mock = null;
        try
        {
            var started = Run("bash", [script, "start", svc], Repo);
            Assert.Equal(0, started.Code);
            var urls = Regex.Matches(started.Out, @"^(\w+)=(\S+)$", RegexOptions.Multiline).ToDictionary(m => m.Groups[1].Value, m => (string?)m.Groups[2].Value);
            var seed = "CREATE TABLE orders (id int primary key, item text not null, price_cents int); INSERT INTO orders VALUES (7,'lamp',NULL),(8,'desk',4900)";
            Assert.Equal(0, Run("psql", [urls["DATABASE_URL"]!, "-v", "ON_ERROR_STOP=1", "-c", seed], tmp).Code);
            Assert.Equal(0, Run("redis-cli", ["-u", urls["REDIS_URL"]!, "SET", "discount:7", "10"], tmp).Code);
            var builder = WebApplication.CreateBuilder();
            builder.Logging.ClearProviders();
            builder.WebHost.UseUrls("http://127.0.0.1:0");
            mock = builder.Build();
            // Holds each request until all of them are in flight. They overlap, and each capture still has only its own calls.
            var (arrived, all) = (0, new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously));
            mock.MapGet("/rates", async () =>
            {
                if (Interlocked.Increment(ref arrived) == Overlapping) all.SetResult();
                await all.Task.WaitAsync(TimeSpan.FromSeconds(20));
                return Results.Json(new { rate = 1.5 });
            });
            await mock.StartAsync();
            var proj = Directory.CreateDirectory(Path.Combine(tmp, "proj")).FullName;
            var example = Path.Combine(Repo, "sdk/dotnet/Reproit.Tests/Fixtures/E2eApp");
            File.WriteAllText(Path.Combine(proj, "E2eApp.csproj"), File.ReadAllText(Path.Combine(example, "E2eApp.csproj"))
                .Replace("../../../Reproit/Reproit.csproj", Path.Combine(Repo, "sdk/dotnet/Reproit/Reproit.csproj"), StringComparison.Ordinal));
            var buggy = File.ReadAllText(Path.Combine(example, "Program.cs"));
            var fixedSource = buggy.Replace("var price = rows.GetInt32(2);", "var price = rows.IsDBNull(2) ? 0 : rows.GetInt32(2);", StringComparison.Ordinal);
            Assert.NotEqual(buggy, fixedSource);
            void Build(string source)
            {
                File.WriteAllText(Path.Combine(proj, "Program.cs"), source);
                var built = Run(Dotnet, ["build", proj, "-nologo", "-o", Path.Combine(proj, "out")], proj);
                Assert.True(built.Code == 0, built.Out);
            }
            Build(buggy);
            string[] app = [Dotnet, Path.Combine(proj, "out", "E2eApp.dll")];
            Assert.Equal(0, Run(bin, ["init", "--", .. app], proj).Code);
            var config = Path.Combine(proj, ".reproit", "config.toml");
            File.WriteAllText(config, Regex.Replace(File.ReadAllText(config), @"(?m)^(control|http|postgres|redis) = ""127\.0\.0\.1:\d+""", "$1 = \"127.0.0.1:0\""));
            var port = FreePort();
            urls["MOCK_URL"] = mock.Urls.First();
            urls["PORT"] = port.ToString(System.Globalization.CultureInfo.InvariantCulture);
            proxy = Start(bin, ["proxy", "--", .. app], proj, urls, out _);
            using var client = new HttpClient { BaseAddress = new Uri($"http://127.0.0.1:{port}") };
            await WaitForPort(proxy, port);
            var responses = await Task.WhenAll(Enumerable.Range(0, Overlapping).Select(i => client.GetAsync(i == 5 ? "/orders/7" : "/orders/8")));
            Assert.Equal(HttpStatusCode.InternalServerError, responses[5].StatusCode);
            Assert.Equal(Overlapping - 1, responses.Count(r => r.StatusCode == HttpStatusCode.OK));
            Run("kill", ["-TERM", proxy.Id.ToString(System.Globalization.CultureInfo.InvariantCulture)], proj);
            Assert.True(proxy.WaitForExit(30_000), "reproit proxy did not exit on SIGTERM");
            Run("bash", [script, "stop", svc], Repo);
            await mock.StopAsync();
            var id = (string)JsonNode.Parse(Run(bin, ["bugs", "--json"], proj).Out)!["bugs"]!.AsArray().Single()!["id"]!;
            var offline = new Dictionary<string, string?> { ["DATABASE_URL"] = null, ["REDIS_URL"] = null, ["MOCK_URL"] = urls["MOCK_URL"] };
            JsonNode Replay() => JsonNode.Parse(Run(bin, [id, "--json"], proj, offline).Out)!;
            var failing = Replay();
            Assert.Equal(("still_fails", 0, "System.InvalidCastException"), ((string?)failing["result"], (int)failing["upstream_sockets"]!, (string?)failing["error"]!["kind"]));
            Build(fixedSource);
            Assert.Equal("fixed", (string?)Replay()["result"]);
            Assert.Equal(0, Run(bin, ["keep", id], proj, offline).Code);
            var pass = Run(bin, ["check"], proj, offline);
            Assert.True(pass.Code == 0 && pass.Out.Contains("PASS", StringComparison.Ordinal), pass.Out);
            Build(buggy);
            var regression = Run(bin, ["check"], proj, offline);
            Assert.True(regression.Code == 1 && regression.Out.Contains("REGRESSION", StringComparison.Ordinal), regression.Out);
        }
        finally
        {
            if (proxy is { HasExited: false }) proxy.Kill(true);
            if (mock is not null) await mock.DisposeAsync();
            Run("bash", [script, "stop", svc], Repo);
            Directory.Delete(tmp, true);
        }
    }
}
