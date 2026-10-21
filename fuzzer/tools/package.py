#!/usr/bin/env python3
"""Build and package one supported Repro It Fuzzer binary."""

from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import subprocess
import tarfile
import tempfile
import zipfile
from pathlib import Path


ROOT = Path(__file__).resolve().parent.parent
# The fuzzer is one member of the Repro It Cargo workspace.
WORKSPACE_ROOT = ROOT.parent
TARGET_ROOT = WORKSPACE_ROOT / "target"
CATALOG_PATH = ROOT / "docs" / "release-targets.json"
PACKAGE_FILES = (
    WORKSPACE_ROOT / "LICENSE",
    ROOT / "README.md",
    ROOT / "SECURITY.md",
)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Build and package one supported Repro It Fuzzer binary."
    )
    parser.add_argument("target", help="A supported Rust target triple.")
    parser.add_argument(
        "--skip-build",
        action="store_true",
        help="Package an existing release binary without building it.",
    )
    return parser.parse_args()


def host_for_target(target: str) -> dict[str, object]:
    catalog = json.loads(CATALOG_PATH.read_text(encoding="utf-8"))
    for host in catalog["hosts"]:
        if host["rust_target"] == target:
            return host
    raise SystemExit(f"The Rust target is not supported: {target}")


def workspace_version() -> str:
    command = ["cargo", "metadata", "--no-deps", "--format-version", "1"]
    result = subprocess.run(command, cwd=ROOT, check=True, capture_output=True, text=True)
    metadata = json.loads(result.stdout)
    packages = [item for item in metadata["packages"] if item["name"] == "reproit-fuzzer"]
    if len(packages) != 1:
        raise SystemExit("The reproit-fuzzer package metadata is invalid.")
    return packages[0]["version"]


def build(target: str) -> None:
    command = [
        "cargo",
        "build",
        "--locked",
        "--release",
        "--package",
        "reproit-fuzzer",
        "--target",
        target,
    ]
    subprocess.run(command, cwd=ROOT, check=True)


def copy_package_tree(stage: Path, binary: Path) -> Path:
    package_root = stage / "reproit-fuzzer"
    package_root.mkdir()
    for source in PACKAGE_FILES:
        shutil.copy2(source, package_root / source.name)
    shutil.copy2(binary, package_root / binary.name)
    return package_root


def write_tar_gz(archive: Path, package_root: Path) -> None:
    with tarfile.open(archive, "w:gz") as output:
        output.add(package_root, arcname=package_root.name)


def write_zip(archive: Path, package_root: Path) -> None:
    with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as output:
        for path in sorted(package_root.rglob("*")):
            if path.is_file():
                output.write(path, path.relative_to(package_root.parent))


def write_checksum(archive: Path) -> None:
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    archive.with_suffix(archive.suffix + ".sha256").write_text(
        f"{digest}  {archive.name}\n", encoding="utf-8"
    )


def main() -> None:
    args = parse_args()
    target = args.target
    host = host_for_target(target)
    if not args.skip_build:
        build(target)

    extension = ".exe" if host["host"] == "windows" else ""
    binary = TARGET_ROOT / target / "release" / f"reproit-fuzzer{extension}"
    if not binary.is_file():
        raise SystemExit(f"The release binary does not exist: {binary}")

    dist = TARGET_ROOT / "dist"
    dist.mkdir(parents=True, exist_ok=True)
    archive_base = f"reproit-fuzzer-{workspace_version()}-{target}"
    archive_format = host["package"]
    suffix = ".tar.gz" if archive_format == "tar.gz" else ".zip"
    archive = dist / f"{archive_base}{suffix}"

    with tempfile.TemporaryDirectory(prefix="package-", dir=TARGET_ROOT) as stage:
        package_root = copy_package_tree(Path(stage), binary)
        if archive_format == "tar.gz":
            write_tar_gz(archive, package_root)
        elif archive_format == "zip":
            write_zip(archive, package_root)
        else:
            raise SystemExit(f"The package format is not supported: {archive_format}")

    write_checksum(archive)
    print(archive)


if __name__ == "__main__":
    main()
