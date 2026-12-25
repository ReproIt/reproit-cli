using System.Collections.Concurrent;
using System.Text.Json;
using Metadata = System.Collections.Generic.IEnumerable<System.Collections.Generic.KeyValuePair<string, string>>;
using Meta = System.Collections.Generic.IReadOnlyDictionary<string, string>;

namespace ReproitSdk;

/// <summary>Background jobs (a queue message or a cron run) as operations. A handler error propagates
/// unchanged, so the queue library can retry.</summary>
public static class ReproitJob
{
    private static readonly ConcurrentDictionary<string, Job> Jobs = new(StringComparer.Ordinal);

    /// <summary>Registers <paramref name="handler"/> under <paramref name="name"/>. The last registration wins.
    /// The returned function runs this handler as a job operation with a payload and metadata.</summary>
    public static Func<T, Metadata?, Task<TResult>> Register<T, TResult>(string name, Func<T, Meta, Task<TResult>> handler)
    {
        Add(name, handler);
        return (payload, metadata) => RunAsync(name, payload, handler, metadata);
    }

    /// <inheritdoc cref="Register{T, TResult}(string, Func{T, IReadOnlyDictionary{string, string}, Task{TResult}})"/>
    public static Func<T, Metadata?, Task<TResult>> Register<T, TResult>(string name, Func<T, Task<TResult>> handler) =>
        Register<T, TResult>(name, (payload, _) => handler(payload));

    /// <inheritdoc cref="Register{T, TResult}(string, Func{T, IReadOnlyDictionary{string, string}, Task{TResult}})"/>
    public static Func<T, Metadata?, Task> Register<T>(string name, Func<T, Meta, Task> handler)
    {
        Add(name, NoResult(handler));
        return (payload, metadata) => RunAsync(name, payload, handler, metadata);
    }

    /// <inheritdoc cref="Register{T, TResult}(string, Func{T, IReadOnlyDictionary{string, string}, Task{TResult}})"/>
    public static Func<T, Metadata?, Task> Register<T>(string name, Func<T, Task> handler) =>
        Register<T>(name, (payload, _) => handler(payload));

    /// <summary>Runs the job registered under <paramref name="name"/>.</summary>
    /// <exception cref="InvalidOperationException">No job has this name, or it takes another payload type.</exception>
    public static Task RunAsync<T>(string name, T payload, Metadata? metadata = null) =>
        Jobs.TryGetValue(name, out var job)
            ? job.Run(payload, metadata)
            : throw new InvalidOperationException($"no job is registered as '{name}': call ReproitJob.Register first");

    /// <summary>Runs <paramref name="handler"/> as a job operation, with no registration. In replay of a job
    /// capture, the first call with the recorded name gets the recorded payload and metadata.</summary>
    public static Task<TResult> RunAsync<T, TResult>(string name, T payload, Func<T, Meta, Task<TResult>> handler,
        Metadata? metadata = null) => InvokeAsync(name, payload, Copy(metadata), handler);

    /// <inheritdoc cref="RunAsync{T, TResult}"/>
    public static Task<TResult> RunAsync<T, TResult>(string name, T payload, Func<T, Task<TResult>> handler,
        Metadata? metadata = null) => InvokeAsync(name, payload, Copy(metadata), (p, _) => handler(p));

    /// <inheritdoc cref="RunAsync{T, TResult}"/>
    public static Task RunAsync<T>(string name, T payload, Func<T, Meta, Task> handler, Metadata? metadata = null) =>
        InvokeAsync(name, payload, Copy(metadata), NoResult(handler));

    /// <inheritdoc cref="RunAsync{T, TResult}"/>
    public static Task RunAsync<T>(string name, T payload, Func<T, Task> handler, Metadata? metadata = null) =>
        RunAsync<T>(name, payload, (p, _) => handler(p), metadata);

    /// <summary>Call it once, after the jobs are registered and before the queue consumer starts. A queue has
    /// nothing to deliver offline, so in a job replay this runs the recorded job and exits the process: code 0
    /// when the engine has the outcome, code 1 when the replay could not run. Else it does nothing.</summary>
    public static async Task ReplayAsync()
    {
        try
        {
            if (!await TryReplayAsync()) return;
        }
        catch (Exception ex)
        {
            await Console.Error.WriteLineAsync($"reproit: job replay failed: {ex.Message}");
            Environment.Exit(1);
        }
        Environment.Exit(0);
    }

    // ReplayAsync without the exit. False means this process has no job to replay.
    internal static async Task<bool> TryReplayAsync()
    {
        var control = Control.Instance;
        if (!control.Enabled || !control.IsReplay || control.JobReplayed
            || Environment.GetEnvironmentVariable("REPROIT_REPLAY_JOB") is not { } name
            || !Jobs.TryGetValue(name, out var job))
            return false;
        await job.Replay();
        return true;
    }

    private static void Add<T, TResult>(string name, Func<T, Meta, Task<TResult>> handler)
    {
        Task Run(object? payload, Metadata? metadata) =>
            payload is T typed ? RunAsync(name, typed, handler, metadata)
            : payload is null && default(T) is null ? RunAsync(name, default(T)!, handler, metadata)
            : throw new InvalidOperationException($"job '{name}' takes {typeof(T)}, not {payload?.GetType()}");

        async Task Replay()
        {
            // An error of the handler is the outcome, which the engine has. An error before it is ours.
            var started = false;
            try
            {
                await RunAsync<T, TResult>(name, default!, (p, m) =>
                {
                    started = true;
                    return handler(p, m);
                });
            }
            catch (Exception) when (started)
            {
            }
        }

        Jobs[name] = new(Run, Replay);
    }

    private static Func<T, Meta, Task<object?>> NoResult<T>(Func<T, Meta, Task> handler) => async (payload, metadata) =>
    {
        await handler(payload, metadata);
        return null;
    };

    private static Dictionary<string, string> Copy(Metadata? metadata)
    {
        var copy = new Dictionary<string, string>(StringComparer.Ordinal);
        foreach (var (key, value) in metadata ?? []) copy[key] = value;
        return copy;
    }

    private static async Task<TResult> InvokeAsync<T, TResult>(string name, T payload, Meta metadata,
        Func<T, Meta, Task<TResult>> handler)
    {
        var control = Control.Instance;
        var replay = control.IsReplay;
        if (!control.Enabled || (replay && (Environment.GetEnvironmentVariable("REPROIT_REPLAY_JOB") != name
            || !control.TakeJobReplay())))
            return await handler(payload, metadata);
        var outer = OpContext.Current;
        OpContext op;
        try
        {
            var start = StartFrame(name, payload, metadata);
            // The op around a job that cannot be recorded keeps its calls.
            if (outer is not null && (string?)start["t"] == "skip") return await handler(payload, metadata);
            (op, var reply) = await ReproitMiddleware.StartAsync(control,
                r => r ? Environment.GetEnvironmentVariable("REPROIT_REPLAY_OP") ?? "" : OpContext.NewId(8),
                outer?.Trace ?? OpContext.NewId(16), outer?.Op, start);
            if (replay)
            {
                var recorded = (string?)reply["payload"]?["text"] ?? throw new InvalidOperationException("no job payload");
                payload = JsonSerializer.Deserialize<T>(recorded)!;
                metadata = Copy((reply["metadata"] as JsonArray)?.Select(p => KeyValuePair.Create((string)p![0]!, (string)p[1]!)));
            }
        }
        catch (Exception) when (!replay)
        {
            // Record mode fails open, as for inbound requests. Replay fails closed and throws.
            return await handler(payload, metadata);
        }
        catch (Exception ex) when (ex is not JsonException)
        {
            // A payload that does not fit the type keeps its own error, which names the field.
            throw new InvalidOperationException(ReproitMiddleware.NoReplayData, ex);
        }
        OpContext.Current = op;
        JsonObject? error = null;
        JsonObject? response = null;
        try
        {
            var result = await handler(payload, metadata);
            if (op.CaptureResponse) response = Response(result);
            return result;
        }
        catch (Exception ex)
        {
            error = ReproitMiddleware.ErrorIdentity(ex);
            throw;
        }
        finally
        {
            // Replay waits for the acknowledgement, because the process can exit right after the job.
            await ReproitMiddleware.EndAsync(control, op, error is null ? 200 : 500, error, response, acknowledged: replay);
        }
    }

    // The start frame of a job, or its skip frame when the payload is not JSON or is over the cap.
    private static JsonObject StartFrame<T>(string name, T payload, Meta metadata)
    {
        string text;
        try
        {
            text = JsonSerializer.Serialize(payload);
        }
        catch (Exception)
        {
            // A getter of the payload can throw any type.
            return ReproitMiddleware.SkipFrame("/" + name, Control.Unreadable);
        }
        var size = metadata.Sum(p => Encoding.UTF8.GetByteCount(p.Key) + Encoding.UTF8.GetByteCount(p.Value));
        if (size + Encoding.UTF8.GetByteCount(text) > ReproitMiddleware.MaxBodyBytes)
            return ReproitMiddleware.SkipFrame("/" + name, Control.TooLarge);
        return ReproitMiddleware.StartFrame(new JsonObject
        {
            ["method"] = "JOB",
            ["target"] = "/" + name,
            ["headers"] = new JsonArray([.. metadata.Select(p => (JsonNode)new JsonArray(p.Key, p.Value))]),
            ["body"] = new JsonObject { ["text"] = text },
        });
    }

    // The `response` of a successful job, or null when the result is not JSON or is over the cap.
    private static JsonObject? Response<TResult>(TResult result)
    {
        string text;
        try
        {
            text = JsonSerializer.Serialize(result);
        }
        catch (Exception)
        {
            // A getter of the result can throw any type. The job succeeded, so only the response is lost.
            return null;
        }
        if (Encoding.UTF8.GetByteCount(text) > ReproitMiddleware.MaxBodyBytes) return null;
        return new JsonObject { ["status"] = 200, ["headers"] = new JsonArray(), ["body"] = new JsonObject { ["text"] = text } };
    }

    private sealed record Job(Func<object?, Metadata?, Task> Run, Func<Task> Replay);
}
