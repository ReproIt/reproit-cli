namespace ReproitSdk;

// Stops the wait for an engine that accepts frames and does not answer. One timeout opens it for a fixed
// cooldown, in which requests and jobs run as if the engine were absent. Then one caller probes the engine.
internal sealed class Breaker(TimeSpan cooldown)
{
    public static readonly TimeSpan Cooldown = TimeSpan.FromSeconds(30);

    private readonly object _lock = new();
    private long _openUntilMs;
    private State _state;

    private enum State { Closed, Open, Probing }

    // True while a caller must not even prepare a frame. It takes no probe.
    public bool Blocks
    {
        get { lock (_lock) return _state == State.Probing || (_state == State.Open && Environment.TickCount64 < _openUntilMs); }
    }

    // Each caller that gets true must call Close or Trip, or no later caller can probe.
    public bool TryEnter(out bool probe)
    {
        lock (_lock)
        {
            probe = false;
            if (_state == State.Closed) return true;
            if (_state == State.Probing || Environment.TickCount64 < _openUntilMs) return false;
            _state = State.Probing;
            return probe = true;
        }
    }

    // The engine answered, or it is gone. A refused connection costs nothing, so it needs no cooldown.
    public void Close()
    {
        lock (_lock) _state = State.Closed;
    }

    public void Trip()
    {
        lock (_lock)
        {
            _state = State.Open;
            _openUntilMs = Environment.TickCount64 + (long)cooldown.TotalMilliseconds;
        }
    }
}
