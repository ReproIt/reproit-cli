using System.Collections.Concurrent;
using System.Globalization;
using System.Net.Sockets;
using System.Text.Encodings.Web;
using System.Text.Json;

namespace ReproitSdk;

// The NDJSON connection to the engine. Requests share one socket, so each frame carries an id
// and a pending map hands each reply to the caller that waits for it.
internal sealed class Control(string? address, string? modeHint)
{
    public const string SdkVersion = "0.4.7";

    // The reasons of a `skip` frame, which opens an op for a request or job that cannot be recorded. The
    // engine keeps the calls of that op out of the other ops in flight and writes no capture.
    public const string TooLarge = "too_large";
    public const string Unreadable = "unreadable";

    // The longest line that the engine reads.
    private const int MaxLineBytes = 8 * 1024 * 1024;

    // The default encoder escapes all text outside ASCII, which makes a Cyrillic body three times as
    // large, and the engine refuses a line over 8 MiB. No browser reads a frame, so this is safe.
    private static readonly JsonWriterOptions Wire = new() { Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping };

    private readonly object _sync = new();
    private long _nextId;
    private Task<Link>? _link;

    // Tests swap this to point the shim at a fake engine.
    public static Control Instance { get; set; } = new(
        Environment.GetEnvironmentVariable("REPROIT_CONTROL"), Environment.GetEnvironmentVariable("REPROIT_MODE"));

    public bool Enabled => !string.IsNullOrEmpty(address);
    // The mode from the last hello reply, or the environment hint before the first hello.
    public bool IsReplay { get; private set; } = modeHint == "replay";
    public TimeSpan RecordTimeout { get; init; } = TimeSpan.FromSeconds(2);

    // A job replay runs one call as the replayed op. It is one per engine connection.
    private int _jobReplayed;
    public bool JobReplayed => Volatile.Read(ref _jobReplayed) == 1;
    public bool TakeJobReplay() => Interlocked.Exchange(ref _jobReplayed, 1) == 0;

    public async Task ConnectAsync(CancellationToken ct) => await EnsureLink().WaitAsync(ct);
    public async Task<JsonObject> RequestAsync(JsonObject frame, CancellationToken ct) =>
        await SendAsync(await EnsureLink().WaitAsync(ct), frame, ct);

    // Sends a frame without a waiter: the reply has no id in the pending map and is dropped.
    public async Task NotifyAsync(JsonObject frame, CancellationToken ct) =>
        Write(await EnsureLink().WaitAsync(ct), frame, Interlocked.Increment(ref _nextId));

    // One shared connect attempt at a time. A dead link or a failed attempt is replaced on the next call.
    private Task<Link> EnsureLink()
    {
        lock (_sync)
        {
            if (_link is null || _link.IsFaulted || _link.IsCanceled || (_link.IsCompletedSuccessfully && _link.Result.Dead))
                _link = Task.Run(ConnectAsync);
            return _link;
        }
    }

    private async Task<Link> ConnectAsync()
    {
        using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(5));
        var at = address!.LastIndexOf(':');
        var tcp = new TcpClient { NoDelay = true, SendTimeout = 2000 };
        try
        {
            await tcp.ConnectAsync(address[..at], int.Parse(address[(at + 1)..], CultureInfo.InvariantCulture), cts.Token);
            var link = new Link(tcp);
            _ = Task.Run(() => ReadLoopAsync(link), CancellationToken.None);
            var hello = new JsonObject { ["t"] = "hello", ["sdk"] = "dotnet", ["version"] = SdkVersion };
            IsReplay = (string?)(await SendAsync(link, hello, cts.Token))["mode"] == "replay";
            return link;
        }
        catch
        {
            tcp.Dispose();
            throw;
        }
    }

    private async Task<JsonObject> SendAsync(Link link, JsonObject frame, CancellationToken ct)
    {
        var id = Interlocked.Increment(ref _nextId);
        var waiter = link.Pending[id] = new(TaskCreationOptions.RunContinuationsAsynchronously);
        try
        {
            Write(link, frame, id);
            var reply = await waiter.Task.WaitAsync(ct);
            return (string?)reply["t"] == "error" ? throw new InvalidOperationException((string?)reply["message"]) : reply;
        }
        finally
        {
            link.Pending.TryRemove(id, out _);
        }
    }

    // A short blocking write keeps frames from interleaving. SendTimeout bounds a stuck engine.
    private static void Write(Link link, JsonObject frame, long id)
    {
        frame["id"] = id;
        try
        {
            using var line = Encode(frame);
            if (line.Length > MaxLineBytes && (string?)frame["t"] == "start")
            {
                // The engine refuses the line. Its op must still open, or its calls go to other ops.
                using var skip = Encode(new JsonObject
                {
                    ["id"] = id,
                    ["t"] = "skip",
                    ["op"] = (string?)frame["op"],
                    ["target"] = (string?)frame["req"]!["target"],
                    ["reason"] = TooLarge,
                });
                line.SetLength(0);
                skip.WriteTo(line);
            }
            lock (link) link.Tcp.GetStream().Write(line.GetBuffer().AsSpan(0, (int)line.Length));
        }
        catch
        {
            link.Dead = true;
            link.Tcp.Dispose();
            throw;
        }
    }

    private static MemoryStream Encode(JsonObject frame)
    {
        var line = new MemoryStream();
        using (var json = new Utf8JsonWriter(line, Wire)) frame.WriteTo(json);
        line.WriteByte((byte)'\n');
        return line;
    }

    private static async Task ReadLoopAsync(Link link)
    {
        try
        {
            using var reader = new StreamReader(link.Tcp.GetStream(), new UTF8Encoding(false));
            while (await reader.ReadLineAsync() is { } line) Deliver(link, line);
        }
        catch (Exception ex) when (ex is IOException or ObjectDisposedException or InvalidOperationException)
        {
            // The socket dropped: pending callers fail below and the next request reconnects.
        }
        finally
        {
            link.Dead = true;
            foreach (var waiter in link.Pending.Values)
                waiter.TrySetException(new IOException("control connection closed"));
        }
    }

    private static void Deliver(Link link, string line)
    {
        try
        {
            if (JsonNode.Parse(line) is JsonObject frame && frame["id"] is JsonValue id && link.Pending.TryGetValue((long)id, out var waiter))
                waiter.TrySetResult(frame);
        }
        catch (Exception ex) when (ex is JsonException or InvalidCastException)
        {
            // A garbage line has no id to answer, so its caller times out and fails open.
        }
    }

    private sealed class Link(TcpClient tcp)
    {
        public readonly TcpClient Tcp = tcp;
        public readonly ConcurrentDictionary<long, TaskCompletionSource<JsonObject>> Pending = new();
        public volatile bool Dead;
    }
}
