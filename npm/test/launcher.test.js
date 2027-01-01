"use strict";

const assert = require("node:assert/strict");
const { execFileSync, spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

const {
  PLATFORMS,
  isMuslLinux,
  resolveBinaryPath,
} = require("../kicad-mcp/bin/kicad-mcp.js");

const REPO_ROOT = path.resolve(__dirname, "..", "..");
const STAGE_SCRIPT = path.join(REPO_ROOT, "npm", "stage.py");

function pythonCommand() {
  for (const candidate of ["python3", "python"]) {
    const probe = spawnSync(candidate, ["--version"], { encoding: "utf8" });
    if (probe.status === 0) {
      return candidate;
    }
  }
  throw new Error("Python 3 is required to run staging tests");
}

function readWorkspaceVersion() {
  const cargoToml = fs.readFileSync(path.join(REPO_ROOT, "Cargo.toml"), "utf8");
  const match = cargoToml.match(/^version\s*=\s*"([^"]+)"/m);
  assert.ok(match, "expected workspace version in Cargo.toml");
  return match[1];
}

function makeTempDir(prefix) {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix));
}

function createFakeBinaries(dir) {
  fs.mkdirSync(dir, { recursive: true });
  const assets = [
    "kicad-mcp-x86_64-unknown-linux-gnu",
    "kicad-mcp-aarch64-unknown-linux-gnu",
    "kicad-mcp-x86_64-pc-windows-msvc.exe",
    "kicad-mcp-aarch64-apple-darwin",
  ];
  for (const asset of assets) {
    fs.writeFileSync(path.join(dir, asset), "placeholder-binary", "utf8");
  }
}

test("resolveBinaryPath maps every supported platform and arch", () => {
  const cases = [
    ["linux", "x64", "@xdea/kicad-mcp-linux-x64/bin/kicad-mcp"],
    ["linux", "arm64", "@xdea/kicad-mcp-linux-arm64/bin/kicad-mcp"],
    ["win32", "x64", "@xdea/kicad-mcp-win32-x64/bin/kicad-mcp.exe"],
    ["darwin", "arm64", "@xdea/kicad-mcp-darwin-arm64/bin/kicad-mcp"],
  ];

  assert.equal(Object.keys(PLATFORMS).length, cases.length);

  for (const [platform, arch, expectedSpecifier] of cases) {
    let seen = null;
    const resolved = resolveBinaryPath({
      platform,
      arch,
      resolve: (specifier) => {
        seen = specifier;
        return `/fake/${specifier}`;
      },
    });
    assert.equal(seen, expectedSpecifier);
    assert.equal(resolved, `/fake/${expectedSpecifier}`);
  }
});

test("resolveBinaryPath rejects unsupported platform or arch", () => {
  assert.throws(
    () =>
      resolveBinaryPath({
        platform: "darwin",
        arch: "x64",
        resolve: () => {
          throw new Error("should not be called");
        },
      }),
    /Unsupported platform darwin\/x64/,
  );
});

test("resolveBinaryPath reports missing optional dependency clearly", () => {
  assert.throws(
    () =>
      resolveBinaryPath({
        platform: "win32",
        arch: "x64",
        resolve: () => {
          const err = new Error("Cannot find module");
          err.code = "MODULE_NOT_FOUND";
          throw err;
        },
      }),
    /Could not find prebuilt binary package "@xdea\/kicad-mcp-win32-x64"/,
  );
});

test("resolveBinaryPath identifies musl Linux when glibc runtime is absent", () => {
  assert.equal(isMuslLinux("linux", () => ({ header: {} })), true);
  assert.equal(
    isMuslLinux("linux", () => ({ header: { glibcVersionRuntime: "2.39" } })),
    false,
  );
  assert.equal(isMuslLinux("darwin", () => ({ header: {} })), false);

  assert.throws(
    () =>
      resolveBinaryPath({
        platform: "linux",
        arch: "x64",
        getReport: () => ({ header: {} }),
        resolve: () => {
          const err = new Error("Cannot find module");
          err.code = "MODULE_NOT_FOUND";
          throw err;
        },
      }),
    /require glibc.*musl/i,
  );

  assert.throws(
    () =>
      resolveBinaryPath({
        platform: "linux",
        arch: "x64",
        getReport: () => ({ header: { glibcVersionRuntime: "2.39" } }),
        resolve: () => {
          const err = new Error("Cannot find module");
          err.code = "MODULE_NOT_FOUND";
          throw err;
        },
      }),
    /Could not find prebuilt binary package "@xdea\/kicad-mcp-linux-x64"/,
  );
});

test("stage.py fails closed on missing binaries or mismatched version", (t) => {
  const py = pythonCommand();
  const tmp = makeTempDir("kicad-mcp-stage-fail-");
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }));

  const emptyBinDir = path.join(tmp, "empty-bins");
  fs.mkdirSync(emptyBinDir);
  const outDir = path.join(tmp, "out");

  const missingResult = spawnSync(
    py,
    [STAGE_SCRIPT, "--binaries-dir", emptyBinDir, "--out-dir", outDir],
    { encoding: "utf8" },
  );
  assert.notEqual(missingResult.status, 0);
  assert.match(missingResult.stderr, /Missing release binary/);
  assert.equal(
    fs.existsSync(outDir),
    false,
    "failed input validation must not create --out-dir",
  );

  const fullBinDir = path.join(tmp, "full-bins");
  createFakeBinaries(fullBinDir);
  const mismatchResult = spawnSync(
    py,
    [
      STAGE_SCRIPT,
      "--binaries-dir",
      fullBinDir,
      "--out-dir",
      outDir,
      "--version",
      "99.99.99",
    ],
    { encoding: "utf8" },
  );
  assert.notEqual(mismatchResult.status, 0);
  assert.match(mismatchResult.stderr, /does not match Cargo\.toml/);

  const emptyVersionResult = spawnSync(
    py,
    [
      STAGE_SCRIPT,
      "--binaries-dir",
      fullBinDir,
      "--out-dir",
      outDir,
      "--version",
      "",
    ],
    { encoding: "utf8" },
  );
  assert.notEqual(emptyVersionResult.status, 0);
  assert.match(emptyVersionResult.stderr, /does not match Cargo\.toml/);
});

test("stage.py refuses non-empty or non-directory --out-dir without deleting files", (t) => {
  const py = pythonCommand();
  const tmp = makeTempDir("kicad-mcp-stage-outguard-");
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }));

  const binDir = path.join(tmp, "bins");
  createFakeBinaries(binDir);

  // Guard 1: --out-dir pointing at --binaries-dir must fail and preserve binaries.
  const sameDirResult = spawnSync(
    py,
    [STAGE_SCRIPT, "--binaries-dir", binDir, "--out-dir", binDir],
    { encoding: "utf8" },
  );
  assert.notEqual(sameDirResult.status, 0);
  assert.match(sameDirResult.stderr, /not empty/);
  assert.equal(
    fs.existsSync(path.join(binDir, "kicad-mcp-x86_64-unknown-linux-gnu")),
    true,
    "existing binary must remain intact",
  );

  // Guard 2: arbitrary non-empty directory must fail and preserve sentinel file.
  const nonEmptyDir = path.join(tmp, "existing");
  fs.mkdirSync(nonEmptyDir);
  const sentinel = path.join(nonEmptyDir, "keep.txt");
  fs.writeFileSync(sentinel, "important-data", "utf8");

  const nonEmptyResult = spawnSync(
    py,
    [STAGE_SCRIPT, "--binaries-dir", binDir, "--out-dir", nonEmptyDir],
    { encoding: "utf8" },
  );
  assert.notEqual(nonEmptyResult.status, 0);
  assert.match(nonEmptyResult.stderr, /not empty/);
  assert.equal(fs.readFileSync(sentinel, "utf8"), "important-data");

  // Guard 3: existing regular file must fail and stay intact.
  const filePath = path.join(tmp, "not-a-dir.txt");
  fs.writeFileSync(filePath, "file-content", "utf8");
  const fileResult = spawnSync(
    py,
    [STAGE_SCRIPT, "--binaries-dir", binDir, "--out-dir", filePath],
    { encoding: "utf8" },
  );
  assert.notEqual(fileResult.status, 0);
  assert.match(fileResult.stderr, /not a directory/);
  assert.equal(fs.readFileSync(filePath, "utf8"), "file-content");

  // Empty existing directory is safe to stage into.
  const emptyDir = path.join(tmp, "empty-out");
  fs.mkdirSync(emptyDir);
  execFileSync(
    py,
    [STAGE_SCRIPT, "--binaries-dir", binDir, "--out-dir", emptyDir],
    { encoding: "utf8" },
  );
  assert.equal(fs.existsSync(path.join(emptyDir, "publish-order.json")), true);
});

test("stage.py stages all 5 packages with exact metadata and LF launcher", (t) => {
  const py = pythonCommand();
  const version = readWorkspaceVersion();
  const tmp = makeTempDir("kicad-mcp-stage-ok-");
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }));

  const binDir = path.join(tmp, "bins");
  const outDir = path.join(tmp, "out");
  createFakeBinaries(binDir);

  execFileSync(
    py,
    [
      STAGE_SCRIPT,
      "--binaries-dir",
      binDir,
      "--out-dir",
      outDir,
      "--version",
      version,
    ],
    { encoding: "utf8" },
  );

  const publishOrder = JSON.parse(
    fs.readFileSync(path.join(outDir, "publish-order.json"), "utf8"),
  );
  assert.equal(publishOrder.version, version);
  assert.deepEqual(
    publishOrder.packages.map((p) => p.name),
    [
      "@xdea/kicad-mcp-linux-x64",
      "@xdea/kicad-mcp-linux-arm64",
      "@xdea/kicad-mcp-win32-x64",
      "@xdea/kicad-mcp-darwin-arm64",
      "@xdea/kicad-mcp",
    ],
  );

  const mainPkg = JSON.parse(
    fs.readFileSync(path.join(outDir, "kicad-mcp", "package.json"), "utf8"),
  );
  assert.equal(mainPkg.name, "@xdea/kicad-mcp");
  assert.equal(mainPkg.version, version);
  assert.equal(mainPkg.license, "LGPL-3.0-or-later");
  assert.equal(mainPkg.repository.url, "git+https://github.com/X-dea/kicad-mcp.git");
  assert.equal(mainPkg.publishConfig.access, "public");
  assert.deepEqual(mainPkg.bin, { "kicad-mcp": "bin/kicad-mcp.js" });
  assert.deepEqual(mainPkg.optionalDependencies, {
    "@xdea/kicad-mcp-linux-x64": version,
    "@xdea/kicad-mcp-linux-arm64": version,
    "@xdea/kicad-mcp-win32-x64": version,
    "@xdea/kicad-mcp-darwin-arm64": version,
  });

  const launcherRaw = fs.readFileSync(
    path.join(outDir, "kicad-mcp", "bin", "kicad-mcp.js"),
    "utf8",
  );
  assert.equal(launcherRaw.includes("\r\n"), false, "launcher must use LF line endings");

  const linuxPkg = JSON.parse(
    fs.readFileSync(
      path.join(outDir, "kicad-mcp-linux-x64", "package.json"),
      "utf8",
    ),
  );
  assert.deepEqual(linuxPkg.os, ["linux"]);
  assert.deepEqual(linuxPkg.cpu, ["x64"]);
  assert.deepEqual(linuxPkg.libc, ["glibc"]);

  const winPkg = JSON.parse(
    fs.readFileSync(
      path.join(outDir, "kicad-mcp-win32-x64", "package.json"),
      "utf8",
    ),
  );
  assert.deepEqual(winPkg.os, ["win32"]);
  assert.deepEqual(winPkg.cpu, ["x64"]);
  assert.equal("libc" in winPkg, false);
});

test("staged launcher forwards args, stdout, and exit code cleanly", (t) => {
  const hostKey = `${process.platform}:${process.arch}`;
  const hostSpec = PLATFORMS[hostKey];
  if (!hostSpec) {
    t.skip(`host platform ${hostKey} is not in prebuilt npm matrix`);
    return;
  }

  const py = pythonCommand();
  const tmp = makeTempDir("kicad-mcp-launch-");
  t.after(() => fs.rmSync(tmp, { recursive: true, force: true }));

  const binDir = path.join(tmp, "bins");
  const outDir = path.join(tmp, "out");
  createFakeBinaries(binDir);

  execFileSync(
    py,
    [STAGE_SCRIPT, "--binaries-dir", binDir, "--out-dir", outDir],
    { encoding: "utf8" },
  );

  const pkgDirName = hostSpec.pkg.replace(/^@xdea\//, "");
  const installedMain = path.join(tmp, "node_modules", "@xdea", "kicad-mcp");
  const installedPlat = path.join(tmp, "node_modules", "@xdea", pkgDirName);
  fs.cpSync(path.join(outDir, "kicad-mcp"), installedMain, { recursive: true });
  fs.cpSync(path.join(outDir, pkgDirName), installedPlat, { recursive: true });

  // Replace the placeholder binary with the host Node executable so we can verify
  // true child process spawning, exact stdout passthrough, and exit code propagation.
  const targetBin = path.join(installedPlat, hostSpec.bin);
  fs.unlinkSync(targetBin);
  try {
    fs.linkSync(process.execPath, targetBin);
  } catch {
    fs.copyFileSync(process.execPath, targetBin);
  }

  const launcherPath = path.join(installedMain, "bin", "kicad-mcp.js");
  const run = spawnSync(
    process.execPath,
    [
      launcherPath,
      "-e",
      "process.stdout.write('jsonrpc:' + process.argv[1]); process.exit(7);",
      "ping",
    ],
    { encoding: "utf8" },
  );

  assert.equal(run.status, 7);
  assert.equal(run.stdout, "jsonrpc:ping");
  assert.equal(run.stderr, "");
});
