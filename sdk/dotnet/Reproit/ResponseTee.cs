using System.Buffers;
using System.IO.Pipelines;
using Microsoft.AspNetCore.Http.Features;

namespace ReproitSdk;

// Copies the response body while the handler writes it. Each call goes to the stream or the writer of the server,
// which keeps its buffer, its framing, and its flushes. So output that the handler never flushed still goes out.
internal sealed class ResponseTee : IHttpResponseBodyFeature
{
    private readonly IHttpResponseBodyFeature _inner;
    private readonly BodyCopy _copy = new();
    private TeeWriter? _writer;
    private bool _completed;

    private ResponseTee(IHttpResponseBodyFeature inner) => (_inner, Stream) = (inner, new TeeStream(inner.Stream, _copy));

    public static ResponseTee? Install(HttpContext ctx)
    {
        if (ctx.Features.Get<IHttpResponseBodyFeature>() is not { } inner) return null;
        var tee = new ResponseTee(inner);
        ctx.Features.Set<IHttpResponseBodyFeature>(tee);
        return tee;
    }

    // A handler that left its own feature in place keeps it, as without the SDK.
    public void Remove(HttpContext ctx)
    {
        if (ReferenceEquals(ctx.Features.Get<IHttpResponseBodyFeature>(), this)) ctx.Features.Set(_inner);
    }

    public Stream Stream { get; }
    public PipeWriter Writer => _writer ??= new TeeWriter(_inner.Writer, _copy);
    public void DisableBuffering() => _inner.DisableBuffering();
    public Task StartAsync(CancellationToken cancellationToken = default) => _inner.StartAsync(cancellationToken);
    public Task CompleteAsync()
    {
        _completed = true;
        return _inner.CompleteAsync();
    }

    // The server would read the file past the copy, so the file goes through the stream, as Kestrel sends it.
    public Task SendFileAsync(string path, long offset, long? count, CancellationToken cancellationToken = default) =>
        SendFileFallback.SendFileAsync(Stream, path, offset, count, cancellationToken);

    // True when the client could read all of the response, so that it can close before the handler returns.
    public bool IsWhole(HttpContext ctx) => ctx.Response.HasStarted && (_completed || HttpMethods.IsHead(ctx.Request.Method)
        || ctx.Response.StatusCode is StatusCodes.Status204NoContent or StatusCodes.Status304NotModified
        || _copy.Length >= ctx.Response.ContentLength);

    // The `response` object for `end`, or null when the body went over the cap or a header cannot be read.
    public JsonObject? Capture(HttpResponse response)
    {
        if (_copy.Bytes() is not { } body) return null;
        try
        {
            return new JsonObject
            {
                ["status"] = response.StatusCode,
                ["headers"] = ReproitMiddleware.HeadersJson(response.Headers),
                ["body"] = ReproitMiddleware.BodyJson(body),
            };
        }
        catch (Exception)
        {
            return null;
        }
    }
}

// At most 4 MiB. Past the cap it drops the copy, so the engine never gets a cut body.
internal sealed class BodyCopy
{
    // Null once the body is over the cap.
    private ArrayBufferWriter<byte>? _bytes = new();

    // All bytes, also those past the cap.
    public long Length { get; private set; }

    public void Add(ReadOnlySpan<byte> bytes)
    {
        Length += bytes.Length;
        if (_bytes?.WrittenCount + bytes.Length > ReproitMiddleware.MaxBodyBytes) _bytes = null;
        _bytes?.Write(bytes);
    }

    public byte[]? Bytes() => _bytes?.WrittenSpan.ToArray();
}

internal sealed class TeeWriter(PipeWriter inner, BodyCopy copy) : PipeWriter
{
    private Memory<byte> _memory;

    public override bool CanGetUnflushedBytes => inner.CanGetUnflushedBytes;
    public override long UnflushedBytes => inner.UnflushedBytes;
    public override Memory<byte> GetMemory(int sizeHint = 0) => _memory = inner.GetMemory(sizeHint);
    public override Span<byte> GetSpan(int sizeHint = 0) => GetMemory(sizeHint).Span;

    // The bytes are read before the server takes them back. A bad count gets the error of the server.
    public override void Advance(int bytes)
    {
        var count = Math.Clamp(bytes, 0, _memory.Length);
        copy.Add(_memory.Span[..count]);
        _memory = _memory[count..];
        inner.Advance(bytes);
    }

    public override ValueTask<FlushResult> WriteAsync(ReadOnlyMemory<byte> source, CancellationToken cancellationToken = default)
    {
        copy.Add(source.Span);
        return inner.WriteAsync(source, cancellationToken);
    }

    public override ValueTask<FlushResult> FlushAsync(CancellationToken cancellationToken = default) => inner.FlushAsync(cancellationToken);
    public override void CancelPendingFlush() => inner.CancelPendingFlush();
    public override void Complete(Exception? exception = null) => inner.Complete(exception);
    public override ValueTask CompleteAsync(Exception? exception = null) => inner.CompleteAsync(exception);
}

internal sealed class TeeStream(Stream inner, BodyCopy copy) : Stream
{
    public override bool CanRead => false;
    public override bool CanSeek => false;
    public override bool CanWrite => true;
    public override long Length => throw new NotSupportedException();
    public override long Position { get => throw new NotSupportedException(); set => throw new NotSupportedException(); }
    public override void Flush() => inner.Flush();
    public override Task FlushAsync(CancellationToken cancellationToken) => inner.FlushAsync(cancellationToken);
    public override int Read(byte[] buffer, int offset, int count) => throw new NotSupportedException();
    public override long Seek(long offset, SeekOrigin origin) => throw new NotSupportedException();
    public override void SetLength(long value) => throw new NotSupportedException();
    public override void Write(byte[] buffer, int offset, int count) => Write(buffer.AsSpan(offset, count));
    public override void Write(ReadOnlySpan<byte> buffer)
    {
        copy.Add(buffer);
        inner.Write(buffer);
    }

    public override Task WriteAsync(byte[] buffer, int offset, int count, CancellationToken cancellationToken) =>
        WriteAsync(buffer.AsMemory(offset, count), cancellationToken).AsTask();

    public override ValueTask WriteAsync(ReadOnlyMemory<byte> buffer, CancellationToken cancellationToken = default)
    {
        copy.Add(buffer.Span);
        return inner.WriteAsync(buffer, cancellationToken);
    }

    // The base class would use the blocking write, which Kestrel refuses.
    public override IAsyncResult BeginWrite(byte[] buffer, int offset, int count, AsyncCallback? callback, object? state) =>
        TaskToAsyncResult.Begin(WriteAsync(buffer, offset, count, CancellationToken.None), callback, state);
    public override void EndWrite(IAsyncResult asyncResult) => TaskToAsyncResult.End(asyncResult);
}
