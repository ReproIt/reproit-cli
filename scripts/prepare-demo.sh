#!/usr/bin/env bash
# Prepare the stage demo (docs/stage-demo.md): a real FastAPI bug and its upstream fix. It clones
# the app into /tmp/reproit-stage-demo, adds the Repro It wiring as one commit, puts the upstream
# fix on top of it as the tag `fix`, records the failing request once against Postgres and Redis
# in Docker, stops Docker, checks that the sealed capture holds no token, password, or JWT
# secret, writes env.sh, and leaves `fix~1` checked out. After it, the demo runs offline with
# four commands.
# Needs git, uv, cargo, curl, openssl, and Docker. It fails closed on any surprise.
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
demo=/tmp/reproit-stage-demo
app="$demo/app/backend"
upstream=https://github.com/DebuggingDork/PawSome-Backend.git
fix_upstream=007f7e23e5eda0dd44805d9f0260c61d2dc6d1b0
pg=reproit-stage-pg
redis=reproit-stage-redis
# $PORT expands in the app shell, not here.
# shellcheck disable=SC2016
serve='exec uv run --no-sync uvicorn app.main:app --host 127.0.0.1 --port "$PORT"'
pids=()

say() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
fail() {
  printf '\033[31mPREPARE FAILED: %s\033[0m\n' "$*" >&2
  exit 1
}
stop_docker() { docker rm -f "$pg" "$redis" >/dev/null 2>&1 || true; }
cleanup() {
  for pid in "${pids[@]}"; do kill -TERM "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
  stop_docker
}
trap cleanup EXIT

free_port() { uv run --no-project python -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
wait_http() { # port
  for _ in $(seq 1 120); do
    curl -s -o /dev/null "http://127.0.0.1:$1/health" && return 0
    sleep 0.5
  done
  fail "the app did not listen on port $1"
}
published() { docker port "$1" "$2/tcp" | head -1 | sed 's/.*://'; }

say "build reproit"
cargo build --release -p reproit-cli --manifest-path "$repo/Cargo.toml"
export PATH="$repo/target/release:$PATH"

say "clone the app into $demo"
rm -rf /tmp/reproit-stage-demo
git clone -q "$upstream" "$demo/app"
cd "$demo/app"
git -c advice.detachedHead=false checkout -q -b stage "$fix_upstream~1"
git config user.name "Repro It demo"
git config user.email demo@example.invalid
git apply <<'PATCH'
diff --git a/backend/app/api/deps.py b/backend/app/api/deps.py
index b7c0e51..aecb9a1 100644
--- a/backend/app/api/deps.py
+++ b/backend/app/api/deps.py
@@ -4,7 +4,8 @@ from app.models.pet_profile import PetProfile
 from app.models.user import User
 from fastapi import Depends, HTTPException, status
 from fastapi.security import HTTPBearer, HTTPAuthorizationCredentials
-from app.core.security import verify_token, TOKEN_TYPE_ACCESS
+import reproit
+from app.core.security import verify_token, verify_token_payload, TOKEN_TYPE_ACCESS
 from sqlalchemy.ext.asyncio import AsyncSession
 from app.core.database import get_db
 from sqlalchemy import select
@@ -30,10 +31,12 @@ async def get_current_user(
 ) -> User:
 
     try:
-        user_id = verify_token(
+        # Repro It records only the claims. Replay returns them and never sees a real token.
+        claims = reproit.verify_auth(
             credentials.credentials,
-            TOKEN_TYPE_ACCESS
+            lambda token: verify_token_payload(token, TOKEN_TYPE_ACCESS),
         )
+        user_id = uuid.UUID(claims["sub"])
     except ValueError:
         raise HTTPException(
             status_code=status.HTTP_401_UNAUTHORIZED,
diff --git a/backend/app/main.py b/backend/app/main.py
index b1de45a..cd587b3 100644
--- a/backend/app/main.py
+++ b/backend/app/main.py
@@ -1,3 +1,7 @@
+import reproit
+
+reproit.install()  # before the app imports datetime and uuid
+
 from fastapi import FastAPI
 
 from app.core.config import settings
@@ -8,6 +12,7 @@ from app.core.cors import setup_cors
 app = FastAPI(title="PawSome API", description="DOG MATCHING AND CHATTING APP")
 
 setup_cors(app)
+app.add_middleware(reproit.ReproItMiddleware)
 
 app.include_router(auth.router)
 app.include_router(users.router)
PATCH
cd "$app"
uv add -q --editable "$repo/sdk/python"
uv add -q greenlet # SQLAlchemy async needs it, and the app's lock file leaves it out.
git add app/main.py app/api/deps.py pyproject.toml uv.lock
git commit -qm "Repro It wiring: shim middleware and the verify-auth hook"
git cherry-pick "$fix_upstream" >/dev/null
git tag fix
git -c advice.detachedHead=false checkout -q fix~1

say "start Postgres and Redis in Docker"
stop_docker
docker run -d --rm --name "$pg" -e POSTGRES_USER=app -e POSTGRES_PASSWORD=secret \
  -e POSTGRES_DB=shop -p 127.0.0.1::5432 postgres:17 >/dev/null
docker run -d --rm --name "$redis" -p 127.0.0.1::6379 redis:8 >/dev/null
for _ in $(seq 1 120); do
  docker exec "$pg" pg_isready -q -h 127.0.0.1 -U app -d shop && break
  sleep 0.5
done
docker exec "$pg" pg_isready -q -h 127.0.0.1 -U app -d shop || fail "Postgres did not start"
pg_port="$(published "$pg" 5432)"
redis_port="$(published "$redis" 6379)"
export DATABASE_URL="postgresql://app:secret@127.0.0.1:$pg_port/shop"
export REDIS_URL="redis://127.0.0.1:$redis_port"

# A new JWT secret and password for each prepare. The capture check below looks for both.
jwt_secret="stage-$(openssl rand -hex 24)"
password="Pw-$(openssl rand -hex 12)"
printf 'JWT_SECRET=%s\nACCESS_TOKEN_EXPIRE_MINUTES=600\n' "$jwt_secret" >.env

# The Alembic history at this commit does not create every table, so make the schema from the
# models.
uv run --no-sync python -c '
import asyncio, app.models, app.models.user_achievement
from app.core.database import Base, engine
async def main():
    async with engine.begin() as c: await c.run_sync(Base.metadata.create_all)
asyncio.run(main())'

say "register a user on a plain run of the app"
port="$(free_port)"
PORT="$port" sh -c "$serve" >"$demo/plain.log" 2>&1 &
pids+=($!)
wait_http "$port"
register="$(curl -sf -X POST "http://127.0.0.1:$port/auth/register" \
  -H 'content-type: application/json' \
  -d "{\"email\":\"stage@example.com\",\"password\":\"$password\"}")" ||
  fail "register failed, see $demo/plain.log"
token="$(printf '%s' "$register" | uv run --no-project python -c 'import json,sys; print(json.load(sys.stdin)["access_token"])')"
kill -TERM "${pids[0]}"
wait "${pids[0]}" 2>/dev/null || true
pids=()

say "record POST /pets once behind the proxies"
reproit init -- sh -c "$serve" >/dev/null
port="$(free_port)"
PORT="$port" reproit proxy -- sh -c "$serve" >"$demo/record.log" 2>&1 &
pids+=($!)
wait_http "$port"
body='{"name":"Biscuit","species":"dog","breed":"Beagle","age_months":18,"gender":"male","bio":"Loves walks","lat":52.37,"lng":4.89}'
status="$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:$port/pets" \
  -H "authorization: Bearer $token" -H 'content-type: application/json' -d "$body")"
[ "$status" = 500 ] || fail "POST /pets answered $status, not 500"
kill -INT "${pids[0]}"
wait "${pids[0]}" 2>/dev/null || true
pids=()
# A list row starts `[bug] <id>  POST /pets`, so the ID is the second column.
id="$(reproit list | awk '/POST \/pets/ {print $2; exit}')"
[ -n "$id" ] || fail "no capture of POST /pets, see $demo/record.log"

say "stop Docker"
stop_docker
for p in "$pg_port" "$redis_port"; do
  if (exec 3<>"/dev/tcp/127.0.0.1/$p") 2>/dev/null; then fail "port $p still answers"; fi
done

say "check that the capture holds no secret"
uv run -q --no-project --with pynacl python - "$id" "$token" "$jwt_secret" "$password" <<'PY'
import json, re, sys
from pathlib import Path
from nacl.bindings import crypto_aead_xchacha20poly1305_ietf_decrypt as xchacha_open
cid, *secrets = sys.argv[1:]
key = bytes.fromhex(Path(".reproit/local.key").read_text().strip())
sealed = Path(f".reproit/captures/{cid}.cap").read_bytes()
plain = xchacha_open(sealed[29:], None, sealed[5:29], key).decode()
assert not [s for s in secrets if s in plain], "a live secret is in the capture"
cap = json.loads(plain)
auth = dict(cap["request"]["headers"])["authorization"]
assert re.fullmatch(r"Bearer tok_[0-9a-f]{16}", auth), auth
print(f"authorization: {auth}")
print(f"recorded claims: {cap['ticks']['auth']}")
print("no token, password, or JWT secret in the capture")
PY

# Replay points these variables at its own proxies, so they must be set. They name the stopped
# servers, which shows that replay needs no service.
cat >"$demo/env.sh" <<EOF
export PATH="$repo/target/release:\$PATH"
export DATABASE_URL="$DATABASE_URL"
export REDIS_URL="$REDIS_URL"
cd "$app"
EOF

cat <<EOF

The demo is ready. On stage, offline:

  source $demo/env.sh
  git checkout fix~1 && reproit $id          # still_fails, upstream_sockets 0
  git checkout fix && git diff fix~1 fix     # the upstream fix
  reproit $id                                # fixed
  reproit keep $id && reproit check          # PASS
  git checkout fix~1 && reproit check        # REGRESSION
EOF
