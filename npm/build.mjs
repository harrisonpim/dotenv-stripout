// Writes the npm packages, ready to publish: one per platform, then the launcher.
//
//   node npm/build.mjs <version> <binaries-dir> <out-dir> [--allow-missing]
//
// <binaries-dir>/<target>/dotenv-stripout[.exe] holds each target's binary.
// --allow-missing (for test builds) skips a target whose binary is missing.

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
const template = JSON.parse(fs.readFileSync(path.join(launcher, "package.json"), "utf8"));
const license = path.join(root, "LICENSE.md");

function writePackage(dirName, manifest, files) {
  const dir = path.join(out, dirName);
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(path.join(dir, "package.json"), JSON.stringify(manifest, null, 2) + "\n");
  for (const [to, from] of Object.entries(files)) {
    fs.cpSync(from, path.join(dir, to), { recursive: true });
  }
  console.log(dir);
  return dir;
}

const builds = Object.entries(targets).map(([platform, target]) => {
  const [os, cpu] = platform.split("-");
  const exe = os === "win32" ? "dotenv-stripout.exe" : "dotenv-stripout";
  return { platform, os, cpu, exe, binary: path.join(binaries, target, exe) };
});
const missing = builds.filter((b) => !fs.existsSync(b.binary));
if (missing.length && !allowMissing) {
  for (const { binary } of missing) console.error(`build.mjs: missing ${binary}`);
  process.exit(1);
}

const platformPackages = {};
for (const build of builds.filter((b) => !missing.includes(b))) {
  const { platform, os, cpu, exe, binary } = build;
  const name = `@dotenv-stripout/cli-${platform}`;
  const manifest = {
    name,
    version,
    description: `The ${platform} binary for dotenv-stripout`,
    license: template.license,
    repository: template.repository,
    os: [os],
    cpu: [cpu],
    files: [exe],
    // Yarn PnP can only run a binary from an unpacked package.
    preferUnplugged: true,
    publishConfig: { access: "public" },
  };
  const dir = writePackage(`cli-${platform}`, manifest, { [exe]: binary, "LICENSE.md": license });
  // There's no `bin` to make npm set it, so the tarball must carry the exec bit.
  fs.chmodSync(path.join(dir, exe), 0o755);
  fs.writeFileSync(
    path.join(dir, "README.md"),
    `# ${name}\n\nThe ${platform} binary for [dotenv-stripout](https://www.npmjs.com/package/dotenv-stripout): install that package, not this one.\n`,
  );
  platformPackages[name] = version;
}

writePackage(
  "dotenv-stripout",
  { ...template, version, optionalDependencies: platformPackages },
  { bin: path.join(launcher, "bin"), "README.md": path.join(root, "README.md"), "LICENSE.md": license },
);
