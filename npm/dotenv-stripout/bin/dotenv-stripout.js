#!/usr/bin/env node
"use strict";

const { spawnSync } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");

const pkg = `@dotenv-stripout/cli-${process.platform}-${process.arch}`;
const exe = process.platform === "win32" ? "dotenv-stripout.exe" : "dotenv-stripout";
const args = process.argv.slice(2);

function findBinary() {
  let binary;
  try {
    binary = path.join(path.dirname(require.resolve(`${pkg}/package.json`)), exe);
  } catch {
    return null;
  }
  // pnpm (and bun's isolated linker) keep packages in versioned directories,
  // node_modules/.pnpm/<name>@<version>/node_modules/<name>, but also link each
  // one at node_modules/.pnpm/node_modules/<name>. install records this path
  // in git config, so prefer the link: it survives an upgrade.
  const store = binary.match(/^(.*[\\/]node_modules[\\/]\.(?:pnpm|bun))[\\/]/);
  const linked = store && path.join(store[1], "node_modules", pkg, exe);
  return linked && fs.existsSync(linked) ? linked : binary;
}

const binary = findBinary();
if (!binary) {
  console.error(
    `dotenv-stripout: ${pkg} is not installed, so there is no binary for ${process.platform}-${process.arch} (unsupported platform, or optional dependencies were skipped)`,
  );
  // --if-repo is for prepare scripts, which must not fail an install.
  process.exit(args.includes("--if-repo") ? 0 : 3);
}

// Lets install record the binary as the filter, rather than this launcher
// (git would start node on every `git add`).
const env = { ...process.env, DOTENV_STRIPOUT_SELF: binary };
const result = spawnSync(binary, args, { stdio: "inherit", env });
if (result.error) {
  console.error(`dotenv-stripout: cannot run ${binary}: ${result.error.message}`);
  process.exit(3);
}
if (result.signal) {
  process.kill(process.pid, result.signal);
  // Still here if node ignores the signal (it ignores SIGPIPE).
  process.exit(128 + os.constants.signals[result.signal]);
}
process.exit(result.status);
