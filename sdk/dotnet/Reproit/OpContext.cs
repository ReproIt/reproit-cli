using System.Security.Cryptography;

namespace ReproitSdk;

// One kind of tick: record keeps the values, replay serves them in order.
internal sealed class Lane<T>(T[]? input)
{
    // The engine refuses a capture over 100000 ticks. One more is kept so it sees the overflow.
    private const int MaxTicks = 100_001;
    private readonly List<T> _recorded = [];
    private int _served;

    public IReadOnlyList<T> Recorded => _recorded;

    public T Next(Func<T> real, Func<T> exhausted)
    {
        if (input is not null) return _served < input.Length ? input[_served++] : exhausted();
        var value = real();
        if (_recorded.Count < MaxTicks) _recorded.Add(value);
        return value;
    }
}

// The operation of one inbound request or job. Record mode passes no ticks, replay passes the recorded ones.
internal sealed class OpContext
{
    private static readonly AsyncLocal<OpContext?> Local = new();
    private readonly object _lock = new();
    private readonly Lane<double> _clock, _rand;
    private readonly Lane<string> _uuid;
    private readonly Lane<Slot> _auth;
    private readonly SortedDictionary<string, string?> _env = new(StringComparer.Ordinal);
    private readonly Dictionary<string, string?>? _inEnv;
    private readonly Dictionary<string, List<Slot>> _values = new(StringComparer.Ordinal);
    private readonly JsonObject? _inValues;
    private int _valueCount;
    private Random? _prng;
    private double _lastClock = double.NaN;
    private string? _reason;

    public OpContext(string op, JsonObject? ticks, string trace)
    {
        (Op, Trace) = (op, trace);
        _clock = new(Read(ticks, "clock", n => (double)n!));
        _rand = new(Read(ticks, "rand", n => (double)n!));
        _uuid = new(Read(ticks, "uuid", n => (string)n!));
        _auth = new(Read(ticks, "auth", n => new Slot { Json = n }));
        _inValues = ticks?["values"] as JsonObject;
        _inEnv = ticks is null ? null : (ticks["env"] as JsonObject)?.ToDictionary(p => p.Key, p => (string?)p.Value) ?? [];
    }

    public static OpContext? Current { get => Local.Value; set => Local.Value = value; }

    // One recorded claim or value. A task takes its place in the read order now and sets the JSON when it completes.
    internal sealed class Slot
    {
        private volatile JsonNode? _json;
        public JsonNode? Json { get => _json; set => _json = value; }
    }

    public bool Replaying => _inEnv is not null;
    public string Op { get; }
    public string Trace { get; }
    // The start and the end of an op go on the same connection. Null only in a test without an engine.
    public Link? Link { get; init; }
    public bool CaptureResponse { get; init; }
    public string? Reason => Volatile.Read(ref _reason);

    // The first reason wins. A long reason is cut to 1000 UTF-16 units, and never inside a surrogate pair.
    public void MarkReason(string? reason)
    {
        // An assert never throws, also when an app without nullable checks passes null.
        reason ??= "";
        var end = reason.Length <= 1000 ? reason.Length : char.IsHighSurrogate(reason[999]) ? 999 : 1000;
        Interlocked.CompareExchange(ref _reason, reason[..end], null);
    }

    // An op or trace ID is 1 to 64 characters of [A-Za-z0-9_-].
    public static bool ValidId(string? id) =>
        id is { Length: >= 1 and <= 64 } && id.All(c => char.IsAsciiLetterOrDigit(c) || c is '_' or '-');

    // Lowercase hex from the OS random source: 8 bytes for an op ID, 16 for a trace ID.
    public static string NewId(int bytes) => Convert.ToHexString(RandomNumberGenerator.GetBytes(bytes)).ToLowerInvariant();

    // Seeded from the op ID, so replay past the recorded ticks gives the same values every run.
    private Random Prng => _prng ??= new Random(BitConverter.ToInt32(SHA256.HashData(Encoding.UTF8.GetBytes(Op))));

    public double Clock()
    {
        lock (_lock)
        {
            static double Real() => (DateTimeOffset.UtcNow.UtcTicks - DateTimeOffset.UnixEpoch.UtcTicks) / 10000.0;
            return _lastClock = _clock.Next(Real, () => double.IsNaN(_lastClock) ? Real() : _lastClock);
        }
    }

    public double Rand()
    {
        lock (_lock) return _rand.Next(Random.Shared.NextDouble, Prng.NextDouble);
    }

    public Guid Uuid()
    {
        lock (_lock) return Guid.Parse(_uuid.Next(() => Guid.NewGuid().ToString(), FromPrng));
    }

    // Record adds an empty place. Replay serves the next claims, null when that check failed or the list is spent.
    public Slot NextAuth()
    {
        lock (_lock) return _auth.Next(() => new Slot(), () => new Slot());
    }

    // Replay shifts the next recorded value of a name. False means the list is spent or the name is unknown.
    public bool TryTakeValue(string name, out JsonNode? value)
    {
        lock (_lock)
        {
            value = null;
            if (_inValues?[name] is not JsonArray { Count: > 0 } list) return false;
            value = list[0];
            list.RemoveAt(0);
            return true;
        }
    }

    // Same cap as a Lane: one entry over the engine limit is kept so the engine sees the overflow.
    public Slot AddValue(string name)
    {
        var slot = new Slot();
        lock (_lock)
        {
            if (_valueCount >= 100_001) return slot;
            _valueCount++;
            if (!_values.TryGetValue(name, out var list)) _values[name] = list = [];
            list.Add(slot);
            return slot;
        }
    }

    public string? Env(string name)
    {
        lock (_lock)
        {
            if (_inEnv is not null && _inEnv.TryGetValue(name, out var recorded)) return recorded;
            var real = Environment.GetEnvironmentVariable(name);
            if (_inEnv is null && _env.Count <= 100_000) _env[name] = real;
            return real;
        }
    }

    // The ticks for the end frame. Replay sends none.
    public JsonObject TicksJson()
    {
        lock (_lock)
        {
            if (_inEnv is not null) return [];
            var ticks = new JsonObject
            {
                ["clock"] = Array(_clock.Recorded),
                ["rand"] = Array(_rand.Recorded),
                ["uuid"] = Array(_uuid.Recorded),
                ["env"] = new JsonObject(_env.Select(p => KeyValuePair.Create(p.Key, (JsonNode?)p.Value))),
            };
            if (_auth.Recorded.Count > 0) ticks["auth"] = Slots(_auth.Recorded);
            if (_values.Count > 0)
                ticks["values"] = new JsonObject(_values.Select(p => KeyValuePair.Create(p.Key, (JsonNode?)Slots(p.Value))));
            return ticks;
        }
    }

    private static JsonArray Slots(IEnumerable<Slot> slots) => new([.. slots.Select(s => s.Json)]);

    private static JsonArray Array<T>(IEnumerable<T> values) => new([.. values.Select(v => JsonValue.Create(v))]);

    private static T[]? Read<T>(JsonObject? ticks, string name, Func<JsonNode?, T> convert) =>
        ticks is null ? null : ticks[name] is JsonArray list ? [.. list.Select(convert)] : [];

    private string FromPrng()
    {
        var bytes = new byte[16];
        Prng.NextBytes(bytes);
        bytes[6] = (byte)((bytes[6] & 0x0F) | 0x40);
        bytes[8] = (byte)((bytes[8] & 0x3F) | 0x80);
        var hex = Convert.ToHexString(bytes).ToLowerInvariant();
        return $"{hex[..8]}-{hex[8..12]}-{hex[12..16]}-{hex[16..20]}-{hex[20..]}";
    }
}
