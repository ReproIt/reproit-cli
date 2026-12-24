#!/usr/bin/env bash
# Start or stop a throwaway Postgres (SCRAM password auth) and Redis for end-to-end tests.
#   scripts/e2e-services.sh start DIR   prints DATABASE_URL=... and REDIS_URL=... lines
#   scripts/e2e-services.sh stop DIR
# DIR must be an empty or missing directory that the test owns.
set -euo pipefail

cmd="${1:?usage: e2e-services.sh start|stop DIR}"
dir="${2:?usage: e2e-services.sh start|stop DIR}"

# A port below the ranges that the OS hands out, so no connection or `listen(0)` of a parallel test
# takes it before the server binds it. The Node.js tests own 10000 and up.
free_port() {
  python3 - <<'PY'
import random, socket
for port in random.sample(range(2000, 10000), 200):
    with socket.socket() as sock:
        try:
            sock.bind(("127.0.0.1", port))
        except OSError:
            continue
    print(port)
    break
else:
    raise SystemExit("no free port from 2000 to 9999")
PY
}

case "$cmd" in
start)
  mkdir -p "$dir"
  printf 'secret\n' >"$dir/pwfile"
  initdb -D "$dir/pg" -U app --auth=scram-sha-256 --pwfile="$dir/pwfile" >"$dir/initdb.log" 2>&1
  pg_port="$(free_port)"
  pg_ctl -D "$dir/pg" -l "$dir/pg.log" -w \
    -o "-p $pg_port -k $dir -c listen_addresses=127.0.0.1" start >/dev/null
  PGPASSWORD=secret createdb -h 127.0.0.1 -p "$pg_port" -U app shop
  redis_port="$(free_port)"
  redis-server --port "$redis_port" --bind 127.0.0.1 --save '' --appendonly no \
    --daemonize yes --pidfile "$dir/redis.pid" --logfile "$dir/redis.log"
  for _ in $(seq 1 50); do
    redis-cli -p "$redis_port" ping >/dev/null 2>&1 && break
    sleep 0.1
  done
  echo "DATABASE_URL=postgres://app:secret@127.0.0.1:$pg_port/shop"
  echo "REDIS_URL=redis://127.0.0.1:$redis_port"
  ;;
stop)
  if [ -d "$dir/pg" ]; then pg_ctl -D "$dir/pg" -m immediate stop >/dev/null 2>&1 || true; fi
  if [ -f "$dir/redis.pid" ]; then kill "$(cat "$dir/redis.pid")" 2>/dev/null || true; fi
  ;;
*)
  echo "usage: e2e-services.sh start|stop DIR" >&2
  exit 2
  ;;
esac
