"""Django's PostgreSQL backend with the Repro It psycopg 3 classes under it.

It reuses `PgConnection`, `PgCursor`, and `PgServerCursor`, so tagging has one implementation.
Outside an operation `tag_sql` returns the SQL unchanged. With `OPTIONS["pool"]`, psycopg_pool makes
plain connections, so BEGIN, COMMIT, and ROLLBACK have no tag. The cursors still tag each query, and
the proxy gives an untagged COMMIT to the op of the query before it. psycopg2 is not supported.
"""

from __future__ import annotations

from typing import Any

import psycopg
from django.core.exceptions import ImproperlyConfigured
from django.db.backends.postgresql import base as django_pg
from django.db.backends.postgresql.base import DatabaseWrapper as PostgresWrapper

from reproit._psycopg import PgConnection, PgCursor, PgServerCursor

if not django_pg.is_psycopg3:
    raise ImproperlyConfigured(
        "reproit.django_db.postgresql needs psycopg 3. psycopg2 is not tagged."
    )


class _Cursor(PgCursor, django_pg.Cursor):  # type: ignore[misc]
    pass


class _ServerBindingCursor(PgCursor, django_pg.ServerBindingCursor):  # type: ignore[misc]
    pass


class _ServerSideCursor(PgServerCursor, django_pg.ServerSideCursor):  # type: ignore[misc]
    """Django builds this one directly, so `PgConnection.server_cursor_factory` never sees it."""


class _Driver:
    """The `psycopg` module, except that `connect` makes a `PgConnection`."""

    connect = staticmethod(PgConnection.connect)

    def __getattr__(self, name: str) -> Any:
        return getattr(psycopg, name)


class DatabaseWrapper(PostgresWrapper):  # type: ignore[misc]
    Database = _Driver()

    def get_connection_params(self) -> dict[str, Any]:
        params: dict[str, Any] = super().get_connection_params()
        if params["cursor_factory"] is django_pg.ServerBindingCursor:
            params["cursor_factory"] = _ServerBindingCursor
        elif params["cursor_factory"] is django_pg.Cursor:
            params["cursor_factory"] = _Cursor
        return params

    def create_cursor(self, name: str | None = None) -> Any:
        if not name or self.settings_dict["OPTIONS"].get("server_side_binding") is True:
            return super().create_cursor(name)
        # Django builds this named cursor itself, so it needs the tagging subclass. The
        # timezone step repeats Django's, because the parent cannot take another class.
        cursor = _ServerSideCursor(
            self.connection, name=name, scrollable=False, withhold=self.connection.autocommit
        )
        loader = self.connection.adapters.get_loader(
            django_pg.TIMESTAMPTZ_OID, django_pg.Format.TEXT
        )
        if self.timezone != loader.timezone:
            django_pg.register_tzloader(self.timezone, cursor)
        return cursor
