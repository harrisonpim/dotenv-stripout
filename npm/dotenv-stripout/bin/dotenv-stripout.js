#!/usr/bin/env node
"use strict";

const { spawnSync } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");

const platform = `${process.platform}-${process.arch}`;
const exe = process.platform === "win32" ? "dotenv-stripout.exe" : "dotenv-stripout";
const args = process.argv.slice(2);

function binaryIn(dir) {
  const binary = path.join(dir, "binaries", platform, exe);
  return fs.existsSync(binary) ? binary : null;
}

// pnpm and bun's isolated linker keep this package in a versioned directory,
// node_modules/.pnpm/dotenv-stripout@<version>/node_modules/dotenv-stripout,
// but also link it where the path has no version. install records the
// binary's path in git config, so prefer a link: it survives an upgrade.
function findBinary() {
  const here = path.join(__dirname, "..");
  const store = here.match(/^(.*[\\/]node_modules)[\\/]\.(pnpm|bun)[\\/]/);
  const links = store
    ? [path.join(store[1], "dotenv-stripout"), path.join(store[1], `.${store[2]}`, "node_modules", "dotenv-stripout")]
    : [];
  for (const dir of links) {
    const binary = binaryIn(dir);
    if (binary) return binary;
  }
  return binaryIn(here);
}

const binary = findBinary();
if (!binary) {
  console.error(`dotenv-stripout: there is no binary for ${platform}; see https://github.com/harrisonpim/dotenv-stripout#install`);
  // An install script (prepare, postinstall) must not fail the npm install.
  const installScript = ["prepare", "preinstall", "install", "postinstall"].includes(process.env.npm_lifecycle_event);
  process.exit(args.includes("--if-repo") || (installScript && args[0] === "install") ? 0 : 3);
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
