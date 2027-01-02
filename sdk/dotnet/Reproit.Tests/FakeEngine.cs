using System.Collections.Concurrent;
using System.Net.Sockets;
using System.Text;

namespace ReproitSdk.Tests;

// A loopback listener that speaks the engine side of the NDJSON control protocol.
internal sealed class FakeEngine : IDisposable
{
    private readonly TcpListener _listener = new(IPAddress.Loopback, 0);
    private readonly ConcurrentBag<TcpClient> _clients = [];
    private readonly ConcurrentQueue<JsonObject> _frames = [];
    private readonly JsonObject _ticks;
    private readonly string? _garbage;
    private readonly string? _payload;
    private readonly bool? _capture;
    private readonly string? _metadata;

    public FakeEngine(string mode = "record", JsonObject? ticks = null, string? garbage = null, string? payload = null, bool? captureResponse = null, string? metadata = null)
    {
        (Mode, _ticks, _garbage, _payload, _capture) = (mode, ticks ?? [], garbage, payload, captureResponse);
        _metadata = metadata;
        _listener.Start();
        _ = Task.Run(AcceptLoop);
    }

    public string Mode { get; }

    // The frame types that get no reply, as from an engine that hangs.
    public string[] Silent { get; set; } = [];

    // While it is not complete, the engine reads nothing after the hello, so the socket fills up.
    public Task Reading { get; set; } = Task.CompletedTask;

    public ConcurrentQueue<string> Lines { get; } = [];

    // The `no_wait` of the reply to a `start` frame.
    public Func<JsonObject, bool?> NoWait { get; set; } = _ => null;

    public int LongestLineBytes { get; private set; }

    public string Address => $"127.0.0.1:{((IPEndPoint)_listener.LocalEndpoint).Port}";

    public List<JsonObject> Of(string type) => _frames.Where(f => (string?)f["t"] == type).ToList();

    // The `end` frames once `count` have arrived. They come after the response, so wait for them.
    public async Task<List<JsonObject>> EndsAsync(int count = 1)
    {
        for (var i = 0; i < 100 && Of("end").Count < count; i++) await Task.Delay(20);
        return Of("end");
    }

    // Closes every open connection, as an engine restart would.
    public void DropConnections() => _clients.ToList().ForEach(c => c.Dispose());

    public void Dispose()
    {
        _listener.Stop();
        DropConnections();
    }

    private async Task AcceptLoop()
    {
        try
        {
            while (await _listener.AcceptTcpClientAsync() is { } client)
            {
                _clients.Add(client);
                _ = Task.Run(() => Serve(client));
            }
        }
        catch (Exception ex) when (ex is SocketException or ObjectDisposedException)
        {
            // Dispose stopped the listener.
        }
    }

    private async Task Serve(TcpClient client)
    {
        try
        {
            using var reader = new StreamReader(client.GetStream(), new UTF8Encoding(false));
            while (await reader.ReadLineAsync() is { } line)
            {
                LongestLineBytes = Math.Max(LongestLineBytes, Encoding.UTF8.GetByteCount(line));
                var frame = (JsonObject)JsonNode.Parse(line)!;
                _frames.Enqueue(frame);
                Lines.Enqueue(line);
                var reply = _garbage ?? Reply(frame).ToJsonString();
                if (!Silent.Contains((string?)frame["t"])) await client.GetStream().WriteAsync(Encoding.UTF8.GetBytes(reply + "\n"));
                await Reading;
            }
        }
        catch (Exception ex) when (ex is IOException or ObjectDisposedException or InvalidOperationException)
        {
            // The shim or the test closed the connection.
        }
    }

    private JsonObject Reply(JsonObject frame) => new()
    {
        ["id"] = (long)frame["id"]!,
        ["t"] = (string?)frame["t"] switch { "hello" => "hello", "start" when Mode == "replay" => "ticks", _ => "ok" },
        ["mode"] = Mode,
        ["capture_response"] = _capture,
        ["ticks"] = JsonNode.Parse(_ticks.ToJsonString()),
        ["payload"] = _payload is null ? null : new JsonObject { ["text"] = _payload },
        ["metadata"] = _metadata is null ? null : JsonNode.Parse(_metadata),
        ["no_wait"] = (string?)frame["t"] == "start" ? NoWait(frame) : null,
    };
}
