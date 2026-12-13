"""Sandboxed git for the CLI, install and end-to-end tests.

``make_sandbox`` (called by each test module's autouse ``sandbox`` fixture) points HOME,
XDG_CONFIG_HOME and GIT_CONFIG_GLOBAL into the test's temporary directory,
sets GIT_CONFIG_NOSYSTEM and GIT_ATTR_NOSYSTEM, fixes the author and
committer, and puts a fake bin directory first on PATH. That directory holds
a ``dotenv-stripout`` launcher running the current interpreter in isolated
mode (-I) on this working tree's package, so git runs the code under test.
Everything the tests do with git, including in-process calls of install(),
therefore stays inside the sandbox: the user's real git config is never
read or written.

With DOTENV_STRIPOUT_BIN set to an executable (the Rust build), the CLI and
the launcher run that instead, and tests of Python internals are skipped.
"""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path
from typing import Dict, List, Optional, Union

import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent
# Runs the package's __main__ as `python -m dotenv_stripout` would, from this
# working tree, without relying on it being installed (-I ignores PYTHONPATH).
RUNNER = (
    "import sys; sys.path.insert(0, sys.argv.pop(1)); import runpy; "
    "runpy.run_module('dotenv_stripout', run_name='__main__', alter_sys=True)"
)
_SCRUBBED = (
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_CEILING_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_ATTR_SOURCE",
    "GIT_EXEC_PATH",
    "XDG_CACHE_HOME",
    "UV_CACHE_DIR",
    "PIPX_HOME",
    "ASDF_DATA_DIR",
    "PYTHONPATH",
)

Pathish = Union[str, Path]

BIN = os.environ.get("DOTENV_STRIPOUT_BIN")
python_only = pytest.mark.skipif(bool(BIN), reason="calls the Python code in-process")


def sh_quote(text: str) -> str:
    return "'" + text.replace("'", "'\\''") + "'"


def cli_argv(*args: str) -> List[str]:
    """argv that runs the CLI from this working tree."""
    if BIN:
        return [BIN] + list(args)
    return [sys.executable, "-I", "-c", RUNNER, str(REPO_ROOT)] + list(args)


def write_launcher(directory: Path, name: str = "dotenv-stripout") -> Path:
    """A ``dotenv-stripout`` executable (an sh script git can run on POSIX,
    and through its own sh on Windows)."""
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / name
    words = " ".join(sh_quote(word) for word in cli_argv())
    path.write_text('#!/bin/sh\nexec %s "$@"\n' % words, encoding="utf-8")
    path.chmod(0o755)
    return path


class Sandbox:
    def __init__(self, root: Path) -> None:
        self.root = root
        self.home = root / "home"
        self.bin = root / "bin"
        self.launcher = write_launcher(self.bin)
        self.home.mkdir(parents=True, exist_ok=True)
        self.xdg = self.home / ".config"
        self.global_config = self.home / ".gitconfig"
        self.xdg_attributes = self.xdg / "git" / "attributes"

    @property
    def env(self) -> Dict[str, str]:
        return dict(os.environ)

    def git(
        self,
        *args: str,
        cwd: Optional[Pathish] = None,
        input: Optional[bytes] = None,
        check: bool = True,
        env: Optional[Dict[str, str]] = None,
    ) -> subprocess.CompletedProcess:
        proc = subprocess.run(
            ["git"] + list(args),
            cwd=str(cwd or self.root),
            input=input,
            capture_output=True,
            check=False,
            env=env,
        )
        if check and proc.returncode != 0:
            raise AssertionError(
                "git %s failed (%d): %s"
                % (
                    " ".join(args),
                    proc.returncode,
                    proc.stderr.decode(errors="replace"),
                )
            )
        return proc

    def out(self, *args: str, cwd: Optional[Pathish] = None) -> str:
        return self.git(*args, cwd=cwd).stdout.decode().strip()

    def cli(
        self,
        *args: str,
        cwd: Optional[Pathish] = None,
        input: Optional[bytes] = b"",
        env: Optional[Dict[str, str]] = None,
    ) -> subprocess.CompletedProcess:
        """Run the CLI in a subprocess (stdin is a pipe, never a TTY)."""
        return subprocess.run(
            cli_argv(*args),
            cwd=str(cwd or self.root),
            input=input,
            capture_output=True,
            check=False,
            env=env,
        )

    def init_repo(self, name: str = "repo") -> Path:
        path = self.root / name
        self.git("init", "-q", "-b", "main", str(path))
        return path

    def commit(self, repo: Pathish, message: str = "commit", *paths: str) -> None:
        self.git("add", "--", *(paths or (".",)), cwd=repo)
        self.git("commit", "-q", "--no-verify", "-m", message, cwd=repo)


def make_sandbox(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Sandbox:
    """Set up the sandbox for one test (see the module docstring)."""
    box = Sandbox(tmp_path / "sandbox")
    for name in _SCRUBBED:
        monkeypatch.delenv(name, raising=False)
    settings = {
        "HOME": str(box.home),
        "USERPROFILE": str(box.home),
        "XDG_CONFIG_HOME": str(box.xdg),
        "GIT_CONFIG_GLOBAL": str(box.global_config),
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_ATTR_NOSYSTEM": "1",
        "GIT_AUTHOR_NAME": "Test Author",
        "GIT_AUTHOR_EMAIL": "author@example.com",
        "GIT_COMMITTER_NAME": "Test Committer",
        "GIT_COMMITTER_EMAIL": "committer@example.com",
        "GIT_TERMINAL_PROMPT": "0",
        "PATH": str(box.bin) + os.pathsep + os.environ.get("PATH", ""),
    }
    for name, value in settings.items():
        monkeypatch.setenv(name, value)
    # Belt and braces: nothing below may reach the real config.
    assert os.path.expanduser("~") == str(box.home)
    assert os.environ["GIT_CONFIG_GLOBAL"].startswith(str(tmp_path))
    # In-process callers must not reuse a cached git version from another env.
    from dotenv_stripout import git

    monkeypatch.setattr(git, "_version", None)
    return box


def run_in_process(func, *args, cwd: Pathish, **kwargs):  # type: ignore[no-untyped-def]
    """Call ``func`` with the process cwd set to ``cwd`` and capture output.
    Returns (result, stdout text, stderr text)."""
    import io

    previous = os.getcwd()
    out, err = io.StringIO(), io.StringIO()
    os.chdir(str(cwd))
    try:
        result = func(*args, out=out, err=err, **kwargs)
    finally:
        os.chdir(previous)
    return result, out.getvalue(), err.getvalue()
