#!/usr/bin/env node
"use strict";

const { spawn } = require("node:child_process");

const RELEASES_URL = "https://github.com/X-dea/kicad-mcp/releases";

const PLATFORMS = Object.freeze({
  "linux:x64": Object.freeze({
    pkg: "@xdea/kicad-mcp-linux-x64",
    bin: "bin/kicad-mcp",
    requiresGlibc: true,
  }),
  "linux:arm64": Object.freeze({
    pkg: "@xdea/kicad-mcp-linux-arm64",
    bin: "bin/kicad-mcp",
    requiresGlibc: true,
  }),
  "win32:x64": Object.freeze({
    pkg: "@xdea/kicad-mcp-win32-x64",
    bin: "bin/kicad-mcp.exe",
    requiresGlibc: false,
  }),
  "darwin:arm64": Object.freeze({
    pkg: "@xdea/kicad-mcp-darwin-arm64",
    bin: "bin/kicad-mcp",
    requiresGlibc: false,
  }),
});

function isMuslLinux(platform, getReport) {
  if (platform !== "linux") {
    return false;
  }
  if (typeof getReport !== "function") {
    return false;
  }
  try {
    const report = getReport();
    const header = report && report.header;
    if (!header || typeof header !== "object") {
      return false;
    }
    return !header.glibcVersionRuntime;
  } catch {
    return false;
  }
}

function resolveBinaryPath(options = {}) {
  const platform = options.platform ?? process.platform;
  const arch = options.arch ?? process.arch;
  const resolve = options.resolve ?? require.resolve;
  const getReport =
    options.getReport ??
    (process.report && typeof process.report.getReport === "function"
      ? () => process.report.getReport()
      : null);

  const key = `${platform}:${arch}`;
  const target = PLATFORMS[key];
  if (!target) {
    const supported = Object.keys(PLATFORMS).join(", ");
    throw new Error(
      `Unsupported platform ${platform}/${arch}. Prebuilt @xdea/kicad-mcp binaries support: ${supported}. ` +
        `Build from source or check ${RELEASES_URL}.`,
    );
  }

  const specifier = `${target.pkg}/${target.bin}`;
  try {
    return resolve(specifier);
  } catch (err) {
    if (err && err.code !== "MODULE_NOT_FOUND") {
      throw err;
    }
    if (target.requiresGlibc && isMuslLinux(platform, getReport)) {
      throw new Error(
        `Prebuilt Linux binaries for @xdea/kicad-mcp require glibc, but this environment appears to use musl libc. ` +
          `Build from source with Cargo instead (see ${RELEASES_URL}).`,
      );
    }
    throw new Error(
      `Could not find prebuilt binary package "${target.pkg}" for ${platform}/${arch}. ` +
        `Ensure optional dependencies are enabled (do not pass --omit=optional / --no-optional) and reinstall @xdea/kicad-mcp, ` +
        `or download a binary directly from ${RELEASES_URL}.`,
    );
  }
}

function main() {
  let binaryPath;
  try {
    binaryPath = resolveBinaryPath();
  } catch (err) {
    process.stderr.write(`kicad-mcp: ${err.message}\n`);
    process.exit(1);
  }

  const child = spawn(binaryPath, process.argv.slice(2), {
    stdio: "inherit",
    windowsHide: true,
  });

  const forwardedSignals =
    process.platform === "win32"
      ? ["SIGINT", "SIGTERM"]
      : ["SIGINT", "SIGTERM", "SIGHUP"];

  const handlers = [];
  for (const sig of forwardedSignals) {
    const handler = () => {
      if (child.exitCode === null && child.signalCode === null) {
        try {
          child.kill(sig);
        } catch {
          // Ignore races where the child exits before kill is delivered.
        }
      }
    };
    process.on(sig, handler);
    handlers.push([sig, handler]);
  }

  const cleanup = () => {
    for (const [sig, handler] of handlers) {
      process.off(sig, handler);
    }
  };

  child.on("error", (err) => {
    cleanup();
    process.stderr.write(
      `kicad-mcp: failed to launch ${binaryPath}: ${err.message}\n`,
    );
    process.exit(1);
  });

  child.on("exit", (code, signal) => {
    cleanup();
    if (signal) {
      try {
        process.kill(process.pid, signal);
      } catch {
        process.exit(1);
      }
      return;
    }
    process.exit(code ?? 1);
  });
}

if (require.main === module) {
  main();
}

module.exports = {
  PLATFORMS,
  isMuslLinux,
  resolveBinaryPath,
};
