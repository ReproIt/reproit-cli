# App hooks for examples/crash.sh: build the app and put its source back.
# Sourced, not run.

# The CLI starts `[app] start` of reproit.toml, `python -m reproit.serve`,
# so the python of the app's virtual environment must come first on PATH.
# The SDK is built again from this checkout each time.
build_app() {
  (cd "$DIR" && uv sync --quiet --frozen --reinstall-package reproit-sdk)
  PATH="$DIR/.venv/bin:$PATH"
  export PATH
}

restore_source() {
  cp "$WORK/crash.py" "$DIR/crash.py"
}
