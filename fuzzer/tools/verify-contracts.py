import json
import py_compile
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parent.parent


def require_exact_keys(value: dict, keys: set[str], name: str) -> None:
    if set(value) != keys:
        raise SystemExit(f"{name} has unexpected fields")


def main() -> None:
    catalog = json.loads((ROOT / "docs/release-targets.json").read_text())
    require_exact_keys(catalog, {"format", "hosts", "sdk_runtimes", "transports"}, "catalog")
    if catalog["format"] != "reproit.fuzzer-release-targets.v1":
        raise SystemExit("catalog format is invalid")
    expected_targets = {
        "aarch64-apple-darwin",
        "aarch64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
        "x86_64-unknown-linux-gnu",
    }
    actual_targets = {row["rust_target"] for row in catalog["hosts"]}
    if actual_targets != expected_targets:
        raise SystemExit("release targets are incomplete")
    if set(catalog["sdk_runtimes"]) != {"dotnet", "go", "node", "python", "rust"}:
        raise SystemExit("SDK runtimes are incomplete")
    if set(catalog["transports"]) != {"http", "queue"}:
        raise SystemExit("transport adapters are incomplete")
    for name in ("campaign", "case", "context", "result"):
        document = json.loads((ROOT / f"specs/v1/{name}.json").read_text())
        if document.get("$schema") != "https://json-schema.org/draft/2020-12/schema":
            raise SystemExit(f"{name} schema is invalid")
    if not (ROOT.parent / "LICENSE").is_file():
        raise SystemExit("release file is missing: LICENSE")
    for name in (
        "README.md",
        "SECURITY.md",
        "tools/package.py",
        "tools/test-deployments.sh",
    ):
        if not (ROOT / name).is_file():
            raise SystemExit(f"release file is missing: {name}")
    with tempfile.TemporaryDirectory() as cache_directory:
        py_compile.compile(
            str(ROOT / "tools" / "package.py"),
            cfile=str(Path(cache_directory) / "package.pyc"),
            doraise=True,
        )


if __name__ == "__main__":
    main()
