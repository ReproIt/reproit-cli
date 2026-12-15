using System.Diagnostics;
using Microsoft.AspNetCore.Http.Features;

namespace ReproitSdk;

internal sealed class ReproitMiddleware(RequestDelegate next)
{
    internal const int MaxBodyBytes = 4 * 1024 * 1024;

    public async Task InvokeAsync(HttpContext ctx)
    {
        var control = Control.Instance;
        if (!control.Enabled)
        {
            await next(ctx);
            return;
        }
        OpContext op;
        try
        {
            op = await BeginAsync(ctx, control);
        }
        catch (Exception)
        {
            // Record mode fails open: any shim or socket error runs the app as if Repro It were absent.
            // Replay mode fails closed, because running without the recorded ticks proves nothing.
            if (control.IsReplay)
                ctx.Response.StatusCode = StatusCodes.Status500InternalServerError;
            else
                await next(ctx);
            return;
        }
        OpContext.Current = op;
        JsonObject? error = null;
        try
        {
            await next(ctx);
        }
        catch (Exception ex)
        {
            error = ErrorIdentity(ex);
            throw;
        }
        finally
        {
            await EndAsync(control, op, error is null ? ctx.Response.StatusCode : StatusCodes.Status500InternalServerError, error);
        }
    }

    private static async Task<OpContext> BeginAsync(HttpContext ctx, Control control)
    {
        var body = await ReadBodyAsync(ctx.Request);
        var trace = ctx.Request.Headers["x-reproit-trace"].ToString();
        var parent = ctx.Request.Headers["x-reproit-parent"].ToString();
        var req = CaptureRequest(ctx, body);
        return (await StartAsync(control, replay => replay ? ctx.Request.Headers["x-reproit-op"].ToString() : OpContext.NewId(8),
            OpContext.ValidId(trace) ? trace : OpContext.NewId(16), OpContext.ValidId(parent) ? parent : null, req)).Op;
    }

    // Connects, picks the op ID for the mode the engine reports, and sends start. Inbound requests and jobs share it.
    internal static async Task<(OpContext Op, JsonObject Reply)> StartAsync(Control control, Func<bool, string> opId,
        string trace, string? parent, JsonObject req)
    {
        using var cts = new CancellationTokenSource(control.IsReplay ? TimeSpan.FromSeconds(30) : control.RecordTimeout);
        await control.ConnectAsync(cts.Token);
        var replay = control.IsReplay;
        var op = opId(replay);
        if (!OpContext.ValidId(op))
            throw new InvalidOperationException("replay has no valid op ID");
        var start = new JsonObject { ["t"] = "start", ["op"] = op, ["req"] = req, ["trace"] = trace };
        if (parent is not null) start["parent"] = parent;
        var reply = await control.RequestAsync(start, cts.Token);
        return (new OpContext(op, replay ? reply["ticks"] as JsonObject ?? throw new InvalidOperationException("no ticks") : null, trace), reply);
    }

    // Reads the body once and rewinds, so the app reads the same bytes.
    private static async Task<byte[]> ReadBodyAsync(HttpRequest request)
    {
        request.EnableBuffering(bufferThreshold: 1 << 20);
        try
        {
            using var buffer = new MemoryStream();
            var chunk = new byte[16 * 1024];
            for (var n = await request.Body.ReadAsync(chunk); n > 0; n = await request.Body.ReadAsync(chunk))
            {
                buffer.Write(chunk, 0, n);
                if (buffer.Length > MaxBodyBytes)
                    throw new InvalidOperationException("body over the 4 MiB capture limit");
            }
            return buffer.ToArray();
        }
        finally
        {
            request.Body.Position = 0;
        }
    }

    private static JsonObject CaptureRequest(HttpContext ctx, byte[] body)
    {
        var headers = new JsonArray([.. ctx.Request.Headers.SelectMany(h => h.Value.Select(v => (JsonNode)new JsonArray(h.Key.ToLowerInvariant(), v)))]);
        JsonObject payload;
        try
        {
            payload = new JsonObject { ["text"] = new UTF8Encoding(false, true).GetString(body) };
        }
        catch (DecoderFallbackException)
        {
            payload = new JsonObject { ["b64"] = Convert.ToBase64String(body) };
        }
        return new JsonObject
        {
            ["method"] = ctx.Request.Method,
            ["target"] = ctx.Features.Get<IHttpRequestFeature>()?.RawTarget ?? ctx.Request.Path + ctx.Request.QueryString,
            ["headers"] = headers,
            ["body"] = payload,
        };
    }

    internal static async Task EndAsync(Control control, OpContext op, int status, JsonObject? error)
    {
        var outcome = new JsonObject { ["status"] = status, ["error"] = error };
        if (op.Reason is { } reason) outcome["capture_reason"] = reason;
        var end = new JsonObject { ["t"] = "end", ["op"] = op.Op, ["outcome"] = outcome, ["ticks"] = op.TicksJson() };
        try
        {
            using var cts = new CancellationTokenSource(control.RecordTimeout);
            await control.NotifyAsync(end, cts.Token);
        }
        catch (Exception)
        {
            // end is fire-and-forget: a lost frame loses one capture and never changes the response.
        }
    }

    internal static JsonObject ErrorIdentity(Exception ex) => new()
    {
        ["kind"] = ex.GetType().FullName ?? ex.GetType().Name,
        ["message"] = ex.Message,
        ["frame"] = AppFrame(ex),
    };

    // The first frame with a source file under the working directory, which skips dependencies and the shim.
    private static string? AppFrame(Exception ex)
    {
        var cwd = Directory.GetCurrentDirectory();
        return new StackTrace(ex, true).GetFrames()
            .Where(f => f.GetFileName() is not null && f.GetMethod()?.DeclaringType?.Assembly != typeof(Control).Assembly)
            .Select(f => (Path: Path.GetRelativePath(cwd, f.GetFileName()!).Replace('\\', '/'), f.GetFileLineNumber()))
            .Where(x => !x.Path.StartsWith("..", StringComparison.Ordinal) && !Path.IsPathRooted(x.Path))
            .Select(x => $"{x.Path}:{x.Item2}")
            .FirstOrDefault();
    }
}
