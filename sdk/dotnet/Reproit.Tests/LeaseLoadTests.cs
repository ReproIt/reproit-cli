using System.Diagnostics;

namespace ReproitSdk.Tests;

// Many ops at once. Each one must have a connection of its own without a wait on a thread for each op.
public sealed class LeaseLoadTests
{
    private readonly FakeStore.Server _shared = new();

    private static ServiceProvider Services(FakeStore.Server server, IStore shared, int limit = 256)
    {
        Control.Instance = new Control("127.0.0.1:1", "record");
        return new ServiceCollection().AddReproitLease(_ => shared, client => FakeStore.OpenAsync(server, client),
            (store, command, op) => FakeStore.HoldAsync(server, store, command, op),
            _ => { Interlocked.Increment(ref server.Closed); return Task.CompletedTask; }, limit).BuildServiceProvider();
    }

    // Runs `ops` ops that all hold their store at the same time, and returns how long that took.
    private static async Task<TimeSpan> OverlapAsync(IServiceProvider services, int ops, string round)
    {
        var (arrived, all) = (0, new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously));
        var clock = Stopwatch.StartNew();
        await Task.WhenAll(Enumerable.Range(0, ops).Select(i => Task.Run(async () =>
        {
            OpContext.Current = new OpContext($"{round}-{i}", null, "trace");
            await using var scope = services.CreateAsyncScope();
            var store = scope.ServiceProvider.GetRequiredService<IStore>();
            await store.GetAsync($"{round}-{i}:first");
            if (Interlocked.Increment(ref arrived) == ops) all.SetResult();
            await all.Task;
            await store.GetAsync($"{round}-{i}:last");
        }))).WaitAsync(TimeSpan.FromSeconds(60));
        return clock.Elapsed;
    }

    // Each call of the round has the tag of its own op, on a connection that is not the shared one.
    private static void AssertOwnTags(FakeStore.Server server, string round, int ops)
    {
        var calls = server.Calls.Where(c => c.Key.StartsWith(round, StringComparison.Ordinal)).ToList();
        Assert.Equal(ops * 2, calls.Count);
        Assert.All(calls, call => Assert.StartsWith($"{call.Tag}:", call.Key, StringComparison.Ordinal));
        Assert.All(calls, call => Assert.StartsWith("own-", call.Connection, StringComparison.Ordinal));
    }

    [Theory]
    [InlineData(64)]
    [InlineData(200)]
    public async Task Overlapping_ops_never_share_and_block_no_thread_once_connections_are_open(int ops)
    {
        // A hold reply that takes long shows each op that waits for it. The opens take so long that the ops past the
        // block limit have all given up before the first connection arrives, and then the blocked ones go on.
        var server = new FakeStore.Server { OpenMs = 300, HoldReplyMs = 500 };
        await using var services = Services(server, new FakeStore(_shared, "shared"));
        ThreadPool.GetMinThreads(out var workers, out var io);
        Assert.True(ThreadPool.SetMinThreads(2, io));
        try
        {
            // Cold: only so many ops block while their connections open, and the others do not wait at all.
            var cold = await OverlapAsync(services, ops, "cold");
            Assert.True(cold < TimeSpan.FromSeconds(10), $"cold {cold}");
            Assert.All(server.Calls, call => Assert.StartsWith($"{call.Tag}:", call.Key, StringComparison.Ordinal));
            // The pool grows to the size of the burst, so the next one finds a free connection for each of its ops.
            var pool = services.GetRequiredService<LeasePool<IStore>>();
            for (var i = 0; i < 500 && pool.ReadyCount < ops; i++) await Task.Delay(20);
            Assert.True(pool.ReadyCount >= ops, $"free {pool.ReadyCount} of {ops}");
            var shared = _shared.Calls.Count;
            var warm = await OverlapAsync(services, ops, "warm");
            // One hold reply that blocks a thread would already take 500 ms for each two ops.
            Assert.True(warm < TimeSpan.FromSeconds(3), $"warm {warm}");
            AssertOwnTags(server, "warm", ops);
            Assert.Equal(shared, _shared.Calls.Count);
        }
        finally
        {
            ThreadPool.SetMinThreads(workers, io);
        }
    }

    [Fact]
    public async Task The_limit_bounds_the_connections_and_each_further_op_uses_the_shared_one()
    {
        var server = new FakeStore.Server { OpenMs = 10 };
        await using var services = Services(server, new FakeStore(_shared, "shared"), limit: 8);
        await OverlapAsync(services, 12, "a");
        // The untagged connection is not one of the 8.
        Assert.Equal(9, server.Opened.Count);
        Assert.Equal(16, server.Calls.Count);
        Assert.Equal(8, _shared.Calls.Count);
        Assert.All(server.Calls, call => Assert.StartsWith($"{call.Tag}:", call.Key, StringComparison.Ordinal));
        await services.DisposeAsync();
        for (var i = 0; i < 100 && server.Closed < 9; i++) await Task.Delay(20);
        Assert.Equal(9, server.Closed);
    }

    // A connection that reconnects sends the client name again and no tag, until the next hold.
    [Fact]
    public async Task A_connection_that_lost_its_tag_gets_the_one_of_the_next_op()
    {
        var server = new FakeStore.Server();
        await using var services = Services(server, new FakeStore(_shared, "shared"), limit: 1);
        OpContext.Current = new OpContext("a", null, "trace");
        await using (var scope = services.CreateAsyncScope())
        {
            var store = scope.ServiceProvider.GetRequiredService<IStore>();
            await store.GetAsync("a:1");
            server.Opened.ToList().ForEach(c => c.Reconnect());
            await store.GetAsync("a:2");
        }
        OpContext.Current = new OpContext("b", null, "trace");
        await using (var scope = services.CreateAsyncScope())
            await scope.ServiceProvider.GetRequiredService<IStore>().GetAsync("b:1");
        Assert.Equal(("a", null, "b"), (server.TagOf("a:1"), server.TagOf("a:2"), server.TagOf("b:1")));
        Assert.Equal(server.ConnectionOf("a:1"), server.ConnectionOf("b:1"));
    }

    [Fact]
    public async Task A_hold_that_fails_retires_its_connection_when_the_op_releases_it()
    {
        var server = new FakeStore.Server { IsProxy = false };
        await using var services = Services(server, new FakeStore(_shared, "shared"));
        OpContext.Current = new OpContext("a", null, "trace");
        await using (var scope = services.CreateAsyncScope())
        {
            var store = scope.ServiceProvider.GetRequiredService<IStore>();
            await Task.Delay(100);
            // The op still has it, so it stays open.
            Assert.Equal(0, server.Closed);
            await store.GetAsync("a");
        }
        for (var i = 0; i < 100 && server.Closed == 0; i++) await Task.Delay(20);
        Assert.Equal(1, server.Closed);
    }

    // The wait of an op can end before the pool has had a thread for any open. The server is fine then.
    [Fact]
    public async Task Opens_that_start_late_do_not_stop_the_recording()
    {
        var server = new FakeStore.Server();
        await using var services = Services(server, new FakeStore(_shared, "shared"));
        Control.Instance = TestControl.New("127.0.0.1:1", "record");
        // Work that the pool does not know to block, so the opens queue behind it for longer than an op waits.
        var busy = (int)Math.Max(ThreadPool.ThreadCount, Environment.ProcessorCount) * TestControl.BudgetMs / 50 * 3;
        for (var i = 0; i < busy; i++) ThreadPool.QueueUserWorkItem(_ => Thread.Sleep(50));
        // Not a pool thread, so the wait of this op does not depend on the queue.
        var first = new Thread(() =>
        {
            OpContext.Current = new OpContext("a", null, "trace");
            using var scope = services.CreateScope();
            scope.ServiceProvider.GetRequiredService<IStore>();
        });
        first.Start();
        first.Join();
        Assert.Empty(server.Opened);
        var pool = services.GetRequiredService<LeasePool<IStore>>();
        for (var i = 0; i < 1000 && pool.ReadyCount == 0; i++) await Task.Delay(20);
        OpContext.Current = new OpContext("b", null, "trace");
        await using (var scope = services.CreateAsyncScope())
            await scope.ServiceProvider.GetRequiredService<IStore>().GetAsync("b");
        Assert.Equal("b", server.TagOf("b"));
    }

    [Fact]
    public async Task A_server_that_opens_no_connection_costs_one_wait()
    {
        Control.Instance = TestControl.New("127.0.0.1:1", "record");
        var shared = new FakeStore(_shared, "shared");
        await using var services = new ServiceCollection().AddReproitLease<IStore>(_ => shared,
            _ => new TaskCompletionSource<IStore>().Task, (_, _, _) => Task.CompletedTask, _ => Task.CompletedTask)
            .BuildServiceProvider();
        for (var i = 0; i < 3; i++)
        {
            OpContext.Current = new OpContext($"op-{i}", null, "trace");
            var clock = Stopwatch.StartNew();
            using var scope = services.CreateScope();
            Assert.Same(shared, scope.ServiceProvider.GetRequiredService<IStore>());
            Assert.InRange(clock.ElapsedMilliseconds, i == 0 ? TestControl.BudgetMs - 50 : 0,
                i == 0 ? TestControl.BudgetMs * 3 : TestControl.BudgetMs - 51);
        }
    }
}
