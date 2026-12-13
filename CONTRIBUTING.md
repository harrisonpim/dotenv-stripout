# Contributing

Issues and pull requests are welcome. Please read the [code of conduct](CODE_OF_CONDUCT.md).

## Setup

You need [uv](https://docs.astral.sh/uv/), [Rust](https://rustup.rs/) and git 2.34+. Node.js is optional: it runs the npm dotenv differential tests.

```sh
uv sync
npm ci --prefix tests/differential   # optional
```

There are two implementations that must behave identically: the Rust binary (`src/`), which the platform wheels ship, and the Python package (`dotenv_stripout/`), which is the pure-Python fallback and what pre-commit installs. The Python package supports Python 3.8+ and uses only the standard library; the crate has no dependencies. Keep both that way, and change both together.

## Tests

```sh
uv run pytest -q
uv run --python 3.8 pytest -q
uv run ruff check && uv run ruff format

cargo test && cargo clippy --all-targets && cargo fmt
cargo build --release
DOTENV_STRIPOUT_BIN=$PWD/target/release/dotenv-stripout \
  uv run pytest -q tests/test_rust_strip.py tests/test_cli.py tests/test_e2e.py
```

With `DOTENV_STRIPOUT_BIN` set, the CLI and git tests run the binary instead of the Python package, and `tests/test_rust_strip.py` checks that the two strippers give the same output, findings and warnings.

- The corpus is in `tests/corpus/`: each `<name>.env` must strip to exactly `<name>.expected`. When you change how stripping works, add a case and write both files by hand, never by running the stripper.
- Tests that run git must point `HOME`, `XDG_CONFIG_HOME` and `GIT_CONFIG_GLOBAL` at a temporary directory and set `GIT_CONFIG_NOSYSTEM=1`, as the existing ones do. They must never touch your real git config.

## Releasing

1. Bump `__version__` in `dotenv_stripout/__init__.py` and `version` in `Cargo.toml`.
2. Tag the commit with the bare version (for example `0.2.0`) and push the tag.
3. Create a GitHub release from the tag. `.github/workflows/publish.yml` runs the tests, builds the pure-Python wheel, the sdist and a binary wheel per platform, and publishes them to PyPI through Trusted Publishing.
