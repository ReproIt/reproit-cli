using System.Collections.Concurrent;
using System.Runtime.CompilerServices;

namespace ReproitSdk.Tests;

public interface IStore
{
    string Name { get; }
    Task<string> GetAsync(string key);
    IStoreBatch CreateBatch();
}

public interface IStoreBatch
{
    void Execute(string key);
}

// A connection to a server that keeps the tag of each connection, as the proxy does.
internal sealed class FakeStore(FakeStore.Server server, string name) : IStore
{
    internal sealed class Server
    {
        public ConcurrentQueue<(string Key, string? Tag, string Connection)> Calls { get; } = [];
        public ConcurrentQueue<FakeStore> Opened { get; } = [];
        public bool IsProxy { get; init; } = true;
        public int Closed;
        public int OpenMs { get; init; }
        public int HoldReplyMs { get; init; }
        public string? TagOf(string key) => Calls.Single(c => c.Key == key).Tag;
        public string ConnectionOf(string key) => Calls.Single(c => c.Key == key).Connection;
    }

    private sealed class Batch(FakeStore store) : IStoreBatch
    {
        public void Execute(string key) => store.Log(key);
    }

    private string? _tag;
    // The server sees a new connection with the same client name.
    public void Reconnect() => _tag = null;
    public string Name => name;
    public IStoreBatch CreateBatch() => new Batch(this);
    private void Log(string key) => server.Calls.Enqueue((key, _tag, name));

    public async Task<string> GetAsync(string key)
    {
        Log(key);
        await Task.Delay(5);
        return key;
    }

    public static async Task<IStore> OpenAsync(Server server, string client)
    {
        Assert.Equal("reproit-lease", client);
        await Task.Delay(server.OpenMs);
        var store = new FakeStore(server, $"own-{server.Opened.Count}-{Guid.NewGuid()}");
        server.Opened.Enqueue(store);
        return store;
    }

    // As a connection does: the command is on its way when the task returns, and the reply comes later.
    public static Task HoldAsync(Server server, IStore store, string command, string op)
    {
        Assert.Equal("REPROIT.HOLD", command);
        if (server.IsProxy) ((FakeStore)store)._tag = op;
        return ReplyAsync(server);
    }

    private static async Task ReplyAsync(Server server)
    {
        await Task.Delay(server.HoldReplyMs);
        if (!server.IsProxy) throw new InvalidOperationException("ERR unknown command");
    }
}

public sealed class LeaseTests
{
    private const int Overlapping = 10;
    private readonly FakeStore.Server _server = new();

    private static ServiceProvider Services(FakeStore.Server server, IStore shared, int limit = 32) =>
        Register(new ServiceCollection(), server, shared, limit).BuildServiceProvider();

    private static IServiceCollection Register(IServiceCollection services, FakeStore.Server server, IStore shared, int limit = 32) =>
        services.AddReproitLease(_ => shared, client => FakeStore.OpenAsync(server, client),
            (store, command, op) => FakeStore.HoldAsync(server, store, command, op),
            _ => { Interlocked.Increment(ref server.Closed); return Task.CompletedTask; }, limit);

    private static void Recording(string mode = "record") => Control.Instance = new Control("127.0.0.1:1", mode);

    // Runs `body` as the op `op`, with the store that a scope of that op gets.
    private static async Task InOp(IServiceProvider services, string op, Func<IStore, Task> body)
    {
        OpContext.Current = new OpContext(op, null, "trace");
        await using var scope = services.CreateAsyncScope();
        await body(scope.ServiceProvider.GetRequiredService<IStore>());
    }

    [Fact]
    public async Task Overlapping_requests_each_have_a_connection_with_their_own_tag()
    {
        var shared = new FakeStore(_server, "shared");
        using var barrier = new SemaphoreSlim(0);
        var arrived = 0;
        await using var h = await Harness.StartAsync(new FakeEngine(), app => app.MapGet("/{n}", async (string n, IStore store) =>
        {
            await store.GetAsync($"{Reproit.CurrentOp}:first");
            if (Interlocked.Increment(ref arrived) % Overlapping == 0) barrier.Release(Overlapping);
            await barrier.WaitAsync();
            await Task.WhenAll(Enumerable.Range(0, 5).Select(i => store.GetAsync($"{Reproit.CurrentOp}:{i}")));
            store.CreateBatch().Execute($"{Reproit.CurrentOp}:batch");
            return n;
        }), services => Register(services, _server, shared));
        for (var round = 0; round < 3; round++)
            await Task.WhenAll(Enumerable.Range(0, Overlapping).Select(i => h.SendAsync($"/{i}", op: $"op-{round}-{i}")));
        Assert.Equal(3 * Overlapping * 7, _server.Calls.Count);
        Assert.All(_server.Calls, call => Assert.StartsWith($"{call.Tag}:", call.Key, StringComparison.Ordinal));
    }

    [Fact]
    public async Task A_call_after_the_end_of_its_op_never_has_the_tag_of_the_next_op()
    {
        Recording();
        await using var services = Services(_server, new FakeStore(_server, "shared"));
        using var ended = new SemaphoreSlim(0);
        var late = Task.CompletedTask;
        await InOp(services, "a", async store =>
        {
            await store.GetAsync("a");
            late = Task.Run(async () =>
            {
                await ended.WaitAsync();
                await store.GetAsync("late");
            });
        });
        await InOp(services, "b", async store =>
        {
            await store.GetAsync("b");
            ended.Release();
            await late;
        });
        Assert.Equal(("a", "b"), (_server.TagOf("a"), _server.TagOf("b")));
        Assert.Equal(_server.ConnectionOf("a"), _server.ConnectionOf("b"));
        Assert.Null(_server.TagOf("late"));
        Assert.StartsWith("own-", _server.ConnectionOf("late"), StringComparison.Ordinal);
    }

    [Fact]
    public async Task A_batch_that_outlives_its_op_keeps_the_connection_and_the_old_tag()
    {
        Recording();
        await using var services = Services(_server, new FakeStore(_server, "shared"));
        IStoreBatch? batch = null;
        await InOp(services, "a", store => { batch = store.CreateBatch(); return Task.CompletedTask; });
        await InOp(services, "b", store => store.GetAsync("b"));
        // Longer than a connection rests after its last batch is gone.
        await Task.Delay(1200);
        await InOp(services, "c", async store =>
        {
            await store.GetAsync("c");
            batch!.Execute("late");
        });
        Assert.Equal(("a", "b", "c"), (_server.TagOf("late"), _server.TagOf("b"), _server.TagOf("c")));
    }

    [Fact]
    public async Task A_connection_is_free_again_when_nothing_holds_its_batch()
    {
        Recording();
        await using var services = Services(_server, new FakeStore(_server, "shared"), limit: 1);
        await InOp(services, "a", store => { Drop(store); return Task.CompletedTask; });
        for (var i = 0; i < 200; i++)
        {
            GC.Collect();
            await InOp(services, $"op-{i}", store => store.GetAsync($"{i}"));
            if (_server.ConnectionOf($"{i}") == _server.ConnectionOf("dropped")) return;
            Assert.Equal("shared", _server.ConnectionOf($"{i}"));
            await Task.Delay(50);
        }
        Assert.Fail("no later op got the connection");
    }

    [MethodImpl(MethodImplOptions.NoInlining)]
    private static void Drop(IStore store) => store.CreateBatch().Execute("dropped");

    [Fact]
    public async Task A_scope_that_serves_a_second_op_does_not_give_it_the_tag_of_the_first()
    {
        Recording();
        await using var services = Services(_server, new FakeStore(_server, "shared"));
        await InOp(services, "a", async store =>
        {
            await store.GetAsync("a");
            OpContext.Current = new OpContext("b", null, "trace");
            await store.GetAsync("b");
        });
        Assert.Equal(("a", null), (_server.TagOf("a"), _server.TagOf("b")));
        Assert.Equal("shared", _server.ConnectionOf("b"));
    }

    [Fact]
    public async Task Above_the_limit_an_op_uses_the_shared_connection_without_a_tag()
    {
        Recording();
        await using var services = Services(_server, new FakeStore(_server, "shared"), limit: 1);
        await InOp(services, "a", _ => InOp(services, "b", async store =>
        {
            await store.GetAsync("b");
            store.CreateBatch().Execute("batch");
        }));
        Assert.Equal((null, "shared"), (_server.TagOf("b"), _server.ConnectionOf("b")));
        // The batch can run after the op, and on the shared connection it could then count for a later op.
        Assert.StartsWith("own-", _server.ConnectionOf("batch"), StringComparison.Ordinal);
        Assert.Null(_server.TagOf("batch"));
    }

    [Fact]
    public async Task The_app_gets_its_own_connection_when_nothing_records()
    {
        var shared = new FakeStore(_server, "shared");
        await using var services = Services(_server, shared);
        Control.Instance = new Control(null, null);
        await InOp(services, "a", store => { Assert.Same(shared, store); return Task.CompletedTask; });
        Recording("replay");
        await InOp(services, "a", store => { Assert.Same(shared, store); return Task.CompletedTask; });
        Recording();
        OpContext.Current = null;
        using (var scope = services.CreateScope()) Assert.Same(shared, scope.ServiceProvider.GetRequiredService<IStore>());
        Assert.Empty(_server.Opened);
        await InOp(services, "a", store => { Assert.Equal("shared", store.Name); return Task.CompletedTask; });
        Assert.Throws<ArgumentException>(() => new ServiceCollection().AddReproitLease<Stream>(_ => Stream.Null,
            _ => Task.FromResult(Stream.Null), (_, _, _) => Task.CompletedTask, _ => Task.CompletedTask));
    }

    [Fact]
    public async Task A_server_that_refuses_the_tag_costs_one_connection_and_the_app_works_on()
    {
        Recording();
        var (server, shared) = (new FakeStore.Server { IsProxy = false }, new FakeStore(_server, "shared"));
        await using var services = Services(server, shared);
        // The op does not wait for the reply, so the first one already has a connection of its own.
        await InOp(services, "a", store => store.GetAsync("a"));
        for (var i = 0; i < 100 && server.Closed == 0; i++) await Task.Delay(20);
        Assert.Equal(1, server.Closed);
        for (var i = 0; i < 3; i++)
            await InOp(services, $"op-{i}", store => { Assert.Same(shared, store); return Task.CompletedTask; });
    }
}
