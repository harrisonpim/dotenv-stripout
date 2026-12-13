"""End-to-end tests with real git in sandboxed repositories.

Every test runs under the ``sandbox`` fixture (tests/helpers_git.py): HOME,
XDG_CONFIG_HOME and GIT_CONFIG_GLOBAL point into a temporary directory and
system config and attributes are ignored, so the user's git setup is never
read or written. git runs the filter through a launcher on PATH that executes
this working tree's code.
"""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

import pytest
from helpers_git import (
    BIN,
    Sandbox,
    make_sandbox,
    python_only,
    run_in_process,
    write_launcher,
)

from dotenv_stripout import git as gitmod
from dotenv_stripout import install as installmod

pytestmark = [
    pytest.mark.skipif(sys.platform == "win32", reason="POSIX launcher and paths"),
]

SECRET = b"hunter2-very-secret"
PEM = b'PEM="-----BEGIN X-----\nabc' + SECRET + b'\n-----END X-----"\n'
DOTENV = b"K=v\nTOKEN=" + SECRET + b"\n" + PEM + b"# OLD=" + SECRET + b"\n"
STRIPPED = b"K=\nTOKEN=\nPEM=\n# OLD=\n"
BLOCK = ("\n".join(gitmod.block_lines()) + "\n").encode()


@pytest.fixture(autouse=True)
def sandbox(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Sandbox:
    return make_sandbox(tmp_path, monkeypatch)


def no_secret(*outputs: bytes) -> None:
    for output in outputs:
        assert SECRET not in output
        assert b"hunter2" not in output


def staged_blob(box: Sandbox, repo: Path, path: str = ".env") -> bytes:
    return box.git("cat-file", "-p", ":" + path, cwd=repo).stdout


def install(
    box: Sandbox, repo: Path, *args: str, **kwargs
) -> subprocess.CompletedProcess:  # type: ignore[no-untyped-def]
    proc = box.cli("install", *args, cwd=repo, **kwargs)
    no_secret(proc.stdout, proc.stderr)
    return proc


def assert_ok(proc: subprocess.CompletedProcess, code: int = 0) -> None:
    assert proc.returncode == code, (proc.stdout.decode(), proc.stderr.decode())


# --- install modes -------------------------------------------------------------


def test_repository_path_with_line_separator_characters(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo("sep\x1cdir\x0bx")
    assert_ok(sandbox.cli("install", "--portable", cwd=repo))
    assert_ok(sandbox.cli("status", cwd=repo))


def test_global_status_survives_an_unusable_tmpdir(sandbox: Sandbox) -> None:
    env = dict(os.environ, TMPDIR=str(sandbox.root / "missing"))
    proc = sandbox.cli("status", "--global", env=env)
    assert_ok(proc, 1)
    assert b"not installed" in proc.stderr


def test_local_install_strips_on_add_and_commit(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    (repo / ".env").write_bytes(DOTENV)
    proc = install(sandbox, repo, "--portable")
    assert_ok(proc)
    assert b"self-test passed" in proc.stdout

    assert (
        sandbox.out("config", "--local", "filter.dotenvstripout.clean", cwd=repo)
        == "dotenv-stripout"
    )
    assert (
        sandbox.out("config", "--local", "filter.dotenvstripout.smudge", cwd=repo)
        == "cat"
    )
    assert (
        sandbox.out("config", "--local", "filter.dotenvstripout.required", cwd=repo)
        == "true"
    )
    assert (repo / ".git" / "info" / "attributes").read_bytes().endswith(BLOCK)
    assert not (repo / ".gitattributes").exists()
    assert not sandbox.global_config.exists()

    sandbox.commit(repo, "add env", ".env")
    assert staged_blob(sandbox, repo) == STRIPPED
    assert sandbox.git("show", "HEAD:.env", cwd=repo).stdout == STRIPPED
    assert (repo / ".env").read_bytes() == DOTENV  # the working tree keeps values
    assert sandbox.out("status", "--porcelain", cwd=repo) == ""


def test_global_install_applies_to_new_repositories(sandbox: Sandbox) -> None:
    outside = sandbox.root / "outside"
    outside.mkdir()
    proc = install(sandbox, outside, "--global", "--portable")
    assert_ok(proc)
    config = sandbox.global_config.read_text()
    assert '[filter "dotenvstripout"]' in config
    assert "required = true" in config
    assert sandbox.xdg_attributes.read_bytes() == BLOCK

    repo = sandbox.init_repo()
    (repo / ".env.local").write_bytes(DOTENV)
    (repo / ".env.example").write_bytes(b"EXAMPLE=kept\n")
    sandbox.commit(repo)
    assert staged_blob(sandbox, repo, ".env.local") == STRIPPED
    assert staged_blob(sandbox, repo, ".env.example") == b"EXAMPLE=kept\n"
    status = sandbox.cli("status", cwd=repo)
    assert_ok(status)
    status = sandbox.cli("status", "--global", cwd=outside)
    assert_ok(status)
    assert b"protected" in status.stdout


def test_shared_install_writes_gitattributes(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    (repo / ".gitattributes").write_bytes(b"*.png binary\n")
    sandbox.commit(repo)
    proc = install(sandbox, repo, "--shared", "--portable")
    assert_ok(proc)
    assert (repo / ".gitattributes").read_bytes() == b"*.png binary\n\n" + BLOCK
    info = repo / ".git" / "info" / "attributes"
    assert not info.exists() or gitmod.BLOCK_BEGIN.encode() not in info.read_bytes()
    assert (
        sandbox.out("config", "--local", "filter.dotenvstripout.clean", cwd=repo)
        == "dotenv-stripout"
    )
    (repo / "sub").mkdir()
    (repo / "sub" / "prod.env").write_bytes(DOTENV)
    sandbox.git("add", "sub/prod.env", cwd=repo)
    assert staged_blob(sandbox, repo, "sub/prod.env") == STRIPPED


def test_install_is_idempotent(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    attributes = repo / ".git" / "info" / "attributes"
    assert_ok(install(sandbox, repo, "--portable"))
    first = attributes.read_bytes()
    config = (repo / ".git" / "config").read_bytes()
    proc = install(sandbox, repo, "--portable")
    assert_ok(proc)
    assert b"already installed" in proc.stdout
    assert attributes.read_bytes() == first
    assert (repo / ".git" / "config").read_bytes() == config


def test_dry_run_advice_is_a_step_for_after_installing(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    (repo / ".env").write_bytes(DOTENV)
    sandbox.commit(repo)
    proc = install(sandbox, repo, "--portable", "--dry-run")
    assert_ok(proc)
    assert (
        b"After installing, re-stage them stripped with (your working-tree files are"
        b" not changed):\n    git add --renormalize -- .env" in proc.stderr
    )
    proc = install(sandbox, repo, "--portable")
    assert_ok(proc)
    assert b"  Re-stage them stripped (your" in proc.stderr


def test_dry_run_changes_nothing(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    config = (repo / ".git" / "config").read_bytes()
    proc = install(sandbox, repo, "--portable", "--dry-run")
    assert_ok(proc)
    assert b"would set filter.dotenvstripout.clean = dotenv-stripout" in proc.stdout
    assert b"would create" in proc.stdout
    assert (repo / ".git" / "config").read_bytes() == config
    assert not (repo / ".git" / "info" / "attributes").exists()
    proc = install(sandbox, repo, "--global", "--portable", "--dry-run")
    assert_ok(proc)
    assert not sandbox.global_config.exists()
    assert not sandbox.xdg_attributes.exists()


def test_if_repo_outside_a_work_tree_exits_0(sandbox: Sandbox) -> None:
    outside = sandbox.root / "outside"
    outside.mkdir()
    proc = install(sandbox, outside, "--shared", "--if-repo", "--portable")
    assert_ok(proc)
    assert b"not inside a git work tree" in proc.stdout
    assert not sandbox.global_config.exists()
    # without --if-repo it is an environment error
    assert_ok(install(sandbox, outside, "--portable"), 3)


def test_if_repo_without_git_exits_0(sandbox: Sandbox) -> None:
    empty = sandbox.root / "empty-path"
    empty.mkdir()
    env = dict(os.environ, PATH=str(empty))
    proc = sandbox.cli("install", "--if-repo", cwd=sandbox.root, env=env)
    assert_ok(proc)
    assert b"git is not installed" in proc.stdout
    proc = sandbox.cli("install", cwd=sandbox.root, env=env)
    assert_ok(proc, 3)


def test_shared_if_repo_never_rewrites_gitattributes(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    (repo / ".gitattributes").write_bytes(b"*.png binary\n")
    sandbox.commit(repo)
    proc = install(sandbox, repo, "--shared", "--if-repo", "--portable")
    assert_ok(proc)
    assert (repo / ".gitattributes").read_bytes() == b"*.png binary\n"
    assert b"lacks the current dotenv-stripout block" in proc.stderr
    assert (repo / ".git" / "info" / "attributes").read_bytes().endswith(BLOCK)
    assert (
        sandbox.out("config", "--local", "filter.dotenvstripout.required", cwd=repo)
        == "true"
    )
    (repo / ".env").write_bytes(DOTENV)
    sandbox.git("add", ".env", cwd=repo)
    assert staged_blob(sandbox, repo) == STRIPPED


def test_shared_if_repo_verifies_a_current_gitattributes(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    (repo / ".gitattributes").write_bytes(BLOCK)
    sandbox.commit(repo)
    proc = install(sandbox, repo, "--shared", "--if-repo", "--portable")
    assert_ok(proc)
    assert b"has the current dotenv-stripout block" in proc.stdout
    assert (repo / ".gitattributes").read_bytes() == BLOCK
    info = repo / ".git" / "info" / "attributes"
    assert not info.exists() or gitmod.BLOCK_BEGIN.encode() not in info.read_bytes()
    assert_ok(sandbox.cli("status", cwd=repo))


def _shared_origin(box: Sandbox, exemption: bytes = b"") -> Path:
    """A repository installed with --shared whose .gitattributes (with
    ``exemption`` after the block) is committed."""
    origin = box.init_repo("origin")
    (origin / "README").write_text("x")
    box.commit(origin)
    assert_ok(install(box, origin, "--shared", "--portable"))
    with (origin / ".gitattributes").open("ab") as handle:
        handle.write(exemption)
    (origin / "config").mkdir()
    (origin / "config" / "defaults.env").write_bytes(b"B=2\n")
    box.git("add", "-A", cwd=origin)
    box.git("commit", "-q", "--no-verify", "-m", "shared", cwd=origin)
    return origin


def test_plain_install_in_a_clone_of_a_shared_repo_defines_only_the_driver(
    sandbox: Sandbox,
) -> None:
    origin = _shared_origin(sandbox, b"config/defaults.env -filter\n")
    clone = sandbox.root / "clone"
    sandbox.git("clone", "-q", str(origin), str(clone))
    proc = install(sandbox, clone, "--portable")
    assert_ok(proc)
    assert b"only defines the filter driver" in proc.stdout
    assert b"the filter driver only" in proc.stdout
    info = clone / ".git" / "info" / "attributes"
    assert not info.exists() or gitmod.BLOCK_BEGIN.encode() not in info.read_bytes()
    assert (
        sandbox.out("config", "--local", "filter.dotenvstripout.required", cwd=clone)
        == "true"
    )
    # the team's exemption still works, and .env files are still stripped
    (clone / "config" / "defaults.env").write_bytes(b"B=3\n")
    (clone / ".env").write_bytes(DOTENV)
    sandbox.git("add", "-A", cwd=clone)
    assert staged_blob(sandbox, clone, "config/defaults.env") == b"B=3\n"
    assert staged_blob(sandbox, clone) == STRIPPED
    assert_ok(sandbox.cli("status", cwd=clone))
    # idempotent
    proc = install(sandbox, clone, "--portable")
    assert_ok(proc)
    assert b"already installed" in proc.stdout


def test_explicit_local_install_keeps_writing_the_local_block(sandbox: Sandbox) -> None:
    origin = _shared_origin(sandbox, b"config/defaults.env -filter\n")
    clone = sandbox.root / "clone"
    sandbox.git("clone", "-q", str(origin), str(clone))
    proc = install(sandbox, clone, "--local", "--portable")
    assert_ok(proc)
    assert b"only defines the filter driver" not in proc.stdout
    assert (clone / ".git" / "info" / "attributes").read_bytes().endswith(BLOCK)


def test_plain_install_ignores_an_uncommitted_or_outdated_gitattributes_block(
    sandbox: Sandbox,
) -> None:
    repo = sandbox.init_repo()
    (repo / "README").write_text("x")
    sandbox.commit(repo)
    (repo / ".gitattributes").write_bytes(BLOCK)  # not committed
    proc = install(sandbox, repo, "--portable")
    assert_ok(proc)
    assert b"only defines the filter driver" not in proc.stdout
    assert (repo / ".git" / "info" / "attributes").read_bytes().endswith(BLOCK)


# --- git's language and ownership checks ---------------------------------------


def _german_git(box: Sandbox, cwd: Path) -> dict:
    env = dict(os.environ, LC_ALL="de_DE.UTF-8", LANG="de_DE.UTF-8", LANGUAGE="de")
    proc = box.git("rev-parse", "--show-toplevel", cwd=cwd, env=env, check=False)
    if b"not a git repository" in proc.stderr or not proc.stderr:
        pytest.skip("this git has no German translation (or no de_DE locale)")
    return env


def test_translated_git_messages_do_not_matter(sandbox: Sandbox) -> None:
    outside = sandbox.root / "outside"
    outside.mkdir()
    env = _german_git(sandbox, outside)
    proc = sandbox.cli("install", "--if-repo", "--portable", cwd=outside, env=env)
    assert_ok(proc)
    assert b"not inside a git work tree" in proc.stdout
    proc = sandbox.cli("install", "--global", "--portable", cwd=outside, env=env)
    assert_ok(proc)
    assert_ok(sandbox.cli("uninstall", "--global", cwd=outside, env=env))
    proc = sandbox.cli("status", cwd=outside, env=env)
    assert_ok(proc, 3)
    assert b"not inside a git work tree" in proc.stderr
    # a bare repository has no work tree: check --rev still works there
    repo = sandbox.init_repo()
    stage_raw(sandbox, repo, ".env", DOTENV)
    sandbox.git("commit", "-q", "--no-verify", "-m", "leak", cwd=repo)
    bare = sandbox.root / "bare.git"
    sandbox.git("clone", "-q", "--bare", str(repo), str(bare))
    proc = sandbox.cli("check", "--rev", "HEAD", cwd=bare, env=env)
    assert_ok(proc, 1)
    assert b".env:2: TOKEN has a value" in proc.stdout


def test_if_repo_exits_0_when_git_refuses_the_repository(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    env = dict(os.environ, GIT_TEST_ASSUME_DIFFERENT_OWNER="1")
    if b"dubious" not in sandbox.git("status", cwd=repo, env=env, check=False).stderr:
        pytest.skip("this git does not simulate dubious ownership")
    proc = sandbox.cli("install", "--if-repo", "--portable", cwd=repo, env=env)
    assert_ok(proc)
    lines = proc.stderr.decode().splitlines()
    assert len(lines) == 1, lines
    assert lines[0].startswith("warning: could not detect a git repository here")
    assert "dubious ownership" in lines[0]
    assert lines[0].endswith("not installing (--if-repo)")
    assert b"dotenvstripout" not in (repo / ".git" / "config").read_bytes()
    # without --if-repo it is an environment error, with git's advice
    proc = sandbox.cli("install", "--portable", cwd=repo, env=env)
    assert_ok(proc, 3)
    assert b"safe.directory" in proc.stderr


# --- the recorded command ------------------------------------------------------


def test_default_install_records_the_path_found_on_path(sandbox: Sandbox) -> None:
    stable = sandbox.root / "stable-bin"
    write_launcher(stable)
    link_dir = sandbox.root / "links"
    link_dir.mkdir()
    (link_dir / "dotenv-stripout").symlink_to(stable / "dotenv-stripout")
    env = dict(os.environ, PATH=str(link_dir) + os.pathsep + os.environ["PATH"])
    repo = sandbox.init_repo()
    proc = sandbox.cli("install", cwd=repo, env=env)
    assert_ok(proc)
    recorded = sandbox.out("config", "--local", "filter.dotenvstripout.clean", cwd=repo)
    assert recorded == str(link_dir / "dotenv-stripout")  # the symlink, not its target


def test_default_install_without_an_executable_on_path(sandbox: Sandbox) -> None:
    only_git = sandbox.root / "only-git"
    only_git.mkdir()
    git_path = (
        subprocess.run(["sh", "-c", "command -v git"], capture_output=True, check=True)
        .stdout.decode()
        .strip()
    )
    (only_git / "git").symlink_to(git_path)
    repo = sandbox.init_repo()
    config = (repo / ".git" / "config").read_bytes()
    proc = sandbox.cli("install", cwd=repo, env=dict(os.environ, PATH=str(only_git)))
    if BIN:
        # The binary knows where it is, and records that.
        assert_ok(proc)
        assert sandbox.out("config", "filter.dotenvstripout.clean", cwd=repo) == BIN
        return
    # Python run as `python -c` has no executable of its own to record.
    assert_ok(proc, 3)
    assert b"cannot find the `dotenv-stripout` executable" in proc.stderr
    assert b"--command CMD" in proc.stderr
    assert (repo / ".git" / "config").read_bytes() == config
    assert not (repo / ".git" / "info" / "attributes").exists()


def test_a_temporary_command_is_recorded_and_status_warns(sandbox: Sandbox) -> None:
    tmpdir = sandbox.root / "tmpdir"
    launcher = write_launcher(tmpdir / "bin")
    env = dict(
        os.environ,
        TMPDIR=str(tmpdir),
        PATH=str(launcher.parent) + os.pathsep + os.environ["PATH"],
    )
    repo = sandbox.init_repo()
    assert_ok(sandbox.cli("install", cwd=repo, env=env))
    recorded = sandbox.out("config", "--local", "filter.dotenvstripout.clean", cwd=repo)
    assert recorded == str(launcher)
    status = sandbox.cli("status", cwd=repo, env=env)
    assert_ok(status)
    assert b"the filter command is in a temporary directory; it may disappear" in (
        status.stderr
    )


def test_command_with_spaces_is_quoted_and_works(sandbox: Sandbox) -> None:
    folder = sandbox.root / "my tools"
    launcher = write_launcher(folder)
    repo = sandbox.init_repo()
    command = installmod.quote_if_needed(str(launcher))
    assert command.startswith("'")
    assert_ok(install(sandbox, repo, "--command", command))
    assert sandbox.out("config", "filter.dotenvstripout.clean", cwd=repo) == command
    (repo / ".env").write_bytes(DOTENV)
    sandbox.git("add", ".env", cwd=repo)
    assert staged_blob(sandbox, repo) == STRIPPED


def test_failed_self_test_rolls_back(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    attributes = repo / ".git" / "info" / "attributes"
    attributes.parent.mkdir(parents=True, exist_ok=True)
    attributes.write_bytes(b"*.png binary\n")
    config = (repo / ".git" / "config").read_bytes()
    proc = install(sandbox, repo, "--command", "cat")
    assert_ok(proc, 3)
    assert b"self-test failed" in proc.stderr
    assert b"rolled back" in proc.stderr
    assert attributes.read_bytes() == b"*.png binary\n"
    assert (
        sandbox.git(
            "config", "--local", "--get-regexp", "^filter\\.", cwd=repo, check=False
        ).stdout
        == b""
    )
    assert (
        b"dotenvstripout" not in (repo / ".git" / "config").read_bytes()
        or (repo / ".git" / "config").read_bytes() == config
    )


writable_dirs_only = pytest.mark.skipif(
    hasattr(os, "geteuid") and os.geteuid() == 0, reason="root ignores permissions"
)


@writable_dirs_only
def test_install_names_the_attributes_file_it_cannot_write(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    info = repo / ".git" / "info"
    info.mkdir(exist_ok=True)
    info.chmod(0o555)
    try:
        proc = install(sandbox, repo, "--portable")
    finally:
        info.chmod(0o755)
    assert_ok(proc, 3)
    assert (
        b"cannot write %s: Permission denied" % str(info / "attributes").encode()
        in proc.stderr
    )
    assert b".tmp" not in proc.stderr
    assert b"rollback was incomplete" not in proc.stderr
    assert b"dotenvstripout" not in (repo / ".git" / "config").read_bytes()


@writable_dirs_only
def test_uninstall_reports_failures(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    assert_ok(install(sandbox, repo, "--portable"))
    info = repo / ".git" / "info"
    info.chmod(0o555)
    try:
        proc = sandbox.cli("uninstall", cwd=repo)
    finally:
        info.chmod(0o755)
    assert_ok(proc, 3)
    assert (
        b"cannot write %s: Permission denied" % str(info / "attributes").encode()
        in proc.stderr
    )
    # a stale lock makes `git config` fail: say so, do not claim success
    lock = repo / ".git" / "config.lock"
    lock.write_bytes(b"")
    try:
        proc = sandbox.cli("uninstall", cwd=repo)
    finally:
        lock.unlink()
    assert_ok(proc, 3)
    assert b"removed the dotenv-stripout block" in proc.stdout
    assert b"removed the filter driver" not in proc.stdout
    assert b"git config failed" in proc.stderr
    proc = sandbox.cli("uninstall", cwd=repo)
    assert_ok(proc)
    assert b"removed the filter driver" in proc.stdout


@writable_dirs_only
def test_uninstall_reports_an_unreadable_other_attributes_file(
    sandbox: Sandbox,
) -> None:
    repo = sandbox.init_repo()
    shared = repo / ".gitattributes"
    shared.write_bytes(b"")
    shared.chmod(0)
    try:
        proc = sandbox.cli("uninstall", "--local", cwd=repo)
    finally:
        shared.chmod(0o644)
    assert_ok(proc, 3)
    assert b"cannot read %s: Permission denied" % str(shared).encode() in proc.stderr
    assert b"nothing to uninstall" not in proc.stdout


# --- fail closed -----------------------------------------------------------------


def test_missing_filter_program_makes_git_add_fail(sandbox: Sandbox) -> None:
    folder = sandbox.root / "vanishing"
    launcher = write_launcher(folder)
    repo = sandbox.init_repo()
    assert_ok(install(sandbox, repo, "--command", str(launcher)))
    launcher.unlink()
    (repo / ".env").write_bytes(DOTENV)
    proc = sandbox.git("add", ".env", cwd=repo, check=False)
    assert proc.returncode == 128
    assert b"clean filter 'dotenvstripout' failed" in proc.stderr
    assert sandbox.git("ls-files", cwd=repo).stdout == b""
    status = sandbox.cli("status", cwd=repo)
    assert_ok(status, 1)
    assert b"cannot be found" in status.stderr


# --- half installs ---------------------------------------------------------------


HALF_INSTALL = b"\n" + BLOCK  # attributes, but no driver


def test_half_install_is_reported_and_uninstall_repairs_it(sandbox: Sandbox) -> None:
    sandbox.xdg_attributes.parent.mkdir(parents=True)
    sandbox.xdg_attributes.write_bytes(HALF_INSTALL)
    repo = sandbox.init_repo()
    (repo / ".env").write_bytes(DOTENV)
    # git commits the raw file: no driver is defined
    sandbox.git("add", ".env", cwd=repo)
    assert staged_blob(sandbox, repo) == DOTENV

    status = sandbox.cli("status", cwd=repo)
    assert_ok(status, 1)
    assert b"CRITICAL: half-installed" in status.stderr
    status = sandbox.cli("status", "--global", cwd=sandbox.root)
    assert_ok(status, 1)
    assert b"CRITICAL: half-installed" in status.stderr

    proc = sandbox.cli("uninstall", "--global", cwd=sandbox.root)
    assert_ok(proc)
    assert sandbox.xdg_attributes.read_bytes() == b""
    status = sandbox.cli("status", "--global", cwd=sandbox.root)
    assert_ok(status, 1)
    assert b"CRITICAL" not in status.stderr
    assert b"not installed" in status.stderr
    assert_ok(sandbox.cli("uninstall", "--global", cwd=sandbox.root))  # idempotent


def test_half_install_advice_names_where_the_attributes_come_from(
    sandbox: Sandbox,
) -> None:
    sandbox.xdg_attributes.parent.mkdir(parents=True)
    sandbox.xdg_attributes.write_bytes(HALF_INSTALL)
    repo = sandbox.init_repo()
    status = sandbox.cli("status", cwd=repo)
    assert_ok(status, 1)
    assert b"CRITICAL: half-installed" in status.stderr
    assert b"install --global" in status.stderr
    assert b"uninstall --global" in status.stderr
    assert str(sandbox.xdg_attributes).encode() in status.stderr
    sandbox.xdg_attributes.write_bytes(b"")
    # a clone of a --shared repository where nobody installed the driver
    clone = sandbox.root / "clone"
    sandbox.git("clone", "-q", str(_shared_origin(sandbox)), str(clone))
    status = sandbox.cli("status", cwd=clone)
    assert_ok(status, 1)
    assert b"CRITICAL: half-installed" in status.stderr
    assert b"this repository's .gitattributes" in status.stderr
    assert b"uninstall" not in status.stderr
    # a local block: local advice, as before
    (repo / ".git" / "info").mkdir(exist_ok=True)
    (repo / ".git" / "info" / "attributes").write_bytes(BLOCK)
    status = sandbox.cli("status", cwd=repo)
    assert b"(or `dotenv-stripout uninstall` to remove the attributes)" in status.stderr


def test_half_install_is_repaired_by_install(sandbox: Sandbox) -> None:
    sandbox.xdg_attributes.parent.mkdir(parents=True)
    sandbox.xdg_attributes.write_bytes(b"*.png binary\n" + HALF_INSTALL)
    assert_ok(install(sandbox, sandbox.root, "--global", "--portable"))
    assert sandbox.xdg_attributes.read_bytes() == b"*.png binary\n\n" + BLOCK
    repo = sandbox.init_repo()
    (repo / ".env").write_bytes(DOTENV)
    sandbox.git("add", ".env", cwd=repo)
    assert staged_blob(sandbox, repo) == STRIPPED


# --- unusual layouts -------------------------------------------------------------


def test_linked_worktree(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    (repo / "README").write_text("x")
    sandbox.commit(repo)
    worktree = sandbox.root / "worktree"
    sandbox.git("worktree", "add", "-q", str(worktree), cwd=repo)
    assert_ok(install(sandbox, worktree, "--portable"))
    assert (repo / ".git" / "info" / "attributes").read_bytes().endswith(BLOCK)
    assert not (
        repo / ".git" / "worktrees" / "worktree" / "info" / "attributes"
    ).exists()
    (worktree / ".env").write_bytes(DOTENV)
    sandbox.git("add", ".env", cwd=worktree)
    assert staged_blob(sandbox, worktree) == STRIPPED
    assert_ok(sandbox.cli("status", cwd=worktree))


def test_custom_attributes_file(sandbox: Sandbox) -> None:
    custom = sandbox.home / "my-attributes"
    custom.write_bytes(b"*.png binary\n")
    sandbox.git("config", "--global", "core.attributesFile", "~/my-attributes")
    assert_ok(install(sandbox, sandbox.root, "--global", "--portable"))
    assert custom.read_bytes() == b"*.png binary\n\n" + BLOCK
    assert not sandbox.xdg_attributes.exists()
    repo = sandbox.init_repo()
    (repo / ".env").write_bytes(DOTENV)
    sandbox.git("add", ".env", cwd=repo)
    assert staged_blob(sandbox, repo) == STRIPPED


def test_included_attributes_file_setting(sandbox: Sandbox) -> None:
    included = sandbox.home / "included.gitconfig"
    included.write_text("[core]\n\tattributesFile = ~/included-attributes\n")
    sandbox.git("config", "--global", "include.path", str(included))
    assert_ok(install(sandbox, sandbox.root, "--global", "--portable"))
    assert (sandbox.home / "included-attributes").read_bytes() == BLOCK
    assert not sandbox.xdg_attributes.exists()


def test_symlinked_attributes_file_stays_a_symlink(sandbox: Sandbox) -> None:
    dotfiles = sandbox.home / "dotfiles"
    dotfiles.mkdir()
    (dotfiles / "attributes").write_bytes(b"*.png binary\n")
    sandbox.xdg_attributes.parent.mkdir(parents=True)
    sandbox.xdg_attributes.symlink_to(dotfiles / "attributes")
    assert_ok(install(sandbox, sandbox.root, "--global", "--portable"))
    assert sandbox.xdg_attributes.is_symlink()
    assert (dotfiles / "attributes").read_bytes() == b"*.png binary\n\n" + BLOCK
    assert_ok(sandbox.cli("uninstall", "--global", cwd=sandbox.root))
    assert sandbox.xdg_attributes.is_symlink()
    assert (dotfiles / "attributes").read_bytes() == b"*.png binary\n"


TEMPLATES = (
    ".env.local.example",
    ".env.development.sample",
    "web/.env.production.template",
    ".env.dist",
    ".env.defaults",
    "example.env",
    "sample.env",
    "template.env",
)


def test_template_variants_keep_their_values(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    sample = b"NEXT_PUBLIC_SITE_URL=http://localhost:3000\nLOG_LEVEL=info\n"
    for name in TEMPLATES:
        stage_raw(sandbox, repo, name, sample)
    # nothing installed: check (the teammates' hook) passes
    assert_ok(sandbox.cli("check", cwd=repo))
    sandbox.git("commit", "-q", "--no-verify", "-m", "templates", cwd=repo)
    proc = sandbox.cli("install", "--portable", cwd=repo)
    err = proc.stderr.decode()
    assert proc.returncode == 0, err
    assert "renormalize" not in err and "HEAD already contains values" not in err
    for name in TEMPLATES:
        assert sandbox.out("check-attr", "filter", name, cwd=repo).endswith("unset")
        assert staged_blob(sandbox, repo, name) == sample
    (repo / ".env.local.example").write_bytes(sample + b"NEW=value\n")
    sandbox.git("add", ".env.local.example", cwd=repo)
    assert staged_blob(sandbox, repo, ".env.local.example") == sample + b"NEW=value\n"
    assert_ok(sandbox.cli("check", cwd=repo))


DOTENVX = b'#/---[DOTENV_PUBLIC_KEY]---/\nDOTENV_PUBLIC_KEY="03abcdef"\nAPI_KEY="encrypted:BFake=="\n'


def test_a_deliberate_env_exemption_is_not_a_missing_install(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    (repo / ".env").write_bytes(DOTENVX)
    sandbox.commit(repo)
    proc = install(sandbox, repo, "--portable")
    assert_ok(proc)
    # re-staging would strip the ciphertext, so install does not advise it
    assert b"--renormalize" not in proc.stderr
    info = repo / ".git" / "info" / "attributes"
    with info.open("ab") as handle:
        handle.write(b"/.env -filter\n")
    status = sandbox.cli("status", cwd=repo)
    assert_ok(status)
    assert b".env is exempt (-filter)" in status.stderr
    assert b"protected" in status.stdout
    (repo / ".env").write_bytes(DOTENVX + b'NEW="encrypted:BNew=="\n')
    sandbox.git("add", ".env", cwd=repo)
    assert staged_blob(sandbox, repo) == DOTENVX + b'NEW="encrypted:BNew=="\n'
    proc = sandbox.cli("check", "--require-filter", cwd=repo)
    assert_ok(proc)
    assert b"filter not installed" not in proc.stderr
    assert_ok(install(sandbox, repo, "--portable"))
    assert info.read_bytes().endswith(b"/.env -filter\n")  # kept after the block
    # but .env.local must still be filtered
    with info.open("ab") as handle:
        handle.write(b"/.env.local -filter\n")
    status = sandbox.cli("status", cwd=repo)
    assert_ok(status, 1)
    assert b"problem: .env is not assigned filter=dotenvstripout (it is -filter)" in (
        status.stderr
    )
    proc = sandbox.cli("check", "--require-filter", cwd=repo)
    assert_ok(proc, 1)
    assert b".env is not assigned filter=dotenvstripout (it is -filter)" in proc.stderr


def test_install_advises_restaging_values_in_the_index(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    (repo / ".env").write_bytes(DOTENV)
    (repo / "skipped.env").write_bytes(DOTENV)
    sandbox.commit(repo)  # committed with values before the filter existed
    sandbox.git("update-index", "--skip-worktree", "skipped.env", cwd=repo)
    proc = install(sandbox, repo, "--portable")
    assert_ok(proc)
    assert b"git add --renormalize -- .env\n" in proc.stderr
    assert b"HEAD already contains values" in proc.stderr
    assert b"rotate those secrets now" in proc.stderr
    assert staged_blob(sandbox, repo) == DOTENV  # install never touches the index
    sandbox.git("add", "--renormalize", "--", ".env", cwd=repo)
    assert staged_blob(sandbox, repo) == STRIPPED
    assert (repo / ".env").read_bytes() == DOTENV


@python_only
def test_install_does_not_advise_restaging_what_the_filter_refuses(
    sandbox: Sandbox, monkeypatch: pytest.MonkeyPatch
) -> None:
    repo = sandbox.init_repo()
    (repo / ".env").write_bytes(DOTENV * 4)
    (repo / "x.env").write_bytes(DOTENV)
    sandbox.commit(repo)
    monkeypatch.setattr(installmod.check, "MAX_BLOB", len(DOTENV) * 2)
    code, _, err = run_in_process(installmod.install, cwd=repo, portable=True)
    assert code == 0
    assert "git add --renormalize -- x.env\n" in err


def test_install_names_env_files_the_filter_does_not_reach(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    sandbox.git("config", "core.ignorecase", "false", cwd=repo)
    (repo / "Prod.ENV").write_bytes(b"K=\n")
    (repo / "x.env").write_bytes(b"K=\n")
    assert_ok(install(sandbox, repo, "--portable"))
    with (repo / ".git" / "info" / "attributes").open("ab") as handle:
        handle.write(b"/x.env filter=lfs\n")
    proc = install(sandbox, repo, "--portable")
    assert_ok(proc)
    assert b"keep their own filter attribute and are not stripped:\n    x.env:" in (
        proc.stdout
    )
    assert b"filter=lfs" in proc.stdout
    assert b"(letter case?)" in proc.stderr
    assert b"    Prod.ENV\n" in proc.stderr


def test_commit_with_pathspec_and_autocrlf(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    (repo / "README").write_text("x")
    sandbox.commit(repo)
    assert_ok(install(sandbox, repo, "--portable"))
    sandbox.git("config", "core.autocrlf", "true", cwd=repo)
    (repo / ".env").write_bytes(DOTENV.replace(b"\n", b"\r\n"))
    sandbox.git("add", "-N", ".env", cwd=repo)
    sandbox.git("commit", "-q", "-m", "env", "--", ".env", cwd=repo)
    assert sandbox.git("show", "HEAD:.env", cwd=repo).stdout == STRIPPED


# --- uninstall -------------------------------------------------------------------


def test_uninstall_local_and_idempotency(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    info = repo / ".git" / "info" / "attributes"
    info.parent.mkdir(parents=True, exist_ok=True)
    info.write_bytes(b"*.png binary\n")
    assert_ok(install(sandbox, repo, "--portable"))
    proc = sandbox.cli("uninstall", cwd=repo)
    assert_ok(proc)
    assert info.read_bytes() == b"*.png binary\n"
    assert b"dotenvstripout" not in (repo / ".git" / "config").read_bytes()
    proc = sandbox.cli("uninstall", cwd=repo)
    assert_ok(proc)
    assert b"nothing to uninstall" in proc.stdout


def test_uninstall_shared_keeps_driver_while_local_block_remains(
    sandbox: Sandbox,
) -> None:
    repo = sandbox.init_repo()
    assert_ok(install(sandbox, repo, "--portable"))
    assert_ok(install(sandbox, repo, "--shared", "--portable"))
    proc = sandbox.cli("uninstall", "--shared", cwd=repo)
    assert_ok(proc)
    assert not (repo / ".gitattributes").exists()
    assert b"kept the local filter driver" in proc.stdout
    assert (
        sandbox.out("config", "filter.dotenvstripout.clean", cwd=repo)
        == "dotenv-stripout"
    )
    assert_ok(sandbox.cli("uninstall", cwd=repo))
    assert (
        sandbox.git(
            "config", "filter.dotenvstripout.clean", cwd=repo, check=False
        ).returncode
        == 1
    )


# --- status ----------------------------------------------------------------------


def test_status_exit_codes(sandbox: Sandbox) -> None:
    outside = sandbox.root / "outside"
    outside.mkdir()
    assert_ok(sandbox.cli("status", cwd=outside), 3)
    repo = sandbox.init_repo()
    proc = sandbox.cli("status", cwd=repo)
    assert_ok(proc, 1)
    assert b"not installed" in proc.stderr
    assert_ok(install(sandbox, repo, "--portable"))
    proc = sandbox.cli("status", cwd=repo)
    assert_ok(proc)
    assert b"filter command: dotenv-stripout  (local config" in proc.stdout


def test_status_reports_a_local_command_shadowing_the_global_one(
    sandbox: Sandbox,
) -> None:
    assert_ok(install(sandbox, sandbox.root, "--global", "--portable"))
    repo = sandbox.init_repo()
    sandbox.git("config", "filter.dotenvstripout.clean", "cat", cwd=repo)
    proc = sandbox.cli("status", cwd=repo)
    assert_ok(proc, 1)
    assert b"overrides your global one" in proc.stderr
    assert b"probe failed" in proc.stderr


# --- check -----------------------------------------------------------------------


def stage_raw(box: Sandbox, repo: Path, path: str, content: bytes, env=None) -> None:  # type: ignore[no-untyped-def]
    """Stage ``content`` at ``path`` without any filter (as a teammate
    without the driver would)."""
    target = repo / path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(content)
    box.git("add", "--", path, cwd=repo, env=env)


def test_check_staged_reports_keys_and_lines_never_values(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    stage_raw(sandbox, repo, ".env", DOTENV)
    proc = sandbox.cli("check", cwd=repo)
    no_secret(proc.stdout, proc.stderr)
    assert_ok(proc, 1)
    assert proc.stdout.decode().splitlines() == [
        ".env:1: K has a value",
        ".env:2: TOKEN has a value",
        ".env:3: contains a private key block",
        ".env:6: commented-out OLD has a value",
    ]
    assert b"git add --renormalize -- .env" in proc.stderr
    # --staged is the default
    assert sandbox.cli("check", "--staged", cwd=repo).stdout == proc.stdout


def test_check_messages_for_every_kind(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    stage_raw(sandbox, repo, "app/.env.production", b"A=1\nB= \njunk " + SECRET + b"\n")
    proc = sandbox.cli("check", cwd=repo / "app")  # from a subdirectory
    no_secret(proc.stdout, proc.stderr)
    assert_ok(proc, 1)
    assert proc.stdout.decode().splitlines() == [
        "app/.env.production:1: A has a value",
        "app/.env.production:2: B has trailing whitespace",
        "app/.env.production:3: unrecognised line",
    ]


def test_check_passes_on_stripped_content(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    stage_raw(sandbox, repo, ".env", STRIPPED)
    proc = sandbox.cli("check", cwd=repo)
    assert_ok(proc)
    assert proc.stdout == b"" and proc.stderr == b""


def test_check_rev(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    stage_raw(sandbox, repo, ".env", DOTENV)
    sandbox.git("commit", "-q", "-m", "leak", cwd=repo)
    stage_raw(sandbox, repo, ".env", STRIPPED)
    assert_ok(sandbox.cli("check", cwd=repo))
    proc = sandbox.cli("check", "--rev", "HEAD", cwd=repo)
    no_secret(proc.stdout, proc.stderr)
    assert_ok(proc, 1)
    assert b".env:2: TOKEN has a value" in proc.stdout
    assert b"rotate" in proc.stderr
    sandbox.git("commit", "-q", "-m", "fix", cwd=repo)
    assert_ok(sandbox.cli("check", "--rev", "HEAD", cwd=repo))
    assert_ok(sandbox.cli("check", "--rev", "HEAD~1", cwd=repo), 1)
    assert_ok(sandbox.cli("check", "--rev", "no-such-rev", cwd=repo), 3)


def test_check_honours_git_index_file(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    stage_raw(sandbox, repo, ".env", STRIPPED)
    other = sandbox.root / "other-index"
    env = dict(os.environ, GIT_INDEX_FILE=str(other))
    stage_raw(sandbox, repo, ".env", DOTENV, env=env)
    assert_ok(sandbox.cli("check", cwd=repo))
    proc = sandbox.cli("check", cwd=repo, env=env)
    no_secret(proc.stdout, proc.stderr)
    assert_ok(proc, 1)


def check_hook(repo: Path, command: str) -> None:
    hook = repo / ".git" / "hooks" / "pre-commit"
    hook.parent.mkdir(parents=True, exist_ok=True)
    hook.write_text("#!/bin/sh\n%s\n" % command)
    hook.chmod(0o755)


def test_check_hook_that_changes_directory_reads_the_real_index(
    sandbox: Sandbox,
) -> None:
    repo = sandbox.init_repo()
    (repo / "frontend").mkdir()
    (repo / "frontend" / "a").write_text("x")
    sandbox.commit(repo)
    # husky's recipe for a project below the git root; a plain `git commit`
    # passes GIT_INDEX_FILE=.git/index (relative) to the hook
    check_hook(repo, "cd frontend && exec dotenv-stripout check")
    stage_raw(sandbox, repo, "frontend/.env", DOTENV)
    proc = sandbox.git("commit", "-q", "-m", "add env", cwd=repo, check=False)
    no_secret(proc.stdout, proc.stderr)
    assert proc.returncode == 1, proc.stderr
    assert b"frontend/.env:2: TOKEN has a value" in proc.stdout + proc.stderr
    assert sandbox.git("rev-list", "--count", "HEAD", cwd=repo).stdout.strip() == b"1"
    # the same check passes once the file is stripped
    stage_raw(sandbox, repo, "frontend/.env", STRIPPED)
    sandbox.git("commit", "-q", "-m", "add env", cwd=repo)


def test_check_refuses_a_missing_index_file(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    stage_raw(sandbox, repo, ".env", DOTENV)
    for value in (str(sandbox.root / "no-such-index"), ".git/no-such-index"):
        env = dict(os.environ, GIT_INDEX_FILE=value)
        proc = sandbox.cli("check", cwd=repo, env=env)
        assert_ok(proc, 3)
        assert b"which does not exist; refusing to check an empty index" in proc.stderr
    env = dict(os.environ, GIT_INDEX_FILE=".git/index")  # relative to the top
    (repo / "sub").mkdir()
    assert_ok(sandbox.cli("check", cwd=repo / "sub", env=env), 1)


def test_check_hook_under_literal_pathspecs(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    check_hook(repo, "exec dotenv-stripout check --staged")
    stage_raw(sandbox, repo, ".env", DOTENV)
    # Magit runs every git command with --literal-pathspecs
    proc = sandbox.git(
        "--literal-pathspecs", "commit", "-q", "-m", "a", cwd=repo, check=False
    )
    assert proc.returncode == 1, proc.stderr
    assert b".env:2: TOKEN has a value" in proc.stdout + proc.stderr
    assert (
        sandbox.git(
            "rev-parse", "-q", "--verify", "HEAD", cwd=repo, check=False
        ).returncode
        != 0
    )


@pytest.mark.parametrize(
    "variable",
    [
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ],
)
def test_check_ignores_global_pathspec_settings(
    sandbox: Sandbox, variable: str
) -> None:
    repo = sandbox.init_repo()
    paths = [".env", "deep/er/est/prod.env", "a b/c/.env.local", "Prod.ENV"]
    for path in paths:
        stage_raw(sandbox, repo, path, DOTENV)
    expected = sandbox.cli("check", cwd=repo)
    assert_ok(expected, 1)
    for path in paths:
        assert ("%s:2: TOKEN has a value" % path).encode() in expected.stdout
    proc = sandbox.cli("check", cwd=repo, env=dict(os.environ, **{variable: "1"}))
    assert_ok(proc, 1)
    assert proc.stdout == expected.stdout
    proc = install(sandbox, repo, "--portable", env=dict(os.environ, **{variable: "1"}))
    assert_ok(proc)
    for path in paths:
        assert ("    %s" % path).encode() in proc.stderr  # staged with values


def test_check_summary_matches_what_the_files_hold(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    stage_raw(
        sandbox,
        repo,
        "app.env",
        b"# passed through from the host (docker --env-file)\nAWS_PROFILE\nDATABASE_URL=\n",
    )
    proc = sandbox.cli("check", cwd=repo)
    assert_ok(proc, 1)
    assert b"app.env:2: unrecognised line" in proc.stdout
    assert (
        b"1 staged file holds values or unrecognised lines (shown by key and line"
        b" only)." in proc.stderr
    )
    sandbox.git("commit", "-q", "--no-verify", "-m", "a", cwd=repo)
    proc = sandbox.cli("check", "--rev", "HEAD", cwd=repo)
    assert_ok(proc, 1)
    assert (
        b"1 file holds values or unrecognised lines in HEAD. If any of them is a"
        b" secret, it is in git history: rotate it." in proc.stderr
    )
    stage_raw(sandbox, repo, "app.env", b"B=  \n")
    proc = sandbox.cli("check", cwd=repo)
    assert_ok(proc, 1)
    assert b"1 staged file holds only trailing whitespace (no values)." in proc.stderr
    sandbox.git("commit", "-q", "--no-verify", "-m", "b", cwd=repo)
    proc = sandbox.cli("check", "--rev", "HEAD", cwd=repo)
    assert_ok(proc, 1)
    assert b"1 file holds only trailing whitespace in HEAD (no values)." in proc.stderr
    assert b"rotate" not in proc.stderr


def test_check_advice_for_letter_case_variants(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    sandbox.git("config", "core.ignorecase", "false", cwd=repo)
    assert_ok(install(sandbox, repo, "--portable"))
    for path in (".ENV", "Prod.Env", "other.env"):
        stage_raw(sandbox, repo, path, DOTENV)
    sandbox.git("add", "--renormalize", "--", ".ENV", "Prod.Env", cwd=repo)
    proc = sandbox.cli("check", cwd=repo)
    assert_ok(proc, 1)
    err = proc.stderr.decode()
    assert "letter case?" in err
    assert "    .ENV\n" in err and "    Prod.Env\n" in err
    assert "git add --renormalize -- " not in err  # other.env is stripped by git
    # with nothing installed, a lower-case name gets the install advice
    plain = sandbox.init_repo("plain")
    stage_raw(sandbox, plain, ".env", DOTENV)
    proc = sandbox.cli("check", cwd=plain)
    assert b"git add --renormalize -- .env" in proc.stderr
    assert b"letter case" not in proc.stderr


def test_check_candidates(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    (repo / ".gitattributes").write_bytes(
        b"secrets/* filter=dotenvstripout\nopt-out.env -filter\nlfs.env filter=lfs\n"
    )
    sandbox.git("add", ".gitattributes", cwd=repo)
    values = b"A=" + SECRET + b"\n"
    for path in (
        "secrets/creds",  # selected by attribute: checked
        "Prod.ENV",  # name match, any case: checked
        ".env.example",  # exempt template: skipped
        "config.env.ts",  # exempt source file: skipped
        "opt-out.env",  # -filter: skipped
        "x.env.d/file",  # only the directory matches: skipped
        ".envrc",  # not a candidate name: skipped
        "lfs.env",  # another filter (no lfs driver here, so staged as is): skipped
    ):
        stage_raw(sandbox, repo, path, values)
    (repo / "link.env").symlink_to("secrets/creds")  # a symlink blob: skipped
    sandbox.git("add", "link.env", cwd=repo)
    proc = sandbox.cli("check", cwd=repo)
    no_secret(proc.stdout, proc.stderr)
    assert_ok(proc, 1)
    assert sorted(proc.stdout.decode().splitlines()) == [
        "Prod.ENV:1: A has a value",
        "secrets/creds:1: A has a value",
    ]


def test_check_require_filter(sandbox: Sandbox) -> None:
    repo = sandbox.init_repo()
    stage_raw(sandbox, repo, ".env", STRIPPED)
    proc = sandbox.cli("check", "--require-filter", cwd=repo)
    assert_ok(proc, 1)
    assert b"filter not installed" in proc.stderr
    assert_ok(install(sandbox, repo, "--portable"))
    assert_ok(sandbox.cli("check", "--require-filter", cwd=repo))


def test_check_outside_a_repository(sandbox: Sandbox) -> None:
    outside = sandbox.root / "outside"
    outside.mkdir()
    proc = sandbox.cli("check", cwd=outside)
    assert_ok(proc, 3)
    assert b"not inside a git work tree" in proc.stderr
