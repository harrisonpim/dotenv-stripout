#!/usr/bin/env bash
# Put dotenv-stripout on PATH: a copy of BINARY, or else the release VERSION
# (by default ACTION_REF if it is a version, else the latest release), after
# checking its checksum and build provenance.
set -euo pipefail

repo=harrisonpim/dotenv-stripout
exe=
if [ "$RUNNER_OS" = Windows ]; then exe=.exe; fi
dir="$RUNNER_TEMP/dotenv-stripout"
rm -rf "$dir"
mkdir -p "$dir"

if [ -n "${BINARY:-}" ]; then
  if [ -f "$BINARY$exe" ]; then BINARY=$BINARY$exe; fi
  cp "$BINARY" "$dir/dotenv-stripout$exe"
else
  case "$RUNNER_OS/$RUNNER_ARCH" in
    Linux/X64) target=x86_64-unknown-linux-musl ;;
    Linux/ARM64) target=aarch64-unknown-linux-musl ;;
    macOS/X64) target=x86_64-apple-darwin ;;
    macOS/ARM64) target=aarch64-apple-darwin ;;
    Windows/X64) target=x86_64-pc-windows-msvc ;;
    Windows/ARM64) target=aarch64-pc-windows-msvc ;;
    *)
      echo "::error::dotenv-stripout has no build for $RUNNER_OS on $RUNNER_ARCH"
      exit 1
      ;;
  esac
  if [ -n "$exe" ]; then archive=dotenv-stripout-$target.zip; else archive=dotenv-stripout-$target.tar.gz; fi

  version=${VERSION:-}
  if [ -z "$version" ] && [[ ${ACTION_REF:-} =~ ^v?[0-9]+\.[0-9]+\.[0-9]+ ]]; then
    version=$ACTION_REF
  fi
  version=${version#v}

  download="$RUNNER_TEMP/dotenv-stripout-download"
  rm -rf "$download"
  mkdir -p "$download"
  cd "$download"
  # With no tag, gh downloads the latest release.
  gh release download ${version:+"$version"} --repo "$repo" --pattern "$archive" --pattern SHA256SUMS

  expected=$(awk -v f="$archive" '$2 == f || $2 == "*" f { print $1 }' SHA256SUMS)
  if command -v sha256sum >/dev/null; then
    actual=$(sha256sum "$archive" | cut -d ' ' -f 1)
  else
    actual=$(shasum -a 256 "$archive" | cut -d ' ' -f 1)
  fi
  if [ -z "$expected" ] || [ "$actual" != "$expected" ]; then
    echo "::error::$archive does not match its SHA256SUMS entry"
    exit 1
  fi
  gh attestation verify "$archive" --repo "$repo" --signer-workflow "$repo/.github/workflows/publish.yml"

  if [ -n "$exe" ]; then
    unzip -q "$archive" "dotenv-stripout$exe" -d "$dir"
  else
    tar -xzf "$archive" -C "$dir" dotenv-stripout
  fi
fi

"$dir/dotenv-stripout$exe" --version
# GITHUB_PATH takes native paths; on Windows, bash's are not.
if command -v cygpath >/dev/null; then dir=$(cygpath -w "$dir"); fi
echo "$dir" >>"$GITHUB_PATH"
