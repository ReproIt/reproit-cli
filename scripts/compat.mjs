#!/usr/bin/env node
// The tested-versions matrix from compat.json.
//
//   node scripts/compat.mjs matrix                 print the GitHub Actions matrix as JSON
//   node scripts/compat.mjs run SDK LIBRARY VERSION  test one library at one version
//
// `run` works in a temporary copy, so the checkout keeps its lockfiles. Node.js
// entries install the version into a copy of sdk-ts and run the test files
// that exercise the library, at the same time. They need `npm ci` and `npm
// run build:native` in sdk-ts first, and `cargo build -p reproit-node
// --example replay_server` for the seeded test. Rust entries pin the crate
// with `cargo update --precise`, build the CLI, and run each SDK test that
// `test` names (one name or a list). Python entries pin the library with
// `uv add` in a copy of the checkout, which builds the engine with maturin,
// and run the pytest files that `test` names. They need the CLI at
// target/debug (`cargo build -p reproit-cli`).
// The tests start Postgres, Redis, and MySQL in Docker, and they skip
// those tests without Docker, so `run` fails when Docker is absent or a test
// was skipped: a skipped test proves nothing about the version.
import { spawnSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const repo = join(dirname(fileURLToPath(import.meta.url)), "..");
const compat = JSON.parse(readFileSync(join(repo, "compat.json"), "utf8"));
// Bounds each install, build, and test run.
const TIMEOUT_MS = 30 * 60 * 1000;

function fail(message) {
  console.error(`compat: ${message}`);
  process.exit(1);
}

/** Runs a command, prints its output, and fails on a non-zero exit. */
function sh(command, args, options = {}) {
  console.log(`$ ${command} ${args.join(" ")}`);
  const result = spawnSync(command, args, { encoding: "utf8", timeout: TIMEOUT_MS, ...options });
  process.stdout.write(result.stdout ?? "");
  process.stderr.write(result.stderr ?? "");
  if (result.error) fail(`${command}: ${result.error.message}`);
  if (result.status !== 0) fail(`${command} ${args.join(" ")} exited with ${result.status}`);
  return result.stdout ?? "";
}

function matrix() {
  const include = [];
  for (const [sdk, { hooked }] of Object.entries(compat).filter(([key]) => key !== "$comment")) {
    for (const [library, tested] of Object.entries(hooked)) {
      const versions = new Set([tested.oldest, tested.newest]);
      for (const version of versions) include.push({ sdk, library, version });
    }
  }
  return { include };
}

function runNode(library, version, test) {
  const work = mkdtempSync(join(tmpdir(), "reproit-compat-"));
  try {
    const sdk = join(work, "sdk-ts");
    mkdirSync(sdk);
    for (const part of ["package.json", "package-lock.json", "tsconfig.json", "src", "test", "native", "node_modules"]) {
      cpSync(join(repo, "sdk-ts", part), join(sdk, part), { recursive: true, verbatimSymlinks: true });
    }
    sh("npm", ["install", "--no-save", "--no-audit", "--no-fund", `${library}@${version}`], { cwd: sdk });
    const installed = JSON.parse(readFileSync(join(sdk, "node_modules", library, "package.json"), "utf8")).version;
    if (installed !== version) fail(`npm installed ${library} ${installed}, not ${version}`);
    const env = { ...process.env, CARGO_TARGET_DIR: process.env.CARGO_TARGET_DIR ?? join(repo, "target") };
    const args = ["--test", "--test-reporter=tap", test];
    const output = sh(process.execPath, args, { cwd: sdk, env });
    const count = (name) => Number(output.match(new RegExp(`^# ${name} (\\d+)$`, "m"))?.[1] ?? NaN);
    const [pass, failed, cancelled, skipped] = ["pass", "fail", "cancelled", "skipped"].map(count);
    if (!(pass > 0) || failed !== 0 || cancelled !== 0 || skipped !== 0) {
      fail(`${test}: pass ${pass}, fail ${failed}, cancelled ${cancelled}, skipped ${skipped}`);
    }
  } finally {
    rmSync(work, { recursive: true, force: true, maxRetries: 5 });
  }
}

/** The versions of `krate` in a Cargo.lock. */
function locked(lock, krate) {
  const pattern = new RegExp(`^name = "${krate}"\\nversion = "([^"]+)"`, "gm");
  return [...lock.matchAll(pattern)].map((match) => match[1]);
}

function runRust(krate, version, tests) {
  const work = mkdtempSync(join(tmpdir(), "reproit-compat-"));
  try {
    const files = sh("git", ["ls-files", "-z", "--cached", "--others", "--exclude-standard"], { cwd: repo });
    for (const file of files.split("\0").filter(Boolean)) {
      cpSync(join(repo, file), join(work, file), { recursive: true });
    }
    sh("cargo", ["update", "-p", krate, "--precise", version], { cwd: work });
    const versions = locked(readFileSync(join(work, "Cargo.lock"), "utf8"), krate);
    if (!versions.includes(version)) fail(`Cargo.lock has ${krate} ${versions.join(", ")}, not ${version}`);
    const env = { ...process.env, CARGO_TARGET_DIR: process.env.CARGO_TARGET_DIR ?? join(work, "target") };
    // The MySQL test runs the real CLI next to the test binary.
    sh("cargo", ["build", "--locked", "-p", "reproit-cli"], { cwd: work, env, stdio: ["ignore", "inherit", "inherit"] });
    for (const test of [tests].flat()) {
      sh("cargo", ["test", "--locked", "-p", "reproit", "--test", test], { cwd: work, env, stdio: ["ignore", "inherit", "inherit"] });
    }
  } finally {
    rmSync(work, { recursive: true, force: true, maxRetries: 5 });
  }
}

function runPython(library, version, tests) {
  const work = mkdtempSync(join(tmpdir(), "reproit-compat-"));
  try {
    // The engine crate builds in the workspace, so the copy is the whole checkout.
    const files = sh("git", ["ls-files", "-z", "--cached", "--others", "--exclude-standard"], { cwd: repo });
    for (const file of files.split("\0").filter(Boolean)) {
      cpSync(join(repo, file), join(work, file), { recursive: true });
    }
    const sdk = join(work, "sdk-py");
    const env = { ...process.env, CARGO_TARGET_DIR: process.env.CARGO_TARGET_DIR ?? join(repo, "target") };
    sh("uv", ["add", "--dev", `${library}==${version}`], { cwd: sdk, env });
    const script = `import importlib.metadata as m; print(m.version("${library}"))`;
    const installed = sh("uv", ["run", "--no-sync", "python", "-c", script], { cwd: sdk, env }).trim();
    if (installed !== version) fail(`uv installed ${library} ${installed}, not ${version}`);
    const output = sh("uv", ["run", "--no-sync", "pytest", "-rs", ...[tests].flat()], { cwd: sdk, env });
    // A skipped test proves nothing about the version.
    if (/\d+ skipped/.test(output) || !/\d+ passed/.test(output)) fail(`${tests}: some tests did not pass`);
  } finally {
    rmSync(work, { recursive: true, force: true, maxRetries: 5 });
  }
}

const [command, sdk, library, version] = process.argv.slice(2);
if (command === "matrix") {
  console.log(JSON.stringify(matrix()));
} else if (command === "run" && sdk && library && version) {
  const tested = compat[sdk]?.hooked?.[library];
  if (!tested) fail(`compat.json has no hooked ${sdk} library ${library}`);
  if (spawnSync("docker", ["info"], { stdio: "ignore" }).status !== 0) fail("Docker is not running");
  if (sdk === "node") runNode(library, version, tested.test);
  else if (sdk === "python") runPython(library, version, tested.test);
  else runRust(library, version, tested.test);
  console.log(`compat: ${sdk} ${library} ${version} passed`);
} else {
  fail("usage: compat.mjs matrix | compat.mjs run SDK LIBRARY VERSION");
}
