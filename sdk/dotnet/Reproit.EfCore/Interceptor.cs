using System.Data.Common;
using Microsoft.EntityFrameworkCore.Diagnostics;

namespace ReproitSdk.EfCore;

/// <summary>Tags every EF Core command with the op ID: <c>options.AddInterceptors(new ReproitCommandInterceptor())</c>.</summary>
public sealed class ReproitCommandInterceptor : DbCommandInterceptor
{
    public override InterceptionResult<DbDataReader> ReaderExecuting(
        DbCommand command, CommandEventData eventData, InterceptionResult<DbDataReader> result) => Tag(command, result);

    public override InterceptionResult<int> NonQueryExecuting(
        DbCommand command, CommandEventData eventData, InterceptionResult<int> result) => Tag(command, result);

    public override InterceptionResult<object> ScalarExecuting(
        DbCommand command, CommandEventData eventData, InterceptionResult<object> result) => Tag(command, result);

    public override ValueTask<InterceptionResult<DbDataReader>> ReaderExecutingAsync(DbCommand command,
        CommandEventData eventData, InterceptionResult<DbDataReader> result, CancellationToken cancellationToken = default) =>
        ValueTask.FromResult(Tag(command, result));

    public override ValueTask<InterceptionResult<int>> NonQueryExecutingAsync(DbCommand command,
        CommandEventData eventData, InterceptionResult<int> result, CancellationToken cancellationToken = default) =>
        ValueTask.FromResult(Tag(command, result));

    public override ValueTask<InterceptionResult<object>> ScalarExecutingAsync(DbCommand command,
        CommandEventData eventData, InterceptionResult<object> result, CancellationToken cancellationToken = default) =>
        ValueTask.FromResult(Tag(command, result));

    private static T Tag<T>(DbCommand command, T result)
    {
        if (!command.CommandText.StartsWith("/*reproit:", StringComparison.Ordinal))
            command.CommandText = Reproit.TagSql(command.CommandText);
        return result;
    }
}
