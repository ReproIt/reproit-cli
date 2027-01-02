using System.Reflection;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Logging;

namespace ReproitSdk;

public static class ReproitLeaseExtensions
{
    internal static readonly Action<ILogger, Exception?> Refused = LoggerMessage.Define(LogLevel.Warning, new EventId(1, "LeaseRefused"),
        "Repro It cannot lease a connection, so overlapping requests that share one are not captured");
    internal static readonly Action<ILogger, int, Exception?> Full = LoggerMessage.Define<int>(LogLevel.Warning, new EventId(2, "LeaseLimit"),
        "More than {Limit} operations need a connection at once, so overlapping requests are not all captured");

    /// <summary>Registers <typeparamref name="T"/> for each scope, for a client such as StackExchange.Redis that mixes
    /// the commands of all requests on one connection. While <c>reproit proxy</c> records, each operation gets a connection
    /// of its own, so overlapping requests can be told apart. Otherwise, and when no connection is free for it,
    /// it is the <paramref name="shared"/> one of the app.</summary>
    /// <param name="services">The services of the app.</param>
    /// <param name="shared">The connection that the app uses without Repro It.</param>
    /// <param name="connect">Opens one more connection. It must set the client name that it gets.</param>
    /// <param name="command">Sends a command with one argument. It must put the command on the connection before it
    /// returns its task, as <c>ExecuteAsync</c> of StackExchange.Redis does, so it must not await anything first. The
    /// task must fail when the server answers an error.</param>
    /// <param name="close">Closes a connection of <paramref name="connect"/>.</param>
    /// <param name="maxConnections">The most operations that have a connection of their own at once.</param>
    public static IServiceCollection AddReproitLease<T>(this IServiceCollection services, Func<IServiceProvider, T> shared,
        Func<string, Task<T>> connect, Func<T, string, string, Task> command, Func<T, Task> close, int maxConnections = 256)
        where T : class
    {
        ArgumentOutOfRangeException.ThrowIfLessThan(maxConnections, 1);
        // The container disposes what a scope resolves, which would close the shared connection.
        if (!typeof(T).IsInterface || typeof(T).IsAssignableTo(typeof(IDisposable)) || typeof(T).IsAssignableTo(typeof(IAsyncDisposable)))
            throw new ArgumentException($"{typeof(T)} must be an interface that is not disposable, such as IDatabase");
        services.AddSingleton(sp => new LeasePool<T>(connect, command, close, maxConnections, sp.GetService<ILogger<LeasePool<T>>>()));
        return services.AddScoped(sp => sp.GetRequiredService<LeasePool<T>>().Take(shared(sp)));
    }
}

// The extra connections. Each one is for one op at a time, which holds it with a tag that the proxy keeps.
internal sealed class LeasePool<T>(Func<string, Task<T>> connect, Func<T, string, string, Task> command,
    Func<T, Task> close, int limit, ILogger? log) : IDisposable where T : class
{
    public const string ClientName = "reproit-lease";
    public const string HoldCommand = "REPROIT.HOLD";

    // Opened before an op needs them, because only an op that finds no connection has to block.
    private const int MinSpare = 4;
    // A blocked thread holds up the opens too, which need the thread pool. The pool adds one thread for each core with
    // no delay when threads block, so more than this could wait past the timeout. A further op uses the shared one.
    private static readonly int MaxBlocked = Math.Max(12, Environment.ProcessorCount);

    internal sealed class Pooled(T connection)
    {
        public T Connection => connection;
        // The hold failed on it, so no later op gets it.
        public bool Retired { get; set; }
    }

    private readonly object _lock = new();
    // Free now. The last one is taken first.
    private readonly List<Pooled> _ready = [];
    // Released, but code of the op can still send on them.
    private readonly List<Lease<T>> _resting = [];
    private readonly List<TaskCompletionSource<Pooled>> _waiters = [];
    private readonly Breaker _breaker = new(Breaker.Cooldown);
    // `_open` counts each connection that exists or is on its way.
    // `_missing` counts the ops in flight that got no connection. The pool grows for them as for the waiting ones.
    private int _open, _opening, _missing, _blocked, _warned, _full;
    private long _noSpareUntilMs;
    // When the first `connect` that the server has not answered yet was called, or 0.
    private long _unansweredSinceMs;
    private bool _disposed;
    private Task<T>? _untagged;

    // The connections that an op can take with no wait.
    public int ReadyCount
    {
        get { lock (_lock) return _ready.Count; }
    }

    // A constructor cannot wait for a task, so this blocks when a connection must be opened first.
    public T Take(T shared)
    {
        var control = Control.Instance;
        if (!control.Enabled || control.IsReplay || OpContext.Current is not { } op || !_breaker.TryEnter(out var probe)) return shared;
        var held = false;
        try
        {
            var untagged = Untagged();
            var ready = untagged.IsCompletedSuccessfully;
            if (!ready && Volatile.Read(ref _blocked) < MaxBlocked)
            {
                ready = Block(untagged, control.RecordTimeout);
                if (!ready && Hung(control.RecordTimeout)) throw new TimeoutException("no connection opened");
                if (untagged.IsFaulted) untagged.GetAwaiter().GetResult();
            }
            var pooled = ready ? Reserve(control.RecordTimeout) : null;
            if (pooled is null) Missed();
            var lease = Lease<T>.Create(this, op.Op, shared, untagged, pooled);
            if (pooled is not null) Hold(pooled, op.Op, probe ? control.RecordTimeout : null);
            held = pooled is not null;
            return lease;
        }
        catch (Exception ex)
        {
            // The server is not the proxy, or it is gone. The app works as without Repro It, and overlapping ops are dropped.
            Refuse(ex);
            return shared;
        }
        finally
        {
            // A probe that sends no hold has learned nothing, so the next op tries again.
            if (probe && !held) _breaker.Close();
        }
    }

    private void Missed()
    {
        lock (_lock)
        {
            _missing++;
            OpenAhead();
        }
    }

    // False after the timeout. The wait tells the thread pool that it can add a thread.
    private bool Block(Task task, TimeSpan timeout)
    {
        Interlocked.Increment(ref _blocked);
        try { return Task.WaitAny([task], timeout) == 0; }
        finally { Interlocked.Decrement(ref _blocked); }
    }

    // A wait can also time out when the pool has no thread for the opens, which says nothing about the server. Only a
    // `connect` that ran for most of the wait without an answer shows a server that does not respond.
    private bool Hung(TimeSpan timeout)
    {
        var since = Volatile.Read(ref _unansweredSinceMs);
        return since != 0 && Environment.TickCount64 - since >= timeout.TotalMilliseconds / 2;
    }

    private async Task<T> ConnectAsync()
    {
        Interlocked.CompareExchange(ref _unansweredSinceMs, Environment.TickCount64, 0);
        var connection = await connect(ClientName).ConfigureAwait(false);
        Volatile.Write(ref _unansweredSinceMs, 0);
        return connection;
    }

    // The op does not wait for the reply. `command` queues the hold before it returns, so the proxy reads it after each
    // command of the last op and before each command of this one. A new socket after a reconnect has no tag, so the proxy
    // drops the calls on it. A connection whose hold failed is retired, so that no later op depends on its tag.
    private async void Hold(Pooled pooled, string op, TimeSpan? probeTimeout)
    {
        try
        {
            var sent = command(pooled.Connection, HoldCommand, op);
            await (probeTimeout is { } timeout ? sent.WaitAsync(timeout) : sent).ConfigureAwait(false);
            if (probeTimeout is null) return;
            Volatile.Write(ref _warned, 0);
            _breaker.Close();
        }
        catch (Exception ex)
        {
            lock (_lock)
            {
                pooled.Retired = true;
                if (_ready.Remove(pooled)) Drop(pooled);
            }
            Refuse(ex);
        }
    }

    private void Refuse(Exception ex)
    {
        _breaker.Trip();
        if (log is not null && Interlocked.Exchange(ref _warned, 1) == 0) ReproitLeaseExtensions.Refused(log, ex);
    }

    // A connection that never gets a tag. The proxy knows its client name and records none of its calls for any op.
    private Task<T> Untagged()
    {
        lock (_lock)
        {
            if (_untagged is null or { IsFaulted: true } or { IsCanceled: true }) _untagged = Task.Run(ConnectAsync);
            return _untagged;
        }
    }

    // A connection for one op, or null when the limit is reached or too many threads already wait.
    private Pooled? Reserve(TimeSpan timeout)
    {
        TaskCompletionSource<Pooled> waiter;
        lock (_lock)
        {
            if (_ready.Count == 0) Recover();
            if (_ready.Count > 0)
            {
                var pooled = _ready[^1];
                _ready.RemoveAt(_ready.Count - 1);
                OpenAhead();
                return pooled;
            }
            if (_open >= limit && _opening <= _waiters.Count)
            {
                if (log is not null && Interlocked.Exchange(ref _full, 1) == 0) ReproitLeaseExtensions.Full(log, limit, null);
                return null;
            }
            if (Volatile.Read(ref _blocked) >= MaxBlocked) return null;
            waiter = new(TaskCreationOptions.RunContinuationsAsynchronously);
            _waiters.Add(waiter);
            OpenAhead();
        }
        if (!Block(waiter.Task, timeout))
        {
            lock (_lock)
            {
                if (_waiters.Remove(waiter)) return Hung(timeout) ? throw new TimeoutException("no connection opened") : null;
            }
        }
        return waiter.Task.GetAwaiter().GetResult();
    }

    // Under the lock. One open for each op that waits or does without, and spares for the ops that come next.
    private void OpenAhead()
    {
        // A server that has just refused a connection gets a try only for an op that waits for it.
        var ahead = Environment.TickCount64 < _noSpareUntilMs ? 0 : _missing + Math.Max(MinSpare, _open / 8);
        for (var n = Math.Min(ahead + _waiters.Count - _ready.Count - _opening, limit - _open); n > 0; n--) Open();
    }

    // Under the lock.
    private void Open()
    {
        _open++;
        _opening++;
        // No context of the op that happens to start it may flow into the connection.
        ThreadPool.UnsafeQueueUserWorkItem(static pool => _ = pool.OpenAsync(), this, preferLocal: false);
    }

    private async Task OpenAsync()
    {
        try
        {
            var connection = await ConnectAsync().ConfigureAwait(false);
            lock (_lock)
            {
                _opening--;
                Offer(new(connection), spare: true);
            }
        }
        catch (Exception ex)
        {
            TaskCompletionSource<Pooled>? waiter = null;
            lock (_lock)
            {
                _opening--;
                _open--;
                // A server that refuses one more connection must not get one try for each request.
                _noSpareUntilMs = Environment.TickCount64 + (long)Breaker.Cooldown.TotalMilliseconds;
                if (_waiters.Count > 0)
                {
                    waiter = _waiters[0];
                    _waiters.RemoveAt(0);
                }
            }
            waiter?.SetException(ex);
        }
    }

    // Under the lock. Gives a free connection to the op that waits longest, or keeps it. A spare goes below the
    // released ones, which are warm.
    private void Offer(Pooled pooled, bool spare = false)
    {
        if (_disposed || pooled.Retired) Drop(pooled);
        else if (_waiters.Count > 0)
        {
            _waiters[0].SetResult(pooled);
            _waiters.RemoveAt(0);
        }
        else _ready.Insert(spare ? 0 : _ready.Count, pooled);
    }

    // Under the lock.
    private void Recover()
    {
        for (var i = _resting.Count - 1; i >= 0; i--)
        {
            if (!_resting[i].IsIdle) continue;
            var pooled = _resting[i].Pooled!;
            _resting.RemoveAt(i);
            Offer(pooled);
        }
    }

    public void Release(Lease<T> lease)
    {
        lock (_lock)
        {
            if (lease.Pooled is not { } pooled) _missing--;
            else if (_disposed || lease.IsIdle) Offer(pooled);
            else _resting.Add(lease);
        }
    }

    private void Drop(Pooled pooled)
    {
        _open--;
        Close(Task.FromResult(pooled.Connection));
    }

    public void Dispose()
    {
        lock (_lock)
        {
            _disposed = true;
            _ready.ForEach(Drop);
            _resting.ForEach(l => Drop(l.Pooled!));
            _ready.Clear();
            _resting.Clear();
            if (_untagged is not null) Close(_untagged);
        }
    }

    private void Close(Task<T> opening) => _ = Task.Run(async () =>
    {
        try { await close(await opening); }
        catch (Exception) { /* It never opened, or it is gone already. The caller has reported why. */ }
    });
}

// The T of one op. It sends each call to the connection where it cannot count for another op.
internal class Lease<T> : DispatchProxy, IDisposable where T : class
{
    // A thread can still be in the last call of an object that the collector has already taken.
    private const int SettleMs = 1000;

    private readonly object _lock = new();
    private readonly List<WeakReference> _senders = [];
    private LeasePool<T> _pool = null!;
    private string _op = "";
    private T _shared = null!;
    // It can still be on its way for an op that got no connection.
    private Task<T> _untagged = null!;
    private int _calls;
    private bool _released, _hadSenders;
    private long _idleSinceMs = -1;

    public LeasePool<T>.Pooled? Pooled { get; private set; }

    public static T Create(LeasePool<T> pool, string op, T shared, Task<T> untagged, LeasePool<T>.Pooled? pooled)
    {
        var proxy = Create<T, Lease<T>>();
        var lease = (Lease<T>)(object)proxy;
        (lease._pool, lease._op, lease._shared, lease._untagged, lease.Pooled) = (pool, op, shared, untagged, pooled);
        return proxy;
    }

    // True when no code of the op can send on the connection any more.
    public bool IsIdle
    {
        get
        {
            lock (_lock)
            {
                if (_calls > 0 || _senders.Exists(s => s.IsAlive)) return false;
                if (!_hadSenders) return true;
                if (_idleSinceMs < 0) _idleSinceMs = Environment.TickCount64;
                return Environment.TickCount64 - _idleSinceMs >= SettleMs;
            }
        }
    }

    protected override object? Invoke(MethodInfo? targetMethod, object?[]? args)
    {
        // A batch, a transaction, or a scan sends its commands later, maybe after the op.
        var sender = targetMethod!.ReturnType.IsInterface;
        var target = Enter(targetMethod, sender);
        try
        {
            var result = targetMethod.Invoke(target, BindingFlags.DoNotWrapExceptions, null, args, null);
            if (sender && ReferenceEquals(target, Pooled?.Connection)) Track(result);
            return result;
        }
        finally
        {
            if (ReferenceEquals(target, Pooled?.Connection)) lock (_lock) _calls--;
        }
    }

    private T Enter(MethodInfo method, bool sender)
    {
        // The multiplexer of the app outlives the op. A scope can also outlive its op and serve the next one.
        if (method.IsSpecialName || (OpContext.Current is { } now && now.Op != _op)) return _shared;
        lock (_lock)
        {
            if (_released || (sender && Pooled is null)) return _untagged.IsCompletedSuccessfully ? _untagged.Result : _shared;
            if (Pooled is null) return _shared;
            _calls++;
            return Pooled.Connection;
        }
    }

    private void Track(object? result)
    {
        lock (_lock)
        {
            _senders.RemoveAll(s => !s.IsAlive);
            _senders.Add(new WeakReference(result));
            _hadSenders = true;
        }
    }

    public void Dispose()
    {
        lock (_lock)
        {
            if (_released) return;
            _released = true;
        }
        _pool.Release(this);
    }
}
