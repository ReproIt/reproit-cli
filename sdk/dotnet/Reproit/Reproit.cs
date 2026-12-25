using System.Text.Json;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.DependencyInjection.Extensions;
using Microsoft.Extensions.Http;

namespace ReproitSdk;

/// <summary>Deterministic sources and tags for code that runs inside a request operation.</summary>
public static class Reproit
{
    /// <summary>The op ID of the current request, or null outside an operation.</summary>
    public static string? CurrentOp => OpContext.Current?.Op;

    /// <summary>Returns <c>/*reproit:op*/ sql</c> inside an operation and the SQL unchanged outside.</summary>
    public static string TagSql(string sql) => OpContext.Current is { } op ? $"/*reproit:{op.Op}*/ {sql}" : sql;

    public static double NextDouble() => OpContext.Current?.Rand() ?? Random.Shared.NextDouble();
    public static Guid NewGuid() => OpContext.Current?.Uuid() ?? Guid.NewGuid();
    public static string? Env(string name) =>
        OpContext.Current is { } op ? op.Env(name) : Environment.GetEnvironmentVariable(name);

    public static DateTimeOffset UtcNow()
    {
        if (OpContext.Current?.Clock() is not { } ms) return DateTimeOffset.UtcNow;
        var ticks = DateTimeOffset.UnixEpoch.UtcTicks + (long)Math.Round(ms * 10000);
        return new DateTimeOffset(Math.Clamp(ticks, 0, DateTimeOffset.MaxValue.UtcTicks), TimeSpan.Zero);
    }

    /// <summary>Verifies a token and records only the claims. Replay returns the recorded claims and never calls
    /// <paramref name="verify"/>, so an expired token replays. Replay throws <see cref="AuthReplayException"/> when the
    /// recorded check failed, the list is spent, or the claims do not fit <typeparamref name="T"/>. A
    /// <see cref="Task{TResult}"/> records its result when it completes. No other awaitable is recorded, so its replay throws.</summary>
    public static T VerifyAuth<T>(string token, Func<string, T> verify)
    {
        if (OpContext.Current is not { } op) return verify(token);
        if (op.Replaying) return ReplayAuth<T>(op.NextAuth().Json);
        T claims;
        try { claims = verify(token); }
        catch { op.NextAuth(); throw; }
        // Claims that do not serialize must not fail a valid login. A null record makes replay fail closed.
        Record(claims, op.NextAuth());
        return claims;
    }

    private static T ReplayAuth<T>(JsonNode? recorded)
    {
        var task = TaskResult.For(typeof(T));
        if (recorded is not null && task?.Completed(recorded) is T settled) return settled;
        if (recorded is not null && task is null && Fits<T>(recorded, out var claims)) return claims;
        var error = new AuthReplayException(recorded is not null ? $"the recorded auth claims do not fit {typeof(T)}"
            : task is null && HostJson.IsLive(typeof(T)) ? $"VerifyAuth does not record {typeof(T)}. Return the claims or a Task<T> of them."
            : "the recorded auth verification failed");
        // An async check reports its failure in the task, so replay does the same.
        return task is null ? throw error : (T)task.Failed(error);
    }

    private static void Record<T>(T value, OpContext.Slot slot)
    {
        if (value is not null && TaskResult.For(typeof(T)) is { } task) task.Record(value, slot);
        else slot.Json = HostJson.Node(value, typeof(T));
    }

    /// <summary>Reads in-memory state (a cache, a flag map) through <paramref name="fn"/>. Record calls it and keeps the
    /// result as JSON under <paramref name="name"/>. Replay returns the next recorded value without calling it, and calls
    /// it when the list is spent, the name is unknown, or the value does not fit <typeparamref name="T"/>. A
    /// <see cref="Task{TResult}"/> records its result when it completes. Another awaitable, or a sequence that is not a
    /// collection, is not recorded, so its replay calls <paramref name="fn"/>. Outside an operation it only calls
    /// <paramref name="fn"/>.</summary>
    public static T RecordValue<T>(string name, Func<T> fn)
    {
        if (OpContext.Current is not { } op || !ValidValueName(name)) return fn();
        if (op.Replaying)
            return op.TryTakeValue(name, out var node) && TryServe<T>(node, out var served) ? served : fn();
        var result = fn();
        Record(result, op.AddValue(name));
        return result;
    }

    private static bool TryServe<T>(JsonNode? node, out T value)
    {
        value = default!;
        if (TaskResult.For(typeof(T)) is { } task)
        {
            if (task.Completed(node) is not T settled) return false;
            value = settled;
            return true;
        }
        // The null of a type that is never recorded is not a value that the app read.
        return !(node is null && HostJson.IsLive(typeof(T))) && Fits(node, out value);
    }

    // The engine rejects a capture whose name is empty, over 256 bytes, or holds a control character.
    private static bool ValidValueName(string? name) =>
        !string.IsNullOrEmpty(name) && Encoding.UTF8.GetByteCount(name) <= 256 && !name.Any(char.IsControl);

    internal static bool Fits<T>(JsonNode? node, out T value)
    {
        value = default!;
        try { value = node.Deserialize<T>()!; }
        // A constructor or a converter of the app can throw any type.
        catch (Exception) { return false; }
        // A recorded null stands for a value that did not serialize. It fits only a type that allows null.
        return value is not null || default(T) is null;
    }

    /// <summary>Marks the current operation to be captured with <paramref name="reason"/>, also on success.
    /// The first reason wins. Outside an operation it does nothing.</summary>
    public static void CaptureNow(string reason) => OpContext.Current?.MarkReason(reason);

    /// <summary>A production-safe assertion: a false <paramref name="condition"/> calls
    /// <see cref="CaptureNow"/> with <paramref name="reason"/>. It never throws.</summary>
    public static void Assert(bool condition, string reason)
    {
        if (!condition) CaptureNow(reason);
    }

    /// <summary>Marks a code path that must not run: it calls <see cref="CaptureNow"/>. It never throws.</summary>
    public static void Unreachable(string reason) => CaptureNow(reason);

    /// <summary>Runs <paramref name="fn"/> as a job operation (a queue message or a cron run) and returns its result.
    /// In replay of a job capture, the first call with the recorded name gets the recorded payload.</summary>
    public static Task RunOp<T>(string name, T payload, Func<T, Task> fn) => ReproitJob.RunAsync(name, payload, fn);

    /// <inheritdoc cref="RunOp{T}(string, T, Func{T, Task})"/>
    public static Task<TResult> RunOp<T, TResult>(string name, T payload, Func<T, Task<TResult>> fn) =>
        ReproitJob.RunAsync(name, payload, fn);
}

/// <summary>The recorded auth check failed, or replay has no recorded claims for it.</summary>
public sealed class AuthReplayException(string message) : Exception(message);

/// <summary>A <see cref="TimeProvider"/> whose UTC clock is recorded and replayed inside an operation.</summary>
public sealed class ReproitTimeProvider : TimeProvider
{
    public override DateTimeOffset GetUtcNow() => Reproit.UtcNow();
}

/// <summary>Adds <c>x-reproit-op</c> to HTTP requests made inside an operation, and the trace headers
/// to requests for hosts in <c>REPROIT_INTERNAL_HOSTS</c>.</summary>
public sealed class ReproitHandler : DelegatingHandler
{
    // A factory sets the inner handler itself, so the parameter is only for hand-built clients.
    public ReproitHandler(HttpMessageHandler? inner = null)
    {
        if (inner is not null) InnerHandler = inner;
    }

    protected override Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken cancellationToken)
    {
        if (OpContext.Current is { } op)
        {
            Set(request, "x-reproit-op", op.Op);
            if (request.RequestUri is { IsAbsoluteUri: true } uri && IsInternal(uri, Environment.GetEnvironmentVariable("REPROIT_INTERNAL_HOSTS")))
            {
                Set(request, "x-reproit-trace", op.Trace);
                Set(request, "x-reproit-parent", op.Op);
            }
        }
        return base.SendAsync(request, cancellationToken);
    }

    private static void Set(HttpRequestMessage request, string name, string value)
    {
        request.Headers.Remove(name);
        request.Headers.TryAddWithoutValidation(name, value);
    }

    // An entry without a port matches every port. Uri gives port 80 or 443 when the URL has none,
    // and keeps the brackets of an IPv6 host, so "[::1]:8001" compares as text.
    internal static bool IsInternal(Uri uri, string? hosts) =>
        (hosts ?? "")
            .Split(',', StringSplitOptions.TrimEntries | StringSplitOptions.RemoveEmptyEntries)
            .Any(e => string.Equals(e.LastIndexOf(':') > e.LastIndexOf(']') ? $"{uri.Host}:{uri.Port}" : uri.Host, e,
                StringComparison.OrdinalIgnoreCase));
}

public static class ReproitExtensions
{
    /// <summary>Adds the inbound middleware. Call it first so it sees every unhandled exception.</summary>
    public static IApplicationBuilder UseReproit(this IApplicationBuilder app) => app.UseMiddleware<ReproitMiddleware>();

    /// <summary>Hooks every <c>IHttpClientFactory</c> client and registers the Repro It clock.</summary>
    public static IServiceCollection AddReproit(this IServiceCollection services)
    {
        services.TryAddSingleton<TimeProvider, ReproitTimeProvider>();
        return services.ConfigureAll<HttpClientFactoryOptions>(options =>
            options.HttpMessageHandlerBuilderActions.Add(b => b.AdditionalHandlers.Add(new ReproitHandler())));
    }
}
