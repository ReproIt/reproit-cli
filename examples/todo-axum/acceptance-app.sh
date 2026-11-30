# App hooks for examples/acceptance.sh: build, start, stop, and the source
# edits that fix the planted bugs or change the API. Sourced, not run.

APP_PID=""

build_app() {
  if [ -n "${RELEASE:-}" ]; then
    (cd "$ROOT" && cargo build -q --release -p todo-axum)
  else
    (cd "$ROOT" && cargo build -q -p todo-axum)
  fi
}

# start_app MODE PORT: starts the app and waits until it serves.
start_app() {
  local profile="debug"
  [ -n "${RELEASE:-}" ] && profile="release"
  REPROIT_MODE="$1" PORT="$2" "$ROOT/target/$profile/todo-axum" >> "$WORK/app.log" 2>&1 &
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
  perl -pi -e 's/attachment\.content_type\.unwrap\(\); \/\/ BUG A/attachment.content_type.unwrap_or_else(|| "application\/octet-stream".into()); \/\/ BUG A/' src/routes.rs
}

fix_b() {
  perl -pi -e 's/filter\(\|todo\| todo\.done\)\.count\(\); \/\/ BUG B/filter(|todo| todo.done && !todo.archived).count(); \/\/ BUG B/' src/db.rs
}

fix_c() {
  perl -pi -e 's/UndoPop::Empty => panic!\("undo list is empty"\), \/\/ BUG C/UndoPop::Empty => return Err(AppError::NotFound), \/\/ BUG C/' src/routes.rs
}

# GET /todos returns titles in upper case.
change_behavior() {
  perl -0pi -e 's/    Ok\(Json\(db::list_todos\(&state\.db, user\.user_id\)\.await\?\)\)/    let mut todos = db::list_todos(&state.db, user.user_id).await?;\n    for todo in &mut todos {\n        todo.title = todo.title.to_uppercase();\n    }\n    Ok(Json(todos))/' src/routes.rs
}

# GET /todos also reads the counts: a query the recording does not have.
add_call() {
  perl -0pi -e 's/    Ok\(Json\(db::list_todos\(&state\.db, user\.user_id\)\.await\?\)\)/    db::todo_counts(&state.db, user.user_id).await?;\n    Ok(Json(db::list_todos(&state.db, user.user_id).await?))/' src/routes.rs
}

# The /todos routes move to /tasks.
rename_route() {
  perl -pi -e 's/\.route\("\/todos/.route("\/tasks/' src/main.rs
}

# Route templates as the framework names them.
ROUTE_DOWNLOAD="/todos/{id}/attachments/{aid}"
ROUTE_TODO="/todos/{id}"
