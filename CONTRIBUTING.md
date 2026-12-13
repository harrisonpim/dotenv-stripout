# Contributing

Issues and pull requests are welcome. Please read the [code of conduct](CODE_OF_CONDUCT.md).

## Setup

You need [uv](https://docs.astral.sh/uv/) and git 2.34+. Node.js is optional: it runs the npm dotenv differential tests.

```sh
uv sync
npm ci --prefix tests/differential   # optional
```

The package supports Python 3.8+ and uses only the standard library. Keep it that way.

## Tests

```sh
uv run pytest -q
uv run --python 3.8 pytest -q
uv run ruff check && uv run ruff format
```

- The corpus is in `tests/corpus/`: each `<name>.env` must strip to exactly `<name>.expected`. When you change how stripping works, add a case and write both files by hand, never by running the stripper.
- Tests that run git must point `HOME`, `XDG_CONFIG_HOME` and `GIT_CONFIG_GLOBAL` at a temporary directory and set `GIT_CONFIG_NOSYSTEM=1`, as the existing ones do. They must never touch your real git config.

## Releasing

1. Bump `__version__` in `dotenv_stripout/__init__.py`.
2. Tag the commit with the bare version (for example `0.2.0`) and push the tag.
3. Create a GitHub release from the tag. `.github/workflows/publish.yml` runs the tests and publishes to PyPI through Trusted Publishing.
