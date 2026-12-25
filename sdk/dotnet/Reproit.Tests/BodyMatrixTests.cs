using System.Net.Sockets;
using System.Security.Cryptography;
using Microsoft.AspNetCore.Http.Features;
using Microsoft.AspNetCore.Server.Kestrel.Core;

namespace ReproitSdk.Tests;

// Each case runs on Kestrel over a raw socket, once without the SDK and once with it and response capture on.
// The client must get the same bytes, headers, and framing.
public sealed class BodyMatrixTests
{
    private const int Mb = 1024 * 1024;
    private static readonly TimeSpan Hang = TimeSpan.FromSeconds(10);

    private static long? Limit(HttpContext c) => c.Features.Get<IHttpMaxRequestBodySizeFeature>()!.MaxRequestBodySize;
    private static bool Fixed(HttpContext c) => c.Features.Get<IHttpMaxRequestBodySizeFeature>()!.IsReadOnly;
    private static void SetLimit(HttpContext c, long? limit) => c.Features.Get<IHttpMaxRequestBodySizeFeature>()!.MaxRequestBodySize = limit;

    // Reads the body and answers with what the handler saw.
    private static async Task Digest(HttpContext c)
    {
        var before = (Limit(c), Fixed(c), c.Request.Body.CanSeek);
        using var hash = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
        var (buffer, total) = (new byte[64 * 1024], 0L);
        for (var n = await c.Request.Body.ReadAsync(buffer); n > 0; n = await c.Request.Body.ReadAsync(buffer))
        {
            hash.AppendData(buffer, 0, n);
            total += n;
        }
        await c.Response.WriteAsync($"{before} {Fixed(c)} {total} {Convert.ToHexString(hash.GetHashAndReset())}");
    }

    private static async Task ReadWithReader(HttpContext c)
    {
        var total = 0L;
        while (true)
        {
            var read = await c.Request.BodyReader.ReadAsync();
            total += read.Buffer.Length;
            c.Request.BodyReader.AdvanceTo(read.Buffer.End);
            if (read.IsCompleted) break;
        }
        await c.Response.WriteAsync($"{total}");
    }

    private static RequestDelegate WithLimit(long? limit, RequestDelegate next) => c =>
    {
        SetLimit(c, limit);
        return next(c);
    };

    private static async Task LateLimit(HttpContext c)
    {
        _ = await c.Request.Body.ReadAsync(new byte[1]);
        try { SetLimit(c, 5); }
        catch (InvalidOperationException e) { await c.Response.WriteAsync(e.Message); }
    }

    private static async Task BlockingRead(HttpContext c)
    {
        try { _ = c.Request.Body.Read(new byte[1], 0, 1); }
        catch (InvalidOperationException e) { await c.Response.WriteAsync(e.Message); }
    }

    private static void Put(HttpContext c, string text)
    {
        var bytes = Encoding.UTF8.GetBytes(text);
        bytes.CopyTo(c.Response.BodyWriter.GetSpan(bytes.Length));
        c.Response.BodyWriter.Advance(bytes.Length);
    }

    private static Task Unflushed(HttpContext c)
    {
        Put(c, "one ");
        Put(c, "two");
        return Task.CompletedTask;
    }

    private static async Task MixedWrites(HttpContext c)
    {
        await c.Response.StartAsync();
        Put(c, "one ");
        await c.Response.BodyWriter.FlushAsync();
        await c.Response.Body.WriteAsync("two "u8.ToArray());
        await Task.Factory.FromAsync(c.Response.Body.BeginWrite, c.Response.Body.EndWrite, "three "u8.ToArray(), 0, 6, null);
        await c.Response.BodyWriter.WriteAsync("four "u8.ToArray());
        Put(c, "five");
    }

    private static async Task WithLength(HttpContext c)
    {
        c.Response.ContentLength = 7;
        await c.Response.WriteAsync("one ");
        Put(c, "two");
    }

    private static async Task Complete(HttpContext c)
    {
        Put(c, "whole");
        await c.Response.CompleteAsync();
        // The client has the whole response now, so it closes, and only then the handler returns.
        await Task.Delay(50);
    }

    private static Task SendFile(HttpContext c) => c.Response.SendFileAsync(Path.Combine(E2eTests.Repo, "sdk", "hostile_values.json"), 5, 200);

    private static Task ThrowUnflushed(HttpContext c)
    {
        Put(c, "lost");
        throw new InvalidOperationException("early");
    }

    private static async Task ThrowLate(HttpContext c)
    {
        await c.Response.WriteAsync("partial");
        await c.Response.Body.FlushAsync();
        throw new InvalidOperationException("late");
    }

    // One event at a time: each waits until the client has the event before it.
    private static async Task Events(HttpContext c)
    {
        c.Response.ContentType = "text/event-stream";
        c.Features.Get<IHttpResponseBodyFeature>()!.DisableBuffering();
        for (var i = 0; i < 3; i++)
        {
            await c.Response.WriteAsync($"data: {i}\n\n");
            await c.Response.Body.FlushAsync();
            await c.RequestServices.GetRequiredService<SemaphoreSlim>().WaitAsync(Hang);
        }
    }

    private static async Task Duplex(HttpContext c)
    {
        await c.Response.WriteAsync("ready ");
        await c.Response.Body.FlushAsync();
        await Digest(c);
    }

    private sealed record Case(RequestDelegate Handler, int? Body = null, bool Chunked = false, long? ServerLimit = 8 * Mb, string? WaitFor = null, string? Skip = null);

    private static readonly Dictionary<string, Case> Cases = new()
    {
        ["no body"] = new(Digest),
        ["small"] = new(Digest, 5),
        ["small, reader"] = new(ReadWithReader, 5),
        ["empty"] = new(Digest, 0),
        ["exact cap"] = new(Digest, 4 * Mb),
        ["over cap"] = new(Digest, (4 * Mb) + 1, Skip: "too_large"),
        ["chunked"] = new(Digest, 100_000, Chunked: true),
        ["chunked, empty"] = new(Digest, 0, Chunked: true),
        ["chunked, exact cap"] = new(Digest, 4 * Mb, Chunked: true),
        ["chunked, over cap"] = new(Digest, 6 * Mb, Chunked: true, Skip: "too_large"),
        ["chunked over cap, reader"] = new(ReadWithReader, 6 * Mb, Chunked: true, Skip: "too_large"),
        ["raised, 20 MB"] = new(WithLimit(null, Digest), 20 * Mb, Skip: "too_large"),
        ["raised, 20 MB chunked"] = new(WithLimit(30 * Mb, Digest), 20 * Mb, Chunked: true, Skip: "too_large"),
        ["raised over a small server limit"] = new(WithLimit(2000, Digest), 1500, ServerLimit: 1000, Skip: "unreadable"),
        ["raised over a small server limit, chunked"] = new(WithLimit(null, Digest), 1500, Chunked: true, ServerLimit: 1000, Skip: "unreadable"),
        ["over the server limit"] = new(Digest, 1500, ServerLimit: 1000, Skip: "unreadable"),
        ["over the server limit, chunked"] = new(Digest, 1500, Chunked: true, ServerLimit: 1000, Skip: "unreadable"),
        ["lowered"] = new(WithLimit(10, Digest), 100),
        ["lowered, chunked"] = new(WithLimit(10, Digest), 100, Chunked: true),
        ["lowered, exact"] = new(WithLimit(100, Digest), 100),
        ["lowered, over cap"] = new(WithLimit(10, Digest), 5 * Mb, Skip: "too_large"),
        ["lowered, not read"] = new(WithLimit(10, c => c.Response.WriteAsync("fine")), 100),
        ["negative limit"] = new(WithLimit(-1, Digest), 5),
        ["limit after a read"] = new(LateLimit, 5),
        ["blocking read"] = new(BlockingRead, 5),
        ["not read"] = new(c => c.Response.WriteAsync("fine"), 100_000, Chunked: true),
        ["unflushed writer"] = new(Unflushed),
        ["mixed writes"] = new(MixedWrites),
        ["content length"] = new(WithLength),
        ["completed early"] = new(Complete),
        ["send file"] = new(SendFile),
        ["throws before the start"] = new(ThrowUnflushed),
        ["throws after a partial write"] = new(ThrowLate),
        ["event stream"] = new(Events, WaitFor: "data: "),
        ["duplex"] = new(Duplex, 1000, Chunked: true, WaitFor: "ready ", Skip: "unreadable"),
        ["duplex with a length"] = new(Duplex, 1000, WaitFor: "ready ", Skip: "unreadable"),
    };

    public static TheoryData<string> Names => new(Cases.Keys);

    [Theory]
    [MemberData(nameof(Names))]
    public async Task The_client_gets_the_same_response_with_and_without_the_sdk(string name)
    {
        var test = Cases[name];
        using var engine = new FakeEngine(captureResponse: true);
        var bare = await RunAsync(test, TestControl.New(null, null));
        var with = await RunAsync(test, TestControl.New(engine.Address, engine.Mode));
        Assert.NotEmpty(bare);
        Assert.Equal(bare, with);
        // The op still opens and ends, and a body that was read whole is in the start frame.
        Assert.Single(await engine.EndsAsync());
        Assert.Equal(test.Skip, (string?)engine.Of("skip").SingleOrDefault()?["reason"]);
        if (test.Skip is null) Assert.Equal(test.Body ?? 0, ((string)engine.Of("start").Single()["req"]!["body"]!["text"]!).Length);
        if (name == "unflushed writer") Assert.Equal("one two", (string?)engine.Of("end")[0]["outcome"]!["response"]!["body"]!["text"]);
        if (name == "mixed writes") Assert.Equal("one two three four five", (string?)engine.Of("end")[0]["outcome"]!["response"]!["body"]!["text"]);
    }

    // Trailers carry the status of gRPC, and an HTTP/2 body needs no length.
    [Fact]
    public async Task Http2_keeps_trailers_and_a_body_without_a_length()
    {
        using var engine = new FakeEngine(captureResponse: true);
        var results = new List<string>();
        foreach (var control in new[] { TestControl.New(null, null), TestControl.New(engine.Address, engine.Mode) })
        {
            Control.Instance = control;
            var builder = WebApplication.CreateBuilder();
            builder.Logging.ClearProviders();
            builder.WebHost.ConfigureKestrel(o => o.Listen(IPAddress.Loopback, 0, l => l.Protocols = HttpProtocols.Http2));
            await using var app = builder.Build();
            app.UseReproit();
            app.Run(async c =>
            {
                await Digest(c);
                c.Response.AppendTrailer("grpc-status", "0");
            });
            await app.StartAsync();
            using var client = new HttpClient { BaseAddress = new Uri(app.Urls.First()) };
            using var body = new StreamContent(new MemoryStream(new byte[1000]));
            body.Headers.ContentLength = null;
            using var request = new HttpRequestMessage(HttpMethod.Post, "/x") { Version = new(2, 0), VersionPolicy = HttpVersionPolicy.RequestVersionExact, Content = body };
            using var response = await client.SendAsync(request).WaitAsync(Hang);
            results.Add($"{await response.Content.ReadAsStringAsync()} {response.TrailingHeaders}");
        }
        Assert.Contains("grpc-status: 0", results[0], StringComparison.Ordinal);
        Assert.Equal(results[0], results[1]);
        Assert.Single(engine.Of("start"));
    }

    private static async Task<string> RunAsync(Case test, Control control)
    {
        Control.Instance = control;
        var builder = WebApplication.CreateBuilder();
        builder.Logging.ClearProviders();
        builder.WebHost.UseUrls("http://127.0.0.1:0");
        builder.Services.Configure<KestrelServerOptions>(o => o.Limits.MaxRequestBodySize = test.ServerLimit);
        var received = new SemaphoreSlim(0);
        builder.Services.AddSingleton(received);
        await using var app = builder.Build();
        app.UseReproit();
        app.Run(test.Handler);
        await app.StartAsync();
        using var client = new TcpClient { NoDelay = true };
        await client.ConnectAsync(IPAddress.Loopback, new Uri(app.Urls.First()).Port);
        return await ExchangeAsync(client.GetStream(), test, received).WaitAsync(Hang);
    }

    // Sends the request, with the second half of the body only after `WaitFor` arrived, and returns the raw response.
    private static async Task<string> ExchangeAsync(NetworkStream stream, Case test, SemaphoreSlim received)
    {
        var response = new StringBuilder();
        var seen = new TaskCompletionSource();
        var reading = Task.Run(async () =>
        {
            var (buffer, events) = (new byte[64 * 1024], 0);
            try
            {
                for (var n = await stream.ReadAsync(buffer); n > 0; n = await stream.ReadAsync(buffer))
                {
                    response.Append(Encoding.Latin1.GetString(buffer, 0, n));
                    if (test.WaitFor is null) continue;
                    var count = response.ToString().Split(test.WaitFor).Length - 1;
                    if (count > 0) seen.TrySetResult();
                    if (count > events) received.Release(count - events);
                    events = count;
                }
            }
            catch (IOException)
            {
                // The server aborts the connection of a handler that throws late. After a 413 a reset depends only on
                // how much of the refused body was still on its way.
                if (!response.ToString().StartsWith("HTTP/1.1 413", StringComparison.Ordinal)) response.Append("[reset]");
            }
        });
        var framing = test.Body is null ? "" : test.Chunked ? "Transfer-Encoding: chunked\r\n" : $"Content-Length: {test.Body}\r\n";
        await stream.WriteAsync(Encoding.ASCII.GetBytes($"{(test.Body is null ? "GET" : "POST")} /x HTTP/1.1\r\nHost: a\r\nConnection: close\r\n{framing}\r\n"));
        if (test.Body is { } size)
        {
            var body = new byte[size];
            Array.Fill(body, (byte)'x');
            await SendAsync(stream, body.AsMemory(0, size / 2), test.Chunked);
            if (test.WaitFor is not null) await seen.Task;
            await SendAsync(stream, body.AsMemory(size / 2), test.Chunked);
            if (test.Chunked) await stream.WriteAsync("0\r\n\r\n"u8.ToArray());
        }
        await reading;
        return string.Join("\r\n", response.ToString().Split("\r\n").Where(l => !l.StartsWith("Date: ", StringComparison.Ordinal)));
    }

    private static async Task SendAsync(NetworkStream stream, ReadOnlyMemory<byte> bytes, bool chunked)
    {
        if (bytes.IsEmpty) return;
        try
        {
            if (chunked) await stream.WriteAsync(Encoding.ASCII.GetBytes($"{bytes.Length:x}\r\n"));
            await stream.WriteAsync(bytes);
            if (chunked) await stream.WriteAsync("\r\n"u8.ToArray());
        }
        catch (IOException)
        {
            // A server that refuses the body closes the connection while it is still on its way.
        }
    }
}
