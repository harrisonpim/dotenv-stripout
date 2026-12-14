#!/usr/bin/env bash
# Publishes the npm packages, built around a local binary, to a throwaway
# registry, then checks each package manager installs them and records a
# filter that strips, and keeps stripping after an upgrade.
#
#   npm/smoke.sh <dotenv-stripout binary> [npm|pnpm|yarn|bun|bun-isolated ...]
set -euo pipefail

binary=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
shift
managers=("$@")
[ ${#managers[@]} -gt 0 ] || managers=(npm pnpm yarn bun bun-isolated)
here=$(cd "$(dirname "$0")" && pwd)
v1=1000.0.0
v2=1000.0.1

case $(uname -s)-$(uname -m) in
  Linux-x86_64) host=x86_64-unknown-linux-musl platform=linux-x64 ;;
  Linux-aarch64) host=aarch64-unknown-linux-musl platform=linux-arm64 ;;
  Darwin-x86_64) host=x86_64-apple-darwin platform=darwin-x64 ;;
  Darwin-arm64) host=aarch64-apple-darwin platform=darwin-arm64 ;;
  *) echo "smoke.sh: unsupported host $(uname -sm)" >&2; exit 1 ;;
esac

sandbox=$(mktemp -d)
registry_pid=
cleanup() {
  if [ -n "$registry_pid" ]; then
    kill "$registry_pid" 2> /dev/null || true
    wait "$registry_pid" 2> /dev/null || true
  fi
  rm -rf "$sandbox"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

# Keep git and every package manager away from the developer's config and
# caches: they all live under HOME or XDG_*, except npm's global config.
export HOME=$sandbox/home
export XDG_CONFIG_HOME=$HOME/.config XDG_CACHE_HOME=$HOME/.cache
export XDG_DATA_HOME=$HOME/.local/share XDG_STATE_HOME=$HOME/.local/state
export GIT_CONFIG_GLOBAL=$HOME/.gitconfig GIT_CONFIG_NOSYSTEM=1 GIT_CEILING_DIRECTORIES=$sandbox
export npm_config_globalconfig=$sandbox/global-npmrc
export npm_config_update_notifier=false npm_config_fund=false npm_config_audit=false
export COREPACK_ENABLE_DOWNLOAD_PROMPT=0 COREPACK_ENABLE_AUTO_PIN=0
mkdir -p "$HOME"
touch "$npm_config_globalconfig"
git config --global init.defaultBranch main

echo "== starting a local registry"
npm install --silent --prefix "$sandbox/verdaccio" verdaccio@6.11.4
port=$(node -e 'const s = require("net").createServer().listen(0, "127.0.0.1", () => { console.log(s.address().port); s.close(); })')
registry=http://127.0.0.1:$port/
cat > "$sandbox/verdaccio/config.yaml" <<EOF
storage: ./storage
auth:
  htpasswd:
    file: ./htpasswd
    max_users: -1
# No uplinks: the registry serves only what this script publishes.
packages:
  '**':
    access: \$all
    publish: \$all
log: { type: stdout, format: pretty, level: warn }
EOF
"$sandbox/verdaccio/node_modules/.bin/verdaccio" --config "$sandbox/verdaccio/config.yaml" \
  --listen "127.0.0.1:$port" > "$sandbox/verdaccio.log" 2>&1 &
registry_pid=$!
for _ in $(seq 60); do
  curl -sf "${registry}-/ping" > /dev/null && break
  sleep 1
done
curl -sf "${registry}-/ping" > /dev/null || { cat "$sandbox/verdaccio.log"; fail "the registry did not start"; }
# npm refuses to publish without a token; the registry accepts any.
echo "//127.0.0.1:$port/:_authToken=smoke" > "$HOME/.npmrc"

echo "== building and publishing $v1 and $v2"
mkdir -p "$sandbox/binaries/$host"
cp "$binary" "$sandbox/binaries/$host/"
node "$here/build.mjs" "$v1" "$sandbox/binaries" "$sandbox/only-host" --allow-missing > /dev/null
[ "$(ls "$sandbox/only-host")" = "$(printf 'cli-%s\ndotenv-stripout' "$platform")" ] ||
  fail "--allow-missing should build only cli-$platform and the launcher"
! node "$here/build.mjs" "$v1" "$sandbox/binaries" "$sandbox/strict" > /dev/null 2>&1 ||
  fail "build.mjs should refuse to build with binaries missing"
# Placeholders for the other platforms, so the registry looks like the real one.
for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl x86_64-apple-darwin \
  aarch64-apple-darwin x86_64-pc-windows-msvc aarch64-pc-windows-msvc; do
  [ "$target" = "$host" ] && continue
  exe=dotenv-stripout
  [[ $target == *windows* ]] && exe=dotenv-stripout.exe
  mkdir -p "$sandbox/binaries/$target"
  printf '#!/bin/sh\nexit 1\n' > "$sandbox/binaries/$target/$exe"
done
for version in "$v1" "$v2"; do
  node "$here/build.mjs" "$version" "$sandbox/binaries" "$sandbox/packages-$version" > /dev/null
  for dir in "$sandbox/packages-$version"/cli-* "$sandbox/packages-$version/dotenv-stripout"; do
    npm publish --silent --registry "$registry" "$dir"
  done
done

# $tool is the package manager: $manager, less any -isolated.
add() {
  case $tool in
    npm) npm install --silent "dotenv-stripout@$1" ;;
    pnpm) pnpm add --silent "dotenv-stripout@$1" ;;
    yarn) yarn add --silent --non-interactive "dotenv-stripout@$1" ;;
    bun) bun add --silent "dotenv-stripout@$1" ;;
  esac
}

run() {
  case $tool in
    npm) npm exec --no -- dotenv-stripout "$@" ;;
    pnpm) pnpm exec dotenv-stripout "$@" ;;
    yarn) yarn --silent dotenv-stripout "$@" ;;
    bun) bun run dotenv-stripout "$@" ;;
  esac
}

expect_staged() {
  git add .env
  [ "$(git show :.env)" = "$1" ] || fail "$manager: staged .env is $(git show :.env)"
}

# Only the projects use the local registry: corepack and pnpm fetch package
# managers from the public one.
new_project() {
  mkdir "$sandbox/$1"
  cd "$sandbox/$1"
  printf '{ "name": "smoke", "version": "1.0.0", "private": true }\n' > package.json
  echo "registry=$registry" > .npmrc
}

check() {
  manager=$1
  tool=${manager%-isolated}
  echo "== $manager $(cd "$sandbox" && "$tool" --version)"
  new_project "$manager"
  if [ "$tool" = bun ]; then
    linker=hoisted
    [ "$manager" = bun ] || linker=isolated
    printf '[install]\nregistry = "%s"\nlinker = "%s"\n' "$registry" "$linker" > bunfig.toml
  fi
  add "$v1"

  installed=$(find node_modules -path '*/@dotenv-stripout/cli-*' -prune -exec basename {} \; | sort -u)
  [ "$installed" = "cli-$platform" ] || fail "$manager installed: $installed"

  run install --if-repo || fail "$manager: install --if-repo outside a repository exited $?"
  [ -z "$(git config --global filter.dotenvstripout.clean)" ] || fail "--if-repo installed globally"

  git init -q
  run install > /dev/null
  recorded=$(git config filter.dotenvstripout.clean)
  echo "recorded: $recorded"
  cmp -s "$recorded" "$binary" || fail "$manager recorded something other than the binary"
  ! grep -Eq '[0-9]+\.[0-9]+\.[0-9]+' <<< "$recorded" || fail "$manager recorded a versioned path"
  printf 'API_KEY=supersecret\n' > .env
  expect_staged 'API_KEY='

  add "$v2"
  [ -x "$recorded" ] || fail "$manager: the recorded path is gone after the upgrade"
  upgraded=$(node -p 'require(process.argv[1]).version' "$(dirname "$recorded")/package.json")
  [ "$upgraded" = "$v2" ] || fail "$manager: the recorded path is still $upgraded"
  printf 'API_KEY=supersecret\nTOKEN=hunter2\n' > .env
  expect_staged "$(printf 'API_KEY=\nTOKEN=')"
}

for manager in "${managers[@]}"; do
  (check "$manager")
done

echo "== npm without optional dependencies"
new_project no-optional
npm install --silent --omit=optional "dotenv-stripout@$v1"
status=0
npm exec --no -- dotenv-stripout --version 2> /dev/null || status=$?
[ "$status" = 3 ] || fail "with no platform package, the launcher exited $status, not 3"
npm exec --no -- dotenv-stripout install --if-repo 2> /dev/null ||
  fail "with no platform package, install --if-repo should exit 0"

echo "all passed: ${managers[*]}"
