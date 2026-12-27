using System.Reflection;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Logging;

namespace ReproitSdk;

public static class ReproitLeaseExtensions
{
    internal static readonly Action<ILogger, Exception?> Refused = LoggerMessage.Define(LogLevel.Warning, new EventId(1, "LeaseRefused"),
        "Repro It cannot lease a connection, so overlapping requests that share one are not captured");

    /// <summary>Registers <typeparamref name="T"/> for each scope, for a client such as StackExchange.Redis that mixes
    /// the commands of all requests on one connection. While <c>reproit proxy</c> records, each operation gets a connection
    /// of its own, so overlapping requests can be told apart. Otherwise, and when no connection is free, it is the
    /// <paramref name="shared"/> one of the app.</summary>
    /// <param name="services">The services of the app.</param>
    /// <param name="shared">The connection that the app uses without Repro It.</param>
    /// <param name="connect">Opens one more connection. It must set the client name that it gets.</param>
    /// <param name="command">Sends a command with one argument. It must fail when the server answers an error.</param>
    /// <param name="close">Closes a connection of <paramref name="connect"/>.</param>
    /// <param name="maxConnections">The most operations that have a connection of their own at once.</param>
    public static IServiceCollection AddReproitLease<T>(this IServiceCollection services, Func<IServiceProvider, T> shared,
        Func<string, Task<T>> connect, Func<T, string, string, Task> command, Func<T, Task> close, int maxConnections = 32)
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

// The extra connections. Each has a tag that the proxy holds, and only a lease that got its reply may use it.
internal sealed class LeasePool<T>(Func<string, Task<T>> connect, Func<T, string, string, Task> command,
    Func<T, Task> close, int limit, ILogger? log) : IDisposable where T : class
{
    public const string ClientName = "reproit-lease";
    public const string HoldCommand = "REPROIT.HOLD";

    private readonly object _lock = new();
    private readonly List<Lease<T>> _released = [];
    private readonly Breaker _breaker = new(Breaker.Cooldown);
    private int _open;
    private Task<T>? _untagged;

    // A constructor cannot wait for a task, so this blocks for one round trip, and at most for the record timeout.
    public T Take(T shared)
    {
        var control = Control.Instance;
        if (!control.Enabled || control.IsReplay || OpContext.Current is not { } op || !_breaker.TryEnter(out _)) return shared;
        try
        {
            var lease = Task.Run(() => LeaseAsync(shared, op.Op, control.RecordTimeout)).GetAwaiter().GetResult();
            _breaker.Close();
            return lease;
        }
        catch (Exception ex)
        {
            // The server is not the proxy, or it is gone. The app works as without Repro It, and overlapping ops are dropped.
            _breaker.Trip();
            if (log is not null) ReproitLeaseExtensions.Refused(log, ex);
            return shared;
        }
    }

    private async Task<T> LeaseAsync(T shared, string op, TimeSpan timeout)
    {
        using var cts = new CancellationTokenSource(timeout);
        var untagged = await Untagged().WaitAsync(cts.Token);
        var (connection, slot) = Reserve();
        if (!slot) return Lease<T>.Create(this, op, shared, untagged, null);
        var opening = connection is null ? OpenAsync() : Task.FromResult(connection);
        try
        {
            connection = await opening.WaitAsync(cts.Token);
            // The reply also proves that the server has read all commands of the last lease.
            await command(connection, HoldCommand, op).WaitAsync(cts.Token);
            return Lease<T>.Create(this, op, shared, untagged, connection);
        }
        catch
        {
            lock (_lock) _open--;
            Close(opening);
            throw;
        }
    }

    // An exception of `connect` itself also comes from the task, after the slot is safe.
    private async Task<T> OpenAsync() => await connect(ClientName);

    // A connection that never gets a tag. The proxy knows its client name and records none of its calls for any op.
    private Task<T> Untagged()
    {
        lock (_lock) return _untagged is null or { IsFaulted: true } or { IsCanceled: true } ? _untagged = OpenAsync() : _untagged;
    }

    private (T? Connection, bool Slot) Reserve()
    {
        lock (_lock)
        {
            if (_released.FindIndex(l => l.IsIdle) is >= 0 and var at)
            {
                var connection = _released[at].Connection;
                _released.RemoveAt(at);
                return (connection, true);
            }
            if (_open >= limit) return (null, false);
            _open++;
            return (null, true);
        }
    }

    public void Release(Lease<T> lease)
    {
        lock (_lock) _released.Add(lease);
    }

    public void Dispose()
    {
        lock (_lock)
        {
            _released.ForEach(l => Close(Task.FromResult(l.Connection!)));
            _released.Clear();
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
    private T _shared = null!, _untagged = null!;
    private int _calls;
    private bool _released, _hadSenders;
    private long _idleSinceMs = -1;

    public T? Connection { get; private set; }

    public static T Create(LeasePool<T> pool, string op, T shared, T untagged, T? connection)
    {
        var proxy = Create<T, Lease<T>>();
        var lease = (Lease<T>)(object)proxy;
        (lease._pool, lease._op, lease._shared, lease._untagged, lease.Connection) = (pool, op, shared, untagged, connection);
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
            if (sender && ReferenceEquals(target, Connection)) Track(result);
            return result;
        }
        finally
        {
            if (ReferenceEquals(target, Connection)) lock (_lock) _calls--;
        }
    }

    private T Enter(MethodInfo method, bool sender)
    {
        // The multiplexer of the app outlives the op. A scope can also outlive its op and serve the next one.
        if (method.IsSpecialName || (OpContext.Current is { } now && now.Op != _op)) return _shared;
        lock (_lock)
        {
            if (_released || (sender && Connection is null)) return _untagged;
            if (Connection is null) return _shared;
            _calls++;
            return Connection;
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
        if (Connection is not null) _pool.Release(this);
    }
}
