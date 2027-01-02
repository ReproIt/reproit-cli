using System.Collections.Concurrent;
using System.Net.Sockets;
using System.Text.Json;

namespace ReproitSdk;

// One TCP connection to the engine. Writes go out in call order and never block the caller, so an engine
// that stops reading cannot hold the threads of the app.
internal sealed class Link(TcpClient tcp)
{
    // After this long without a reply that allows it, a handler waits again, so a hung engine is found.
    private const int NoWaitLeaseMs = 1000;

    // The permission of the engine to run a handler before the reply to its start. It belongs to one connection.
    private enum NoWait { None, Allowed, TakenBack }

    // An entry without a waiter is a start whose handler did not wait.
    private sealed record Pending(TaskCompletionSource<JsonObject>? Waiter, bool IsStart, long DeadlineMs = 0);

    private readonly object _lock = new();
    private readonly ConcurrentDictionary<long, Pending> _pending = new();
    // The starts that nobody waits for, in send order.
    private readonly Queue<long> _unwaited = new();
    private NoWait _noWait;
    private long _allowedAtMs;
    private bool _late;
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

    public Task<JsonObject> RequestAsync(MemoryStream line, long id, CancellationToken ct) => ReplyAsync(Queue(line, id, false), id, ct);

    // Queues a start, and returns its reply, or null when its handler does not wait. The field and the place of the frame
    // are decided under one lock, which the reader takes to change the permission. So no `"no_wait":false` frame can
    // pass a true one, and the engine knows after it that none is still on its way.
    public Task<JsonObject>? SendStart(MemoryStream line, long id, bool mustWait, TimeSpan timeout)
    {
        lock (_lock)
        {
            if (_noWait == NoWait.None) return Queue(line, id, true);
            var allowed = _noWait == NoWait.Allowed;
            line.Position = line.Length - 2;
            line.Write(allowed ? ",\"no_wait\":true}\n"u8 : ",\"no_wait\":false}\n"u8);
            var now = Environment.TickCount64;
            if (mustWait || !allowed || now - _allowedAtMs > NoWaitLeaseMs) return Queue(line, id, true);
            _pending[id] = new(null, true, now + (long)timeout.TotalMilliseconds);
            _unwaited.Enqueue(id);
            _ = Send(line);
            return null;
        }
    }

    // True once when the reply to a start that nobody waits for did not come in time. The next start asks, so no
    // request needs a timer. It also removes the entry.
    public bool Overdue()
    {
        lock (_lock)
        {
            while (_unwaited.TryPeek(out var id))
            {
                if (_pending.TryGetValue(id, out var entry))
                {
                    if (Environment.TickCount64 <= entry.DeadlineMs) break;
                    _pending.TryRemove(id, out _);
                    _late = true;
                }
                _unwaited.Dequeue();
            }
            var late = _late;
            _late = false;
            return late;
        }
    }

    private Task<JsonObject> Queue(MemoryStream line, long id, bool isStart)
    {
        var waiter = new TaskCompletionSource<JsonObject>(TaskCreationOptions.RunContinuationsAsynchronously);
        _pending[id] = new(waiter, isStart);
        _ = Send(line);
        // The connection can be lost before the waiter was added, and then nobody else fails it.
        if (_dead) Fail(waiter);
        return waiter.Task;
    }

    public async Task<JsonObject> ReplyAsync(Task<JsonObject> pending, long id, CancellationToken ct)
    {
        try
        {
            var reply = await pending.WaitAsync(ct);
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
        lock (_lock) _unwaited.Clear();
        foreach (var (id, entry) in _pending)
        {
            if (entry.Waiter is { } waiter) Fail(waiter);
            else _pending.TryRemove(id, out _);
        }
    }

    private static void Fail(TaskCompletionSource<JsonObject> waiter) =>
        waiter.TrySetException(new IOException("control connection closed"));

    private void Deliver(string line)
    {
        try
        {
            if (JsonNode.Parse(line) is not JsonObject frame || frame["id"] is not JsonValue id || !_pending.TryGetValue((long)id, out var entry))
                return;
            // Only the reply to a start says if handlers can run ahead. An error says nothing about it.
            if (entry.IsStart && (string?)frame["t"] == "ok") Permit((bool?)frame["no_wait"] == true);
            if (entry.Waiter is { } waiter)
            {
                waiter.TrySetResult(frame);
            }
            else if (_pending.TryRemove((long)id, out _) && Environment.TickCount64 > entry.DeadlineMs)
            {
                lock (_lock) _late = true;
            }
        }
        catch (Exception ex) when (ex is JsonException or InvalidCastException or InvalidOperationException)
        {
            // A garbage line has no id to answer, so its caller times out and fails open.
        }
    }

    private void Permit(bool allowed)
    {
        lock (_lock)
        {
            if (allowed) (_noWait, _allowedAtMs) = (NoWait.Allowed, Environment.TickCount64);
            else if (_noWait == NoWait.Allowed) _noWait = NoWait.TakenBack;
        }
    }
}
