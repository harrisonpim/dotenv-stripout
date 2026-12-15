// Writes the npm package, ready to publish: the launcher and every binary.
//
//   node npm/build.mjs <version> <binaries-dir> <out-dir> [--allow-missing]
//
// <binaries-dir>/<target>/dotenv-stripout[.exe] holds each target's binary.
// --allow-missing (for test builds) leaves out a target whose binary is missing.

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const targets = {
  "darwin-arm64": "aarch64-apple-darwin",
  "darwin-x64": "x86_64-apple-darwin",
  "linux-arm64": "aarch64-unknown-linux-musl",
  "linux-x64": "x86_64-unknown-linux-musl",
  "win32-arm64": "aarch64-pc-windows-msvc",
  "win32-x64": "x86_64-pc-windows-msvc",
};

const args = process.argv.slice(2);
const allowMissing = args.includes("--allow-missing");
const [version, binaries, out, ...extra] = args.filter((a) => a !== "--allow-missing");
if (!out || extra.length) {
  console.error("usage: node npm/build.mjs <version> <binaries-dir> <out-dir> [--allow-missing]");
  process.exit(2);
}
if (!/^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/.test(version)) {
  console.error(`build.mjs: not a version: ${version}`);
  process.exit(2);
}

const root = fileURLToPath(new URL("..", import.meta.url));
const launcher = path.join(root, "npm", "dotenv-stripout");

const builds = Object.entries(targets).map(([platform, target]) => {
  const exe = platform.startsWith("win32") ? "dotenv-stripout.exe" : "dotenv-stripout";
  return { platform, exe, binary: path.join(binaries, target, exe) };
});
const missing = builds.filter((b) => !fs.existsSync(b.binary));
if (missing.length && !allowMissing) {
  for (const { binary } of missing) console.error(`build.mjs: missing ${binary}`);
  process.exit(1);
}

fs.rmSync(out, { recursive: true, force: true });
fs.mkdirSync(out, { recursive: true });
const manifest = JSON.parse(fs.readFileSync(path.join(launcher, "package.json"), "utf8"));
fs.writeFileSync(path.join(out, "package.json"), JSON.stringify({ ...manifest, version }, null, 2) + "\n");
fs.cpSync(path.join(launcher, "bin"), path.join(out, "bin"), { recursive: true });
fs.copyFileSync(path.join(root, "README.md"), path.join(out, "README.md"));
fs.copyFileSync(path.join(root, "LICENSE.md"), path.join(out, "LICENSE.md"));
for (const { platform, exe, binary } of builds.filter((b) => !missing.includes(b))) {
  const to = path.join(out, "binaries", platform, exe);
  fs.mkdirSync(path.dirname(to), { recursive: true });
  fs.copyFileSync(binary, to);
  // npm sets the exec bit only for `bin` entries, so the tarball must carry it.
  fs.chmodSync(to, 0o755);
}
console.log(out);
