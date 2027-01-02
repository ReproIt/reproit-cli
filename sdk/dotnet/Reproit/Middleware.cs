using System.Diagnostics;
using Microsoft.AspNetCore.Diagnostics;
using Microsoft.AspNetCore.Http.Features;
using Microsoft.AspNetCore.Http.Timeouts;

namespace ReproitSdk;

internal sealed class ReproitMiddleware(RequestDelegate next)
{
    internal const int MaxBodyBytes = 4 * 1024 * 1024;
    internal const string NoReplayData = "replay has no recorded data for this request. Run it with \"reproit <id>\".";

    public async Task InvokeAsync(HttpContext ctx)
    {
        var control = Control.Instance;
        if (!control.Enabled || control.Skipping)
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
            {
                ctx.Response.StatusCode = StatusCodes.Status500InternalServerError;
                ctx.Response.ContentType = "text/plain";
                await ctx.Response.WriteAsync($"reproit: {NoReplayData}");
            }
            else
            {
                await next(ctx);
            }
            return;
        }
        OpContext.Current = op;
        JsonObject? error = null, handledError = null;
        // The token of the server. The app can put its own one in the context, for example for a timeout.
        var client = ctx.RequestAborted;
        // The tee exists only when the engine wants this response, so other requests pay nothing.
        var tee = op.CaptureResponse ? ResponseTee.Install(ctx) : null;
        try
        {
            await next(ctx);
            // UseExceptionHandler answers the error itself, so it never comes out of `next`.
            if (ctx.Response.StatusCode >= 500 && ctx.Features.Get<IExceptionHandlerFeature>() is { } handled)
                handledError = ErrorIdentity(handled.Error);
        }
        catch (Exception ex)
        {
            // The error that tells the app of a lost client is no failure of the app.
            if (!(ex is OperationCanceledException or IOException && Left(ctx, client))) error = ErrorIdentity(ex);
            throw;
        }
        finally
        {
            tee?.Remove(ctx);
            var status = error is null ? ctx.Response.StatusCode : StatusCodes.Status500InternalServerError;
            var cut = error is null && Left(ctx, client) && tee?.IsWhole(ctx) != true;
            // A 499 is no failure and no success. A failure that the app had answered stays one.
            if (!cut) await EndAsync(control, op, status, error ?? handledError, error is null ? tee?.Capture(ctx.Response) : null);
            // Replay sends nothing, because its request got no answer.
            else if (!control.IsReplay) await EndAsync(control, op, status >= 500 ? status : StatusCodes.Status499ClientClosedRequest, null);
        }
    }

    // The timeout middleware of ASP.NET Core cancels the same token, but its client gets a 504.
    private static bool Left(HttpContext ctx, CancellationToken client) => client.IsCancellationRequested
        && ctx.Features.Get<IHttpRequestTimeoutFeature>()?.RequestTimeoutToken.IsCancellationRequested != true;

    private static async Task<OpContext> BeginAsync(HttpContext ctx, Control control)
    {
        var (body, reason) = await RequestBody.ReadAheadAsync(ctx, control.IsReplay, control.Budget);
        if (body is null && control.IsReplay)
            throw new InvalidOperationException($"the request body has no capture: {reason}");
        var trace = ctx.Request.Headers["x-reproit-trace"].ToString();
        var parent = ctx.Request.Headers["x-reproit-parent"].ToString();
        var target = ctx.Features.Get<IHttpRequestFeature>()?.RawTarget ?? ctx.Request.Path + ctx.Request.QueryString;
        var start = body is null ? SkipFrame(target, reason) : StartFrame(CaptureRequest(ctx, target, body));
        return (await StartAsync(control, replay => replay ? ctx.Request.Headers["x-reproit-op"].ToString() : OpContext.NewId(8),
            OpContext.ValidId(trace) ? trace : OpContext.NewId(16), OpContext.ValidId(parent) ? parent : null, start)).Op;
    }

    internal static JsonObject StartFrame(JsonObject req) => new() { ["t"] = "start", ["req"] = req };

    internal static JsonObject SkipFrame(string target, string reason) =>
        new() { ["t"] = "skip", ["target"] = target, ["reason"] = reason };

    // Connects, picks the op ID for the mode the engine reports, and sends the start or skip frame. Inbound requests and jobs share it.
    internal static async Task<(OpContext Op, JsonObject? Reply)> StartAsync(Control control, Func<bool, string> opId,
        string trace, string? parent, JsonObject start)
    {
        var (replay, op) = (false, "");
        var (link, reply) = await control.OpenAsync(() =>
        {
            replay = control.IsReplay;
            op = opId(replay);
            if (!OpContext.ValidId(op))
                throw new InvalidOperationException("replay has no valid op ID");
            start["op"] = op;
            if ((string?)start["t"] == "start")
            {
                start["trace"] = trace;
                if (parent is not null) start["parent"] = parent;
            }
            return start;
        });
        var ticks = replay ? reply!["ticks"] as JsonObject ?? throw new InvalidOperationException("no ticks") : null;
        // Replay always captures. Record captures only when the engine asked for this op, which it never does for one
        // that does not wait.
        var capture = replay || (bool?)reply?["capture_response"] == true;
        return (new OpContext(op, ticks, trace) { Link = link, CaptureResponse = capture }, reply);
    }

    private static JsonObject CaptureRequest(HttpContext ctx, string target, byte[] body)
    {
        return new JsonObject
        {
            ["method"] = ctx.Request.Method,
            ["target"] = target,
            ["headers"] = HeadersJson(ctx.Request.Headers),
            ["body"] = BodyJson(body),
        };
    }

    internal static JsonArray HeadersJson(IHeaderDictionary headers) =>
        new([.. headers.SelectMany(h => h.Value.Where(v => v is not null).Select(v => (JsonNode)new JsonArray(h.Key.ToLowerInvariant(), v)))]);

    // {"text"} for valid UTF-8, else {"b64"}.
    internal static JsonObject BodyJson(byte[] body)
    {
        try
        {
            return new JsonObject { ["text"] = new UTF8Encoding(false, true).GetString(body) };
        }
        catch (DecoderFallbackException)
        {
            return new JsonObject { ["b64"] = Convert.ToBase64String(body) };
        }
    }

    internal static async Task EndAsync(Control control, OpContext op, int status, JsonObject? error, JsonObject? response = null,
        bool acknowledged = false)
    {
        try
        {
            // The engine reads the status as 16 bits.
            var outcome = new JsonObject { ["status"] = Math.Clamp(status, 0, ushort.MaxValue), ["error"] = error };
            if (response is not null) outcome["response"] = response;
            if (op.Reason is { } reason) outcome["capture_reason"] = reason;
            var end = new JsonObject { ["t"] = "end", ["op"] = op.Op, ["outcome"] = outcome, ["ticks"] = op.TicksJson() };
            await control.EndAsync(op.Link!, end, acknowledged);
        }
        catch (Exception)
        {
            // A lost end frame loses one capture and never changes the response.
        }
    }

    internal static JsonObject ErrorIdentity(Exception ex) => new()
    {
        ["kind"] = ex.GetType().FullName ?? ex.GetType().Name,
        ["message"] = MessageOf(ex),
        ["frame"] = AppFrame(ex),
    };

    // The message getter is app code, and its own error must not replace the error that it describes.
    internal static string MessageOf(Exception ex)
    {
        try
        {
            return ex.Message ?? "";
        }
        catch (Exception)
        {
            return "the message of the error is not readable";
        }
    }

    // The first frame with a source file under the working directory, which skips dependencies and the shim.
    private static string? AppFrame(Exception ex)
    {
        try
        {
            var cwd = Directory.GetCurrentDirectory();
            return new StackTrace(ex, true).GetFrames()
                .Where(f => f.GetFileName() is not null && f.GetMethod()?.DeclaringType?.Assembly != typeof(Control).Assembly)
                .Select(f => (Path: Path.GetRelativePath(cwd, f.GetFileName()!).Replace('\\', '/'), f.GetFileLineNumber()))
                .Where(x => !x.Path.StartsWith("..", StringComparison.Ordinal) && !Path.IsPathRooted(x.Path))
                .Select(x => $"{x.Path}:{x.Item2}")
                .FirstOrDefault();
        }
        catch (Exception)
        {
            // The working directory can be deleted. The frame is optional, and the error of the app is not.
            return null;
        }
    }
}
