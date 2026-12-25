using System.Diagnostics;
using Microsoft.AspNetCore.Http.Features;

namespace ReproitSdk;

internal sealed class ReproitMiddleware(RequestDelegate next)
{
    internal const int MaxBodyBytes = 4 * 1024 * 1024;
    internal const string NoReplayData = "replay has no recorded data for this request. Run it with \"reproit <id>\".";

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
        JsonObject? error = null;
        // The tee exists only when the engine wants this response, so other requests pay nothing.
        var original = ctx.Response.Body;
        var tee = op.CaptureResponse ? new TeeStream(original) : null;
        if (tee is not null) ctx.Response.Body = tee;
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
            ctx.Response.Body = original;
            var status = error is null ? ctx.Response.StatusCode : StatusCodes.Status500InternalServerError;
            await EndAsync(control, op, status, error, error is null ? tee?.Capture(ctx.Response) : null);
        }
    }

    private static async Task<OpContext> BeginAsync(HttpContext ctx, Control control)
    {
        byte[]? body = null;
        var reason = Control.TooLarge;
        try
        {
            body = await ReadBodyAsync(ctx.Request);
        }
        catch (Exception) when (!control.IsReplay)
        {
            // The app gets the same error from its own read.
            reason = Control.Unreadable;
        }
        if (body is null && control.IsReplay)
            throw new InvalidOperationException("body over the 4 MiB capture limit");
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
    internal static async Task<(OpContext Op, JsonObject Reply)> StartAsync(Control control, Func<bool, string> opId,
        string trace, string? parent, JsonObject start)
    {
        using var cts = new CancellationTokenSource(control.IsReplay ? TimeSpan.FromSeconds(30) : control.RecordTimeout);
        await control.ConnectAsync(cts.Token);
        var replay = control.IsReplay;
        var op = opId(replay);
        if (!OpContext.ValidId(op))
            throw new InvalidOperationException("replay has no valid op ID");
        start["op"] = op;
        if ((string?)start["t"] == "start")
        {
            start["trace"] = trace;
            if (parent is not null) start["parent"] = parent;
        }
        var reply = await control.RequestAsync(start, cts.Token);
        var ticks = replay ? reply["ticks"] as JsonObject ?? throw new InvalidOperationException("no ticks") : null;
        // Replay always captures. Record captures only when the engine asked for this op.
        return (new OpContext(op, ticks, trace) { CaptureResponse = replay || (bool?)reply["capture_response"] == true }, reply);
    }

    // Reads the body once and rewinds, so the app reads the same bytes. Null means over the limit.
    private static async Task<byte[]?> ReadBodyAsync(HttpRequest request)
    {
        request.EnableBuffering(bufferThreshold: 1 << 20);
        try
        {
            using var buffer = new MemoryStream();
            var chunk = new byte[16 * 1024];
            for (var n = await request.Body.ReadAsync(chunk); n > 0; n = await request.Body.ReadAsync(chunk))
            {
                buffer.Write(chunk, 0, n);
                if (buffer.Length > MaxBodyBytes) return null;
            }
            return buffer.ToArray();
        }
        finally
        {
            request.Body.Position = 0;
        }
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
        new([.. headers.SelectMany(h => h.Value.Select(v => (JsonNode)new JsonArray(h.Key.ToLowerInvariant(), v)))]);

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
        var outcome = new JsonObject { ["status"] = status, ["error"] = error };
        if (response is not null) outcome["response"] = response;
        if (op.Reason is { } reason) outcome["capture_reason"] = reason;
        var end = new JsonObject { ["t"] = "end", ["op"] = op.Op, ["outcome"] = outcome, ["ticks"] = op.TicksJson() };
        try
        {
            using var cts = new CancellationTokenSource(acknowledged ? TimeSpan.FromSeconds(30) : control.RecordTimeout);
            if (acknowledged)
                await control.RequestAsync(end, cts.Token);
            else
                await control.NotifyAsync(end, cts.Token);
        }
        catch (Exception)
        {
            // A lost end frame loses one capture and never changes the response.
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

// Copies what the app writes into a buffer of at most 4 MiB. Past the cap it drops the copy
// and keeps passing bytes on, so the client always gets the whole body and the engine never a cut one.
internal sealed class TeeStream(Stream inner) : Stream
{
    private readonly MemoryStream _copy = new();
    private bool _over;

    public override bool CanRead => false;
    public override bool CanSeek => false;
    public override bool CanWrite => true;
    public override long Length => throw new NotSupportedException();
    public override long Position { get => throw new NotSupportedException(); set => throw new NotSupportedException(); }
    public override void Flush() => inner.Flush();
    public override Task FlushAsync(CancellationToken ct) => inner.FlushAsync(ct);
    public override int Read(byte[] buffer, int offset, int count) => throw new NotSupportedException();
    public override long Seek(long offset, SeekOrigin origin) => throw new NotSupportedException();
    public override void SetLength(long value) => throw new NotSupportedException();
    public override void Write(byte[] buffer, int offset, int count) => Write(buffer.AsSpan(offset, count));
    public override void Write(ReadOnlySpan<byte> buffer)
    {
        Keep(buffer);
        inner.Write(buffer);
    }

    public override Task WriteAsync(byte[] buffer, int offset, int count, CancellationToken ct) =>
        WriteAsync(buffer.AsMemory(offset, count), ct).AsTask();

    public override ValueTask WriteAsync(ReadOnlyMemory<byte> buffer, CancellationToken ct = default)
    {
        Keep(buffer.Span);
        return inner.WriteAsync(buffer, ct);
    }

    private void Keep(ReadOnlySpan<byte> bytes)
    {
        if (_over) return;
        if (_copy.Length + bytes.Length > ReproitMiddleware.MaxBodyBytes)
        {
            _over = true;
            _copy.SetLength(0);
            return;
        }
        _copy.Write(bytes);
    }

    // The `response` object for `end`, or null when the body went over the cap.
    public JsonObject? Capture(HttpResponse response)
    {
        if (_over) return null;
        return new JsonObject
        {
            ["status"] = response.StatusCode,
            ["headers"] = ReproitMiddleware.HeadersJson(response.Headers),
            ["body"] = ReproitMiddleware.BodyJson(_copy.ToArray()),
        };
    }
}
