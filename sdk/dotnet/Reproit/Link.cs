using System.Collections.Concurrent;
using System.Net.Sockets;
using System.Text.Json;

namespace ReproitSdk;

// One TCP connection to the engine. Writes go out in call order and never block the caller, so an engine
// that stops reading cannot hold the threads of the app.
internal sealed class Link(TcpClient tcp)
{
    private readonly object _lock = new();
    private readonly ConcurrentDictionary<long, TaskCompletionSource<JsonObject>> _pending = new();
    private Task<bool> _tail = Task.FromResult(true);
    private long _backlogBytes;
    private volatile bool _dead;

    public bool Dead => _dead;
    public long BacklogBytes => Interlocked.Read(ref _backlogBytes);
    public bool Writing { get { lock (_lock) return !_tail.IsCompleted; } }

    // Queues one line. The task never faults: false means that the connection is lost.
    public Task<bool> Send(MemoryStream line)
    {
        lock (_lock)
        {
            Interlocked.Add(ref _backlogBytes, line.Length);
            return _tail = WriteAsync(_tail, line);
        }
    }

    public async Task<JsonObject> RequestAsync(MemoryStream line, long id, CancellationToken ct)
    {
        var waiter = _pending[id] = new(TaskCreationOptions.RunContinuationsAsynchronously);
        try
        {
            _ = Send(line);
            // The connection can be lost before the waiter was added, and then nobody else fails it.
            if (_dead) Fail(waiter);
            var reply = await waiter.Task.WaitAsync(ct);
            return (string?)reply["t"] == "error" ? throw new InvalidOperationException((string?)reply["message"]) : reply;
        }
        finally
        {
            _pending.TryRemove(id, out _);
        }
    }

    // No SynchronizationContext of the app may delay a frame.
    private async Task<bool> WriteAsync(Task<bool> before, MemoryStream line)
    {
        try
        {
            if (!await before.ConfigureAwait(false)) return false;
            await tcp.GetStream().WriteAsync(line.GetBuffer().AsMemory(0, (int)line.Length)).ConfigureAwait(false);
            return true;
        }
        catch (Exception)
        {
            // The socket is lost. Pending callers fail and the next request connects again.
            Close();
            return false;
        }
        finally
        {
            Interlocked.Add(ref _backlogBytes, -line.Length);
        }
    }

    public async Task ReadLoopAsync()
    {
        try
        {
            using var reader = new StreamReader(tcp.GetStream(), new UTF8Encoding(false));
            while (await reader.ReadLineAsync() is { } line) Deliver(line);
        }
        catch (Exception ex) when (ex is IOException or ObjectDisposedException or InvalidOperationException)
        {
            // The socket dropped: pending callers fail below and the next request reconnects.
        }
        finally
        {
            Close();
        }
    }

    public void Close()
    {
        _dead = true;
        tcp.Dispose();
        foreach (var waiter in _pending.Values) Fail(waiter);
    }

    private static void Fail(TaskCompletionSource<JsonObject> waiter) =>
        waiter.TrySetException(new IOException("control connection closed"));

    private void Deliver(string line)
    {
        try
        {
            if (JsonNode.Parse(line) is JsonObject frame && frame["id"] is JsonValue id && _pending.TryGetValue((long)id, out var waiter))
                waiter.TrySetResult(frame);
        }
        catch (Exception ex) when (ex is JsonException or InvalidCastException)
        {
            // A garbage line has no id to answer, so its caller times out and fails open.
        }
    }
}
