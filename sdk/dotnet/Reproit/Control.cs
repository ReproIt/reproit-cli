using System.Globalization;
using System.Net.Sockets;
using System.Text.Encodings.Web;
using System.Text.Json;

namespace ReproitSdk;

// The NDJSON connection to the engine. Requests share one socket, so each frame carries an id
// and a pending map hands each reply to the caller that waits for it.
internal sealed class Control(string? address, string? modeHint)
{
    public const string SdkVersion = "0.5.1";

    // The reasons of a `skip` frame, which opens an op for a request or job that cannot be recorded. The
    // engine keeps the calls of that op out of the other ops in flight and writes no capture.
    public const string TooLarge = "too_large";
    public const string Unreadable = "unreadable";

    // The longest line that the engine reads.
    private const int MaxLineBytes = 8 * 1024 * 1024;
    // Past this many unsent bytes, large frames give way to small ones, which bounds memory while the engine hangs.
    private const int MaxBacklogBytes = 64 * 1024 * 1024;
    private const int SmallLineBytes = 64 * 1024;
    // The connection can add `"no_wait":false` to a start after it is encoded.
    private const int NoWaitBytes = 16;
    // The engine takes at most 4000 bytes, so it drops a capture with this reason and counts it as too large.
    private const int RefusedReasonLength = 4001;

    private static readonly TimeSpan ReplayConnectTimeout = TimeSpan.FromSeconds(5);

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
    public TimeSpan ReplayTimeout { get; init; } = TimeSpan.FromSeconds(30);
    public TimeSpan Budget => IsReplay ? ReplayTimeout : RecordTimeout;
    public Breaker Breaker { get; init; } = new(Breaker.Cooldown);
    // Record mode runs without a hung engine. Replay never skips, because it must fail closed.
    public bool Skipping => !IsReplay && Breaker.Blocks;

    // A job replay runs one call as the replayed op. It is one per engine connection.
    private int _jobReplayed;
    public bool JobReplayed => Volatile.Read(ref _jobReplayed) == 1;
    public bool TakeJobReplay() => Interlocked.Exchange(ref _jobReplayed, 1) == 0;

    // Opens an op with a start or skip frame. `frame` runs after the connect, because the hello reply holds the mode.
    // The reply is null when the engine lets the handler run without it.
    public async Task<(Link Link, JsonObject? Reply)> OpenAsync(Func<JsonObject> frame)
    {
        if (IsReplay) return await ExchangeAsync(frame, probe: false);
        if (Volatile.Read(ref _link) is { IsCompletedSuccessfully: true } current && current.Result.Overdue()) Breaker.Trip();
        if (!Breaker.TryEnter(out var probe)) throw new InvalidOperationException("the engine does not answer");
        try
        {
            var opened = await ExchangeAsync(frame, probe);
            // No reply yet proves nothing, and another op can have opened the breaker in the meantime.
            if (opened.Reply is not null) Breaker.Close();
            return opened;
        }
        catch (Exception ex) when (ex is OperationCanceledException or TimeoutException)
        {
            Breaker.Trip();
            throw;
        }
        catch
        {
            Breaker.Close();
            throw;
        }
    }

    private async Task<(Link Link, JsonObject? Reply)> ExchangeAsync(Func<JsonObject> frame, bool probe)
    {
        // The timer starts only when something is awaited, so an op that does not wait costs none.
        using var cts = new CancellationTokenSource();
        var connect = EnsureLink();
        var connected = connect.IsCompletedSuccessfully;
        if (!connected) cts.CancelAfter(Budget);
        var link = await connect.WaitAsync(cts.Token);
        // A socket that is still full after the cooldown answers the probe. One more frame would only grow the queue.
        if (probe && link.Writing) throw new TimeoutException("the engine does not read");
        var start = frame();
        var id = Interlocked.Increment(ref _nextId);
        var line = Encode(start, id, link);
        // A skip always waits, also one that stands in for a start that is too large.
        var isStart = line is not null && (string?)start["t"] == "start";
        line ??= Encode(SkipOf(start), id, link) ?? throw new InvalidOperationException("the frame does not encode");
        try
        {
            if (!isStart)
            {
                if (connected) cts.CancelAfter(Budget);
                return (link, await link.RequestAsync(line, id, cts.Token));
            }
            if (link.SendStart(line, id, probe, Budget) is not { } reply) return (link, null);
            if (connected) cts.CancelAfter(Budget);
            return (link, await link.ReplyAsync(reply, id, cts.Token));
        }
        catch (OperationCanceledException) when (!IsReplay)
        {
            // The engine can still read this start later. Without an end its op stays open and makes later calls ambiguous.
            var end = new JsonObject { ["t"] = "end", ["op"] = (string?)start["op"], ["outcome"] = new JsonObject { ["status"] = 499, ["error"] = null } };
            if (Encode(end, Interlocked.Increment(ref _nextId), link) is { } late) _ = link.Send(late);
            throw;
        }
    }

    // Sends `end` on the connection of its start and waits until it is on the socket, because a signal can end the
    // process as soon as the client has the response. An `acknowledged` end also waits for the reply.
    public async Task EndAsync(Link link, JsonObject end, bool acknowledged)
    {
        var id = Interlocked.Increment(ref _nextId);
        if (EncodeEnd(end, id, link) is not { } line) return;
        if (acknowledged)
        {
            using var cts = new CancellationTokenSource(Budget);
            await link.RequestAsync(line, id, cts.Token);
            return;
        }
        var sent = link.Send(line);
        if (Skipping) return;
        try
        {
            await sent.WaitAsync(RecordTimeout);
        }
        catch (TimeoutException) when (!IsReplay)
        {
            Breaker.Trip();
        }
    }

    // An end that the engine refuses would leave its op open. So an end that does not fit loses its response first,
    // and then its ticks. A capture without its ticks would replay wrong, so the last form makes the engine drop it.
    private MemoryStream? EncodeEnd(JsonObject end, long id, Link link)
    {
        if (Encode(end, id, link) is { } full) return full;
        var outcome = (JsonObject)end["outcome"]!;
        outcome.Remove("response");
        if (Encode(end, id, link) is { } small) return small;
        var bare = new JsonObject { ["status"] = (int)outcome["status"]!, ["error"] = null };
        if (!IsReplay) bare["capture_reason"] = new string('x', RefusedReasonLength);
        return Encode(new JsonObject { ["t"] = "end", ["op"] = (string?)end["op"], ["outcome"] = bare }, id, link);
    }

    // The engine refuses a line over its limit. The op must still open, or its calls go to other ops.
    private static JsonObject SkipOf(JsonObject start) => new()
    {
        ["t"] = "skip",
        ["op"] = (string?)start["op"],
        ["target"] = (string?)(start["req"]?["target"] ?? start["target"]),
        ["reason"] = TooLarge,
    };

    // The line of a frame, or null when it is over a limit or does not encode.
    private static MemoryStream? Encode(JsonObject frame, long id, Link link)
    {
        frame["id"] = id;
        var line = new MemoryStream();
        try
        {
            using var json = new Utf8JsonWriter(line, Wire);
            frame.WriteTo(json);
        }
        catch (Exception)
        {
            // A bad value costs the capture and never the connection, which other ops use.
            return null;
        }
        line.WriteByte((byte)'\n');
        var length = line.Length + NoWaitBytes;
        var fits = line.Length <= SmallLineBytes || (length <= MaxLineBytes && link.BacklogBytes + length <= MaxBacklogBytes);
        return fits ? line : null;
    }

    // One shared connect attempt at a time. A dead link or a failed attempt is replaced on the next call.
    private Task<Link> EnsureLink()
    {
        lock (_sync)
        {
            if (_link is null || _link.IsFaulted || _link.IsCanceled || (_link.IsCompletedSuccessfully && _link.Result.Dead))
            {
                _link = Task.Run(ConnectAsync);
                // Each caller can give up first. The app must then not see an unobserved exception of ours.
                _ = _link.ContinueWith(t => t.Exception, CancellationToken.None, TaskContinuationOptions.OnlyOnFaulted, TaskScheduler.Default);
            }
            return _link;
        }
    }

    private async Task<Link> ConnectAsync()
    {
        using var cts = new CancellationTokenSource(IsReplay ? ReplayConnectTimeout : RecordTimeout);
        var at = address!.LastIndexOf(':');
        var tcp = new TcpClient { NoDelay = true };
        try
        {
            await tcp.ConnectAsync(address[..at], int.Parse(address[(at + 1)..], CultureInfo.InvariantCulture), cts.Token);
            var link = new Link(tcp);
            _ = Task.Run(link.ReadLoopAsync, CancellationToken.None);
            var hello = new JsonObject { ["t"] = "hello", ["sdk"] = "dotnet", ["version"] = SdkVersion };
            var id = Interlocked.Increment(ref _nextId);
            IsReplay = (string?)(await link.RequestAsync(Encode(hello, id, link)!, id, cts.Token))["mode"] == "replay";
            return link;
        }
        catch
        {
            tcp.Dispose();
            throw;
        }
    }
}
