#!/usr/bin/env bash
# Starts Postgres 17, MySQL 8.4, MongoDB 8 (7 where 8 cannot start), a
# one-node MongoDB replica set of the same version, and Redis 7 in containers
# for the TypeScript tests (decisions 238 and 341), and prints the five
# REPROIT_TEST_*_URL lines. Run it again to print
# the lines of the servers that run.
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
engine="$(command -v docker || command -v podman)"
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

pg=$(start postgres 5432 -e POSTGRES_USER=reproit -e "POSTGRES_PASSWORD=$pw" docker.io/library/postgres:17-alpine)
# mysql2 sends a caching_sha2_password password over plain TCP only with an
# RSA key, so root uses mysql_native_password.
my=$(start mysql 3306 -e "MYSQL_ROOT_PASSWORD=$pw" docker.io/library/mysql:8.4 --mysql-native-password=ON \
  --authentication-policy=mysql_native_password)
# mongo:8 ends at start on Linux kernels 6.19.0 through 7.0.13 (SERVER-121912),
# as on Docker Desktop for macOS. Then the MongoDB containers use mongo:7, as
# seeded replay does (crates/cli/src/seeded/mongodb.rs). A container that
# exists keeps its image.
mongo_image() {
  local probe=reproit-test-mongo-probe line
  if "$engine" container inspect reproit-test-mongodb >/dev/null 2>&1; then
    "$engine" container inspect -f '{{.Config.Image}}' reproit-test-mongodb
    return
  fi
  "$engine" rm -f -v "$probe" >/dev/null 2>&1 || true
  "$engine" run -d --name "$probe" docker.io/library/mongo:8 >/dev/null
  local image=docker.io/library/mongo:8
  for _ in $(seq 60); do
    line=$("$engine" logs "$probe" 2>&1 | grep -m 1 -o 'Waiting for connections\|known incompatibility' || true)
    [ "$line" = "known incompatibility" ] && image=docker.io/library/mongo:7
    [ -n "$line" ] && break
    sleep 1
  done
  "$engine" rm -f -v "$probe" >/dev/null
  [ -n "$line" ] || { echo "mongo:8 neither started nor ended within 60 s" >&2; exit 1; }
  echo "$image"
}
mongo_image=$(mongo_image)
mongo=$(start mongodb 27017 -e MONGO_INITDB_ROOT_USERNAME=reproit \
  -e "MONGO_INITDB_ROOT_PASSWORD=$pw" "$mongo_image")
redis=$(start redis 6379 docker.io/library/redis:7-alpine redis-server --requirepass "$pw")
# A replica set with users needs a key file that only mongod can read. `z`
# lets the container read the file on a host with SELinux.
[ -s "$work/mongo-rs.key" ] || od -An -tx1 -N48 /dev/urandom | tr -d ' \n' >"$work/mongo-rs.key"
rs=$(start mongors 27017 -e MONGO_INITDB_ROOT_USERNAME=reproit -e "MONGO_INITDB_ROOT_PASSWORD=$pw" \
  -v "$work/mongo-rs.key:/run/rs.key:ro,z" --entrypoint bash "$mongo_image" -c \
  'install -m 400 -o mongodb /run/rs.key /tmp/rs.key && exec docker-entrypoint.sh mongod --replSet rs0 --keyFile /tmp/rs.key --bind_ip_all')
# The member is the container's own address, so a client that connects
# directly to the published port reaches the primary.
initiate='try { rs.status().ok } catch (e) { rs.initiate({ _id: "rs0", members: [{ _id: 0, host: "127.0.0.1:27017" }] }).ok }'
for _ in $(seq 60); do
  "$engine" exec reproit-test-mongors mongosh --quiet -u reproit -p "$pw" --authenticationDatabase admin \
    --eval "$initiate" 2>/dev/null | grep -q 1 && break
  sleep 1
done

echo "REPROIT_TEST_POSTGRES_URL=postgres://reproit:$pw@$host:$pg/postgres"
echo "REPROIT_TEST_MYSQL_URL=mysql://root:$pw@$host:$my/"
echo "REPROIT_TEST_MONGODB_URL=mongodb://reproit:$pw@$host:$mongo/?authSource=admin"
echo "REPROIT_TEST_REDIS_URL=redis://:$pw@$host:$redis"
echo "REPROIT_TEST_MONGODB_RS_URL=mongodb://reproit:$pw@$host:$rs/?authSource=admin&directConnection=true"
