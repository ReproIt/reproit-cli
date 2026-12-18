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
    /// recorded check failed or the list is spent.</summary>
    public static T VerifyAuth<T>(string token, Func<string, T> verify)
    {
        if (OpContext.Current is not { } op) return verify(token);
        if (op.Replaying)
            return op.Auth(() => null) is { } c ? c.Deserialize<T>()! : throw new AuthReplayException("the recorded auth verification failed");
        T claims;
        try { claims = verify(token); }
        catch { op.Auth(() => null); throw; }
        // Claims that do not serialize must not fail a valid login. A null record makes replay fail closed.
        op.Auth(() =>
        {
            try { return JsonSerializer.SerializeToNode(claims); }
            catch (Exception e) when (e is JsonException or NotSupportedException or InvalidOperationException) { return null; }
        });
        return claims;
    }

    /// <summary>Reads in-memory state (a cache, a flag map) through <paramref name="fn"/>. Record calls it and keeps the
    /// result as JSON under <paramref name="name"/>. Replay returns the next recorded value without calling it, and calls
    /// it when the list is spent, the name is unknown, or the value does not fit <typeparamref name="T"/>. Outside an
    /// operation it only calls <paramref name="fn"/>.</summary>
    public static T RecordValue<T>(string name, Func<T> fn)
    {
        if (OpContext.Current is not { } op || !ValidValueName(name)) return fn();
        if (op.Replaying)
            return op.TryTakeValue(name, out var node) && Fits<T>(node, out var served) ? served : fn();
        var result = fn();
        JsonNode? json;
        try { json = JsonSerializer.SerializeToNode(result); }
        catch (Exception e) when (e is JsonException or NotSupportedException or InvalidOperationException) { json = null; }
        op.AddValue(name, json);
        return result;
    }

    // The engine rejects a capture whose name is empty, over 256 bytes, or holds a control character.
    private static bool ValidValueName(string name) =>
        name.Length > 0 && Encoding.UTF8.GetByteCount(name) <= 256 && !name.Any(char.IsControl);

    private static bool Fits<T>(JsonNode? node, out T value)
    {
        value = default!;
        try { value = node.Deserialize<T>()!; }
        catch (Exception e) when (e is JsonException or NotSupportedException or InvalidOperationException) { return false; }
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
    public static Task RunOp<T>(string name, T payload, Func<T, Task> fn) =>
        RunOp(name, payload, async p => { await fn(p); return true; });

    /// <inheritdoc cref="RunOp{T}(string, T, Func{T, Task})"/>
    public static async Task<TResult> RunOp<T, TResult>(string name, T payload, Func<T, Task<TResult>> fn)
    {
        var control = Control.Instance;
        var replay = control.IsReplay;
        if (!control.Enabled || (replay && (Environment.GetEnvironmentVariable("REPROIT_REPLAY_JOB") != name
            || Interlocked.Exchange(ref _replayedJob, 1) == 1)))
            return await fn(payload);
        var outer = OpContext.Current;
        OpContext op;
        try
        {
            var text = JsonSerializer.Serialize(payload);
            if (Encoding.UTF8.GetByteCount(text) > ReproitMiddleware.MaxBodyBytes)
                throw new InvalidOperationException("payload over the 4 MiB capture limit");
            var req = new JsonObject { ["method"] = "JOB", ["target"] = "/" + name, ["headers"] = new JsonArray(), ["body"] = new JsonObject { ["text"] = text } };
            (op, var reply) = await ReproitMiddleware.StartAsync(control,
                r => r ? Environment.GetEnvironmentVariable("REPROIT_REPLAY_OP") ?? "" : OpContext.NewId(8),
                outer?.Trace ?? OpContext.NewId(16), outer?.Op, req);
            if (replay)
                payload = JsonSerializer.Deserialize<T>((string?)reply["payload"]?["text"] ?? throw new InvalidOperationException("no job payload"))!;
        }
        catch (Exception) when (!replay)
        {
            // Record mode fails open, as for inbound requests. Replay fails closed and throws.
            return await fn(payload);
        }
        OpContext.Current = op;
        JsonObject? error = null;
        try
        {
            return await fn(payload);
        }
        catch (Exception ex)
        {
            error = ReproitMiddleware.ErrorIdentity(ex);
            throw;
        }
        finally
        {
            await ReproitMiddleware.EndAsync(control, op, error is null ? 200 : 500, error);
        }
    }

    // Only the first call with the replayed job name runs as the replayed op.
    private static int _replayedJob;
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
