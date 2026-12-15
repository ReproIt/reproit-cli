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
}

/// <summary>A <see cref="TimeProvider"/> whose UTC clock is recorded and replayed inside an operation.</summary>
public sealed class ReproitTimeProvider : TimeProvider
{
    public override DateTimeOffset GetUtcNow() => Reproit.UtcNow();
}

/// <summary>Adds <c>x-reproit-op</c> to HTTP requests made inside an operation.</summary>
public sealed class ReproitHandler : DelegatingHandler
{
    // A factory sets the inner handler itself, so the parameter is only for hand-built clients.
    public ReproitHandler(HttpMessageHandler? inner = null)
    {
        if (inner is not null) InnerHandler = inner;
    }

    protected override Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken cancellationToken)
    {
        if (Reproit.CurrentOp is { } op)
        {
            request.Headers.Remove("x-reproit-op");
            request.Headers.TryAddWithoutValidation("x-reproit-op", op);
        }
        return base.SendAsync(request, cancellationToken);
    }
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
