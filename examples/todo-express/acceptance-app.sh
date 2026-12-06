# App hooks for examples/acceptance.sh: build, start, stop, and the source
# edits that fix the planted bugs or change the API. Sourced, not run.

APP_PID=""

# Route templates as the framework names them.
ROUTE_DOWNLOAD="/todos/:id/attachments/:aid"
ROUTE_TODO="/todos/:id"

build_app() {
  local native="build:native"
  [ -n "${RELEASE:-}" ] && native="build:native:release"
  (cd "$ROOT/sdk-ts" && npm run --silent "$native" >/dev/null && npm run --silent build)
  (cd "$DIR" && npm install --silent >/dev/null)
}

# start_app MODE PORT: starts the app and waits until it serves.
start_app() {
  # The AWS SDK reads HOME, and the kept checks of this app are committed:
  # a fixed HOME keeps the path of the machine that made them out of git.
  (cd "$DIR" && REPROIT_MODE="$1" PORT="$2" HOME=/home/app exec node src/server.ts) \
    >> "$WORK/app.log" 2>&1 &
  APP_PID=$!
  for _ in $(seq 1 100); do
    curl -s -o /dev/null "http://127.0.0.1:$2/health" && return 0
    sleep 0.1
  done
  fail "the app did not start: $(tail -5 "$WORK/app.log")"
}

stop_app() {
  if [ -n "$APP_PID" ]; then
    kill "$APP_PID" 2>/dev/null || true
    wait "$APP_PID" 2>/dev/null || true
    APP_PID=""
  fi
}

restore_source() {
  rm -rf "${DIR:?}/src"
  cp -R "$WORK/src" "$DIR/src"
}

fix_a() {
  perl -pi -e 's/row\.contentType!\.toLowerCase\(\)\); \/\/ BUG A/(row.contentType ?? "application\/octet-stream").toLowerCase()); \/\/ BUG A/' src/routes.ts
}

fix_b() {
  perl -pi -e 's/filter\(\(todo\) => todo\.done\)\.length; \/\/ BUG B/filter((todo) => todo.done && !todo.archived).length; \/\/ BUG B/' src/db.ts
}

fix_c() {
  perl -pi -e 's/throw new Error\("empty undo list"\); \/\/ BUG C/throw new HttpError(404, "not_found"); \/\/ BUG C/' src/routes.ts
}

# The edits of examples/seeded.sh. Each fails when its marked line is gone.
fix_e() {
  perl -pi -e 's/WHERE id = \$2 RETURNING stock"; \/\/ BUG E/WHERE id = \$2 AND stock >= \$1 RETURNING stock"; \/\/ BUG E/' src/db.ts
  grep -q 'AND stock >= \$1 RETURNING stock"; // BUG E' src/db.ts
}

fix_f() {
  perl -pi -e 's/  \/\/ BUG F: .*/  await deleteSummary(); \/\/ BUG F/' src/routes.ts
  grep -q 'await deleteSummary(); // BUG F' src/routes.ts
}

# The order route also reads a coupon, a table that no capture read.
incomplete_read() {
  perl -pi -e 's/  \/\/ INCOMPLETE: .*/  await findCoupon("SAVE10"); \/\/ INCOMPLETE/' src/routes.ts
  grep -q 'await findCoupon("SAVE10"); // INCOMPLETE' src/routes.ts
}

# GET /todos returns titles in upper case.
change_behavior() {
  perl -pi -e 's/  res\.json\(todos\.map\(todoJson\)\);/  res.json(todos.map(todoJson).map((todo) => ({ ...todo, title: todo.title.toUpperCase() })));/' src/routes.ts
}

# GET /todos also makes a random UUID: a call the recording does not have. It
# is not a database or cache call, so seeded replay cannot run it either.
add_call() {
  perl -pi -e 's/  const todos = await listTodos\(currentUser\(res\)\.id\);/  newUuid();\n  const todos = await listTodos(currentUser(res).id);/' src/routes.ts
}

# The /todos routes move to /tasks.
rename_route() {
  perl -pi -e 's/"\/todos/"\/tasks/g' src/server.ts
}
