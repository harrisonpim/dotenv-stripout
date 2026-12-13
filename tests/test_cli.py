"""The command line: the filter fast path, exit codes and messages.

Runs under the ``sandbox`` fixture (tests/helpers_git.py), so anything that
reaches git sees only a temporary HOME and config.
"""

from __future__ import annotations

import io
import os
import subprocess
import sys
from pathlib import Path

import pytest
from helpers_git import REPO_ROOT, Sandbox, cli_argv, make_sandbox, python_only

from dotenv_stripout import __version__, cli

SECRET = b"hunter2-very-secret"
DOTENV = b"A=1\nTOKEN=" + SECRET + b'\nB="open\n'  # unterminated quote: a notice


@pytest.fixture(autouse=True)
def sandbox(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Sandbox:
    return make_sandbox(tmp_path, monkeypatch)


def run(
    *args: str, input: bytes = b"", cwd=None, env=None
) -> subprocess.CompletedProcess:  # type: ignore[no-untyped-def]
    return subprocess.run(
        cli_argv(*args),
        input=input,
        capture_output=True,
        check=False,
        cwd=cwd,
        env=env,
    )


class FakeTTY(io.StringIO):
    def isatty(self) -> bool:
        return True


class BinaryStdin:
    def __init__(self, data: bytes, tty: bool = False) -> None:
        self.buffer = io.BytesIO(data)
        self._tty = tty

    def isatty(self) -> bool:
        return self._tty


# --- version and usage -----------------------------------------------------------


@pytest.mark.parametrize("flag", ["-V", "--version", "-v"])
def test_version(flag: str) -> None:
    proc = run(flag)
    assert proc.returncode == 0
    assert proc.stdout.decode().strip() == "dotenv-stripout " + __version__
    assert __version__ == "0.9.0"


def test_rust_and_python_versions_match() -> None:
    cargo = (REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8")
    assert '\nversion = "%s"\n' % __version__ in cargo


@pytest.mark.parametrize(
    "args",
    [
        ["bogus"],
        ["install", "--local", "--global"],
        ["install", "--portable", "--command", "x"],
        ["check", "--staged", "--rev", "HEAD"],
        ["clean", "extra"],
        ["--stdin"],
        ["strip", "a", "b"],
        ["status", "--shared"],
        ["status", "--"],
        ["install", "--", "--dry-run"],
        ["check", "--staged=x"],
        ["strip", "-1."],
    ],
)
def test_usage_errors_exit_2(args) -> None:  # type: ignore[no-untyped-def]
    proc = run(*args)
    assert proc.returncode == 2, proc.stderr
    assert b"usage:" in proc.stderr


def test_help_exits_0() -> None:
    proc = run("--help")
    assert proc.returncode == 0
    for command in (b"clean", b"strip", b"check", b"install", b"uninstall", b"status"):
        assert command in proc.stdout


@python_only
def test_bare_command_on_a_terminal_shows_help_and_status(
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture,
    sandbox: Sandbox,
) -> None:
    monkeypatch.setattr(sys, "stdin", BinaryStdin(b"", tty=True))
    monkeypatch.chdir(sandbox.root)
    assert cli.main([]) == 2
    out = capsys.readouterr().out
    assert "usage: dotenv-stripout" in out
    assert "Status: not inside a git repository" in out


# --- the filter ------------------------------------------------------------------


@pytest.mark.parametrize("args", [["clean"], []], ids=["clean", "bare"])
def test_filter_strips_stdin_to_stdout(args) -> None:  # type: ignore[no-untyped-def]
    proc = run(*args, input=DOTENV)
    assert proc.returncode == 0
    assert proc.stdout == b"A=\nTOKEN=\nB=\n"
    assert proc.stderr == b""  # notices only on a terminal


def test_filter_handles_bytes_crlf_and_no_final_newline() -> None:
    data = b"A=caf\xe9\r\nB=\xff\xfe\x00\r\nC=last"
    proc = run("clean", input=data)
    assert proc.returncode == 0
    assert proc.stdout == b"A=\r\nB=\r\nC="


@python_only
def test_filter_prints_notices_only_to_a_terminal() -> None:
    out = io.BytesIO()
    err = FakeTTY()
    assert cli.run_filter(io.BytesIO(DOTENV), out, err) == 0
    assert out.getvalue() == b"A=\nTOKEN=\nB=\n"
    assert "line 3: B: quote is never closed" in err.getvalue()
    assert SECRET.decode() not in err.getvalue()
    quiet = io.StringIO()
    assert cli.run_filter(io.BytesIO(DOTENV), io.BytesIO(), quiet) == 0
    assert quiet.getvalue() == ""


@python_only
def test_filter_input_limit_in_process() -> None:
    out, err = io.BytesIO(), io.StringIO()
    assert cli.run_filter(io.BytesIO(b"A=1\n" * 4), out, err, limit=16) == 0
    assert out.getvalue() == b"A=\n" * 4
    out, err = io.BytesIO(), io.StringIO()
    assert cli.run_filter(io.BytesIO(b"A=1\n" * 4 + b"x"), out, err, limit=16) == 3
    assert out.getvalue() == b""
    assert "larger than" in err.getvalue()


def test_filter_refuses_input_over_64_mib() -> None:
    data = b"A=" + b"x" * (64 * 1024 * 1024 - 1)  # 64 MiB + 1 byte
    proc = run("clean", input=data)
    assert proc.returncode == 3
    assert proc.stdout == b""
    assert b"larger than 64 MiB" in proc.stderr


@python_only
def test_filter_fast_path_imports_neither_argparse_nor_subprocess() -> None:
    code = (
        "import sys; sys.path.insert(0, sys.argv.pop(1)); "
        "from dotenv_stripout.cli import main; rc = main(['clean']); "
        "heavy = [m for m in ('argparse', 'subprocess', 'tempfile', 'shutil', 'dataclasses',"
        " 'dotenv_stripout.git', 'dotenv_stripout.install', 'dotenv_stripout.check')"
        " if m in sys.modules]; "
        "sys.stderr.write(repr((rc, heavy)))"
    )
    proc = subprocess.run(
        [sys.executable, "-I", "-c", code, str(REPO_ROOT)],
        input=b"A=1\n",
        capture_output=True,
        check=False,
    )
    assert proc.stdout == b"A=\n"
    assert proc.stderr.decode() == repr((0, []))


@python_only
def test_filter_reports_unwritable_stdout() -> None:
    class Closed(io.BytesIO):
        def write(self, data):  # type: ignore[no-untyped-def]
            raise BrokenPipeError(32, "Broken pipe")

    err = io.StringIO()
    assert cli.run_filter(io.BytesIO(b"A=1\n"), Closed(), err) == 3
    assert "cannot write" in err.getvalue()


# --- python -m dotenv_stripout -----------------------------------------------------


@python_only
def test_python_m_runs_the_cli(tmp_path: Path) -> None:
    env = dict(os.environ, PYTHONPATH=str(REPO_ROOT))
    argv = [sys.executable, "-m", "dotenv_stripout"]
    proc = subprocess.run(
        argv, cwd=str(tmp_path), env=env, input=DOTENV, capture_output=True, check=False
    )
    assert proc.returncode == 0
    assert proc.stdout == b"A=\nTOKEN=\nB=\n"
    assert proc.stderr == b""  # stderr is not a terminal
    proc = subprocess.run(
        argv + ["--version"], env=env, capture_output=True, check=False
    )
    assert proc.stdout.decode().strip() == "dotenv-stripout " + __version__


# --- strip -----------------------------------------------------------------------


def test_strip_file_prints_stripped_content_and_never_edits(tmp_path: Path) -> None:
    path = tmp_path / ".env"
    path.write_bytes(DOTENV)
    proc = run("strip", str(path))
    assert proc.returncode == 0
    assert proc.stdout == b"A=\nTOKEN=\nB=\n"
    assert path.read_bytes() == DOTENV
    assert b":3: warning: B: quote is never closed" in proc.stderr  # always warns
    assert SECRET not in proc.stderr


@pytest.mark.skipif(os.name == "nt", reason="a backslash in a POSIX file name")
def test_strip_shows_the_path_as_typed(tmp_path: Path) -> None:
    # every Windows path has backslashes: they are not quoted or doubled
    (tmp_path / "sub\\.env").write_bytes(b"A=1\nstray\n")
    proc = run("strip", "sub\\.env", cwd=str(tmp_path))
    assert proc.returncode == 0
    assert proc.stderr.decode().splitlines() == [
        "sub\\.env:2: warning: unrecognised line removed"
    ]
    # a control character would split the line, so such a path is quoted
    (tmp_path / "a\tb.env").write_bytes(b"stray\n")
    proc = run("strip", "a\tb.env", cwd=str(tmp_path))
    assert proc.stderr.decode().splitlines() == [
        '"a\\tb.env":1: warning: unrecognised line removed'
    ]


def test_strip_reads_files_that_look_like_negative_numbers(tmp_path: Path) -> None:
    # as argparse does: `-1` and `-.5` are arguments, not options
    for name in ("-1", "-.5", "- spaced"):
        (tmp_path / name).write_bytes(b"K=v\n")
        proc = run("strip", name, cwd=tmp_path)
        assert (proc.returncode, proc.stdout) == (0, b"K=\n"), proc.stderr


def test_strip_stdin() -> None:
    for args in (["strip"], ["strip", "-"]):
        proc = run(*args, input=b"export K=v\n")
        assert proc.returncode == 0
        assert proc.stdout == b"export K=\n"


def test_strip_missing_file_is_an_environment_error(tmp_path: Path) -> None:
    proc = run("strip", str(tmp_path / "missing.env"))
    assert proc.returncode == 3
    assert b"cannot read" in proc.stderr


@python_only
def test_strip_refuses_large_input(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, capsys: pytest.CaptureFixture
) -> None:
    path = tmp_path / "big.env"
    path.write_bytes(b"A=1\n" * 10)
    monkeypatch.setattr(cli, "MAX_INPUT", 8)
    assert cli.main(["strip", str(path)]) == 3
    assert "larger than 64 MiB" in capsys.readouterr().err


# --- errors ------------------------------------------------------------------------


@python_only
def test_internal_errors_print_no_traceback_or_values(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture
) -> None:
    from dotenv_stripout import install

    def boom(**kwargs):  # type: ignore[no-untyped-def]
        raise ValueError("TOKEN=" + SECRET.decode())

    monkeypatch.setattr(install, "status", boom)
    assert cli.main(["status"]) == 3
    captured = capsys.readouterr()
    assert "internal error (ValueError)" in captured.err
    assert SECRET.decode() not in captured.err + captured.out
    assert "Traceback" not in captured.err


@python_only
def test_git_errors_exit_3(sandbox: Sandbox, monkeypatch: pytest.MonkeyPatch) -> None:
    outside = sandbox.root / "outside"
    outside.mkdir()
    for args in (["status"], ["uninstall"], ["check"], ["install", "--portable"]):
        proc = run(*args, cwd=str(outside))
        assert proc.returncode == 3, (args, proc.stderr)
        assert b"not inside a git work tree" in proc.stderr
        assert b"Traceback" not in proc.stderr


def test_git_missing_exits_3(sandbox: Sandbox) -> None:
    empty = sandbox.root / "no-git"
    empty.mkdir()
    env = dict(os.environ, PATH=str(empty))
    proc = run("status", cwd=str(sandbox.root), env=env)
    assert proc.returncode == 3
    assert b"git is not installed" in proc.stderr


@python_only
def test_old_git_is_refused(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture, sandbox: Sandbox
) -> None:
    from dotenv_stripout import git

    monkeypatch.setattr(git, "_version", (2, 30, 1))
    monkeypatch.chdir(sandbox.root)
    assert cli.main(["check"]) == 3
    assert "git 2.34 or later is required (found 2.30.1)" in capsys.readouterr().err
