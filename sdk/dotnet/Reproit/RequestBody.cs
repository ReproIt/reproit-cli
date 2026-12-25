using System.Diagnostics;
using System.IO.Pipelines;
using System.Runtime.ExceptionServices;
using Microsoft.AspNetCore.Http.Features;

namespace ReproitSdk;

// Reads the request body before the handler, because the start frame holds it. The read never goes past the
// capture limit, the size limit of the server, or a bounded wait, and the handler then reads the same bytes.
internal static class RequestBody
{
    // The longest pause with no new bytes in record mode. A duplex client sends more only after the handler answers,
    // so a longer pause would delay it more. It is longer than most round trips, because an upload pauses for one.
    private static readonly TimeSpan Idle = TimeSpan.FromMilliseconds(250);

    // The body, or null with the reason of the skip frame.
    public static async Task<(byte[]? Body, string Reason)> ReadAheadAsync(HttpContext ctx, bool replay, TimeSpan wait)
    {
        var request = ctx.Request;
        if (ctx.Features.Get<IHttpRequestBodyDetectionFeature>() is { CanHaveBody: false }) return ([], "");
        var limit = ctx.Features.Get<IHttpMaxRequestBodySizeFeature>();
        var cap = replay ? ReproitMiddleware.MaxBodyBytes : Math.Min(ReproitMiddleware.MaxBodyBytes, limit?.MaxRequestBodySize ?? long.MaxValue);
        // The handler reads this body itself. The server still lets it change the limit, and refuses the body.
        if (request.ContentLength > cap) return (null, Reason(request.ContentLength.Value));
        BodyLimit? own = null;
        if (limit is { IsReadOnly: false })
        {
            // The server fixes its limit at the first read. So this read lifts it, and the stream below keeps the
            // limit that the handler sees and can still change.
            own = new BodyLimit(limit.MaxRequestBodySize);
            limit.MaxRequestBodySize = null;
            ctx.Features.Set<IHttpMaxRequestBodySizeFeature>(own);
        }
        using var copy = new MemoryStream();
        var ended = false;
        ExceptionDispatchInfo? failure = null;
        try
        {
            ended = await FillAsync(request.BodyReader, copy, cap, replay ? wait : Idle, wait);
        }
        catch (Exception ex)
        {
            // The app gets the same error from its own read.
            failure = ExceptionDispatchInfo.Capture(ex);
        }
        var body = copy.ToArray();
        request.Body = new ReadAheadStream(ctx, body, request.Body, ended, failure, own);
        return ended && body.Length <= cap ? (body, "") : (null, Reason(body.Length));
    }

    private static string Reason(long bytes) => bytes > ReproitMiddleware.MaxBodyBytes ? Control.TooLarge : Control.Unreadable;

    // True when the body ended. It stops after `idle` with no new bytes, or after `wait` in all for a client that
    // sends a little all the time. Replay needs the whole request, so there both are the same.
    private static async Task<bool> FillAsync(PipeReader reader, MemoryStream copy, long cap, TimeSpan idle, TimeSpan wait)
    {
        var clock = Stopwatch.StartNew();
        var cancelled = false;
        while (true)
        {
            var read = reader.ReadAsync().AsTask();
            if (!read.IsCompleted && !cancelled)
            {
                var left = TimeSpan.FromTicks(Math.Clamp((wait - clock.Elapsed).Ticks, 0, idle.Ticks));
                await ((Task)read.WaitAsync(left)).ConfigureAwait(ConfigureAwaitOptions.SuppressThrowing);
                if (!read.IsCompleted)
                {
                    reader.CancelPendingRead();
                    cancelled = true;
                }
            }
            var result = await read;
            foreach (var part in result.Buffer) copy.Write(part.Span);
            reader.AdvanceTo(result.Buffer.End);
            if (result.IsCompleted) return true;
            if (result.IsCanceled) return false;
            // A cancel that came too late for its read ends the next one, which must not be a read of the handler.
            if (!cancelled && copy.Length > cap) return false;
        }
    }
}

// The size limit that the handler sees, with the rules of the server: fixed from the first read of the handler on.
internal sealed class BodyLimit(long? max) : IHttpMaxRequestBodySizeFeature
{
    private long? _max = max;
    private long _read;

    public bool IsReadOnly { get; private set; }

    public long? MaxRequestBodySize
    {
        get => _max;
        set
        {
            if (IsReadOnly)
                throw new InvalidOperationException("The maximum request body size cannot be modified after the app has already started reading from the request body.");
            if (value < 0) throw new ArgumentOutOfRangeException(nameof(value), "Value must be null or a non-negative number.");
            _max = value;
        }
    }

    public void Start(long? length)
    {
        IsReadOnly = true;
        Check(length ?? 0);
    }

    public void Count(int bytes) => Check(_read += bytes);

    private void Check(long bytes)
    {
        if (bytes > _max)
            throw new BadHttpRequestException($"Request body too large. The max request body size is {_max} bytes.", StatusCodes.Status413PayloadTooLarge);
    }
}

// The bytes that were read ahead, then the rest of the body from the server.
internal sealed class ReadAheadStream(HttpContext ctx, byte[] ahead, Stream rest, bool ended, ExceptionDispatchInfo? failure, BodyLimit? limit) : Stream
{
    private readonly long? _length = ctx.Request.ContentLength;
    private int _served;

    public override bool CanRead => true;
    public override bool CanSeek => false;
    public override bool CanWrite => false;
    public override long Length => throw new NotSupportedException();
    public override long Position { get => throw new NotSupportedException(); set => throw new NotSupportedException(); }

    public override async ValueTask<int> ReadAsync(Memory<byte> buffer, CancellationToken cancellationToken = default)
    {
        cancellationToken.ThrowIfCancellationRequested();
        limit?.Start(_length);
        var count = Math.Min(buffer.Length, ahead.Length - _served);
        if (_served < ahead.Length)
        {
            ahead.AsMemory(_served, count).CopyTo(buffer);
            _served += count;
        }
        else
        {
            failure?.Throw();
            count = ended ? 0 : await rest.ReadAsync(buffer, cancellationToken);
        }
        limit?.Count(count);
        return count;
    }

    public override Task<int> ReadAsync(byte[] buffer, int offset, int count, CancellationToken cancellationToken) =>
        ReadAsync(buffer.AsMemory(offset, count), cancellationToken).AsTask();

    // A server that forbids a blocking read refuses it here with its own error.
    public override int Read(byte[] buffer, int offset, int count) =>
        ctx.Features.Get<IHttpBodyControlFeature>() is { AllowSynchronousIO: false }
            ? rest.Read(buffer, offset, count)
            : ReadAsync(buffer, offset, count, CancellationToken.None).GetAwaiter().GetResult();

    // The base class would use the blocking read.
    public override IAsyncResult BeginRead(byte[] buffer, int offset, int count, AsyncCallback? callback, object? state) =>
        TaskToAsyncResult.Begin(ReadAsync(buffer, offset, count, CancellationToken.None), callback, state);
    public override int EndRead(IAsyncResult asyncResult) => TaskToAsyncResult.End<int>(asyncResult);

    public override void Flush() { }
    public override Task FlushAsync(CancellationToken cancellationToken) => Task.CompletedTask;
    public override long Seek(long offset, SeekOrigin origin) => throw new NotSupportedException();
    public override void SetLength(long value) => throw new NotSupportedException();
    public override void Write(byte[] buffer, int offset, int count) => throw new NotSupportedException();
}
