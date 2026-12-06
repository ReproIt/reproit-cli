#!/usr/bin/env bash
# Starts Postgres 17, MySQL 8.4, MongoDB 8, and Redis 7 in containers for the
# TypeScript tests (decision 238), and prints the four REPROIT_TEST_*_URL
# lines. Run it again to print the lines of the servers that run.
#
#   examples/test-databases.sh
#   BIND=127.0.0.1 HOST=10.0.2.2 examples/test-databases.sh
#
# BIND is the host address that the ports listen on (default 127.0.0.1).
# HOST is the address in the URLs (default BIND), for example the address
# that a VM uses to reach this host. Each port is a free port that the
# container engine picks. The password is for tests only. It is made once in
# WORK (default ~/agent-work/reproit-test-dbs).
set -euo pipefail

work="${WORK:-$HOME/agent-work/reproit-test-dbs}"
bind="${BIND:-127.0.0.1}"
host="${HOST:-$bind}"
engine="$(command -v podman || command -v docker)"
mkdir -p "$work"
[ -s "$work/password" ] || od -An -tx1 -N12 /dev/urandom | tr -d ' \n' >"$work/password"
pw="$(cat "$work/password")"

# start NAME PORT [RUN ARGUMENTS] IMAGE [SERVER ARGUMENTS]: starts the
# container once and prints the host port of PORT.
start() {
  local name="reproit-test-$1" port="$2"
  shift 2
  if ! "$engine" container inspect "$name" >/dev/null 2>&1; then
    "$engine" run -d --name "$name" --restart unless-stopped -p "$bind::$port" "$@" >/dev/null
  fi
  "$engine" start "$name" >/dev/null
  "$engine" port "$name" "$port/tcp" | head -n 1 | sed 's/.*://'
}

pg=$(start postgres 5432 -e POSTGRES_USER=reproit -e "POSTGRES_PASSWORD=$pw" postgres:17-alpine)
# mysql2 sends a caching_sha2_password password over plain TCP only with an
# RSA key, so root uses mysql_native_password.
my=$(start mysql 3306 -e "MYSQL_ROOT_PASSWORD=$pw" mysql:8.4 --mysql-native-password=ON \
  --authentication-policy=mysql_native_password)
mongo=$(start mongodb 27017 -e MONGO_INITDB_ROOT_USERNAME=reproit \
  -e "MONGO_INITDB_ROOT_PASSWORD=$pw" mongo:8)
redis=$(start redis 6379 redis:7-alpine redis-server --requirepass "$pw")

echo "REPROIT_TEST_POSTGRES_URL=postgres://reproit:$pw@$host:$pg/postgres"
echo "REPROIT_TEST_MYSQL_URL=mysql://root:$pw@$host:$my/"
echo "REPROIT_TEST_MONGODB_URL=mongodb://reproit:$pw@$host:$mongo/?authSource=admin"
echo "REPROIT_TEST_REDIS_URL=redis://:$pw@$host:$redis"
