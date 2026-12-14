# Contributing

Issues and pull requests are welcome. Please read the [code of conduct](CODE_OF_CONDUCT.md).

## Setup

You need [Rust](https://rustup.rs/) (1.75 or later) and git 2.34+. The crate has no runtime dependencies; keep it that way.

## Tests

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt
```

- `tests/spec.rs` holds the stripping rules: the corpus in `tests/corpus/`, where each `<name>.env` must strip to exactly `<name>.expected`, a table of tricky inputs, and `tests/golden/generated.txt`, a snapshot of output from the earlier Python implementation. When you change how stripping works, add a corpus case and write both files by hand, never by running the stripper.
- `tests/invariants.rs` checks properties on generated input with proptest. `PROPTEST_CASES=5000 cargo test --release --test invariants` runs more cases.
- `tests/scaling.rs` checks that stripping time stays linear in the input size.
- `tests/cli.rs` and `tests/e2e.rs` run the binary and real git. Tests that run git must use the sandbox in `tests/common/`, which points `HOME`, `XDG_CONFIG_HOME` and `GIT_CONFIG_GLOBAL` at a temporary directory and sets `GIT_CONFIG_NOSYSTEM=1`. They must never touch your real git config.
- `cargo +nightly fuzz run strip` fuzzes the stripper (needs [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz)).
- `npm/smoke.sh target/release/dotenv-stripout [npm pnpm yarn bun bun-isolated]` publishes the npm packages to a local registry and checks each package manager installs a working filter, which survives an upgrade. It sandboxes git and the package managers' config and caches.

## Releasing

1. Bump `version` in `Cargo.toml` (the PyPI package takes its version from there) and run `cargo check` to update `Cargo.lock`.
2. Tag the commit with the bare version (for example `0.10.0`) and push the tag.
3. Create a GitHub release from the tag. `.github/workflows/publish.yml` runs the tests, builds the sdist and a wheel per platform, and publishes them to PyPI through Trusted Publishing.
