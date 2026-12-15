#!/usr/bin/env bash
# Start or stop a throwaway Postgres (SCRAM password auth) and Redis for end-to-end tests.
#   scripts/e2e-services.sh start DIR   prints DATABASE_URL=... and REDIS_URL=... lines
#   scripts/e2e-services.sh stop DIR
# DIR must be an empty or missing directory that the test owns.
set -euo pipefail

cmd="${1:?usage: e2e-services.sh start|stop DIR}"
dir="${2:?usage: e2e-services.sh start|stop DIR}"

free_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'
}

case "$cmd" in
start)
  mkdir -p "$dir"
  pg_port="$(free_port)"
  redis_port="$(free_port)"
  printf 'secret\n' >"$dir/pwfile"
  initdb -D "$dir/pg" -U app --auth=scram-sha-256 --pwfile="$dir/pwfile" >"$dir/initdb.log" 2>&1
  pg_ctl -D "$dir/pg" -l "$dir/pg.log" -w \
    -o "-p $pg_port -k $dir -c listen_addresses=127.0.0.1" start >/dev/null
  PGPASSWORD=secret createdb -h 127.0.0.1 -p "$pg_port" -U app shop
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
