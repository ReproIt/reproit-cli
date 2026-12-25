using System.Collections;
using System.Reflection;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace ReproitSdk;

// Copies values of the app to JSON. A copy never throws, waits, or uses up a value that can be read only once.
internal static class HostJson
{
    private static readonly JsonSerializerOptions Options = new() { Converters = { new RefuseLive() } };

    // The JSON text of a value, or null when it has none.
    public static string? Text<T>(T value) => Text(value, typeof(T));

    // The JSON of a value, or null when it has none or when the engine could not read it.
    public static JsonNode? Node(object? value, Type type)
    {
        try
        {
            return Text(value, type) is { } text && IsStrict(text) ? JsonNode.Parse(text) : null;
        }
        catch (Exception)
        {
            // A custom converter can write JSON that is over the depth limit or has half a surrogate pair.
            return null;
        }
    }

    // A type that never has a copy: an awaitable, or a sequence that runs code or a query when it is read.
    public static bool IsLive(Type type) =>
        IsAsync(type) || (typeof(IEnumerable).IsAssignableFrom(type) && type != typeof(string) && !IsCollection(type));

    private static string? Text(object? value, Type type)
    {
        try
        {
            return value is not null && IsLive(value.GetType()) ? null : JsonSerializer.Serialize(value, type, Options);
        }
        catch (Exception)
        {
            // A getter or a converter of the app can throw any type.
            return null;
        }
    }

    private static bool IsCollection(Type type) =>
        typeof(ICollection).IsAssignableFrom(type) || type.GetInterfaces().Append(type).Any(i => i.IsGenericType
            && (i.GetGenericTypeDefinition() == typeof(ICollection<>) || i.GetGenericTypeDefinition() == typeof(IReadOnlyCollection<>)));

    private static bool IsAsync(Type type) =>
        type.GetMethod("GetAwaiter", BindingFlags.Public | BindingFlags.Instance, Type.EmptyTypes) is not null
        || type.GetInterfaces().Append(type).Any(i => i.IsGenericType && i.GetGenericTypeDefinition() == typeof(IAsyncEnumerable<>));

    // The engine reads a number as a double and refuses one that is out of range, such as 1e999.
    private static bool IsStrict(string text)
    {
        var reader = new Utf8JsonReader(Encoding.UTF8.GetBytes(text));
        while (reader.Read())
        {
            if (reader.TokenType == JsonTokenType.Number && !double.IsFinite(reader.GetDouble())) return false;
            // GetString throws on an escaped half of a surrogate pair.
            if (reader.TokenType is JsonTokenType.String or JsonTokenType.PropertyName && reader.ValueIsEscaped) _ = reader.GetString();
        }
        return true;
    }

    // The serializer reads each getter, and Task.Result blocks. So a task inside a value refuses the whole value.
    private sealed class RefuseLive : JsonConverterFactory
    {
        public override bool CanConvert(Type typeToConvert) => IsAsync(typeToConvert);

        public override JsonConverter CreateConverter(Type typeToConvert, JsonSerializerOptions options) =>
            (JsonConverter)Activator.CreateInstance(typeof(Refuse<>).MakeGenericType(typeToConvert))!;
    }

    private sealed class Refuse<T> : JsonConverter<T>
    {
        public override T Read(ref Utf8JsonReader reader, Type typeToConvert, JsonSerializerOptions options) => throw new NotSupportedException();
        public override void Write(Utf8JsonWriter writer, T value, JsonSerializerOptions options) => throw new NotSupportedException();
    }
}

// A hook whose delegate returns Task<U>: record keeps the result once the task has one, and replay serves a settled task.
internal abstract class TaskResult
{
    // Null when T is not exactly Task<U>.
    public static TaskResult? For(Type type) =>
        type.IsGenericType && type.GetGenericTypeDefinition() == typeof(Task<>)
            ? (TaskResult)Activator.CreateInstance(typeof(TaskResult<>).MakeGenericType(type.GetGenericArguments()))!
            : null;

    public abstract void Record(object task, OpContext.Slot slot);
    public abstract object? Completed(JsonNode? recorded);
    public abstract object Failed(Exception error);
}

internal sealed class TaskResult<T> : TaskResult
{
    // This continuation is the first one of the task and runs inline, so the copy is made before the app reads
    // the result. It does not touch the exception of a failed task, which stays unobserved for the app.
    public override void Record(object task, OpContext.Slot slot) => ((Task<T>)task).ContinueWith(
        t => { if (t.IsCompletedSuccessfully) slot.Json = HostJson.Node(t.Result, typeof(T)); },
        CancellationToken.None, TaskContinuationOptions.ExecuteSynchronously, TaskScheduler.Default);

    // Null when the recorded value does not fit.
    public override object? Completed(JsonNode? recorded) => Reproit.Fits<T>(recorded, out var value) ? Task.FromResult(value) : null;

    public override object Failed(Exception error) => Task.FromException<T>(error);
}
