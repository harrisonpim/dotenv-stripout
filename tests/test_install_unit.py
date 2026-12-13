"""Unit tests for install's building blocks: the recorded command and its
quoting, the managed attribute block, and atomic writes.

The ``sandbox`` fixture keeps HOME, XDG_CONFIG_HOME and GIT_CONFIG_GLOBAL
inside a temporary directory, so these tests never see real files.
"""

from __future__ import annotations

import os
import stat
from pathlib import Path
from typing import Optional

import pytest
from helpers_git import BIN, Sandbox, make_sandbox

from dotenv_stripout import check, git
from dotenv_stripout import install as inst

BLOCK = ("\n".join(git.block_lines()) + "\n").encode()
posix_only = pytest.mark.skipif(os.name == "nt", reason="POSIX paths and modes")
pytestmark = pytest.mark.skipif(bool(BIN), reason="unit tests of the Python code")


@pytest.fixture(autouse=True)
def sandbox(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Sandbox:
    return make_sandbox(tmp_path, monkeypatch)


# --- quoting -----------------------------------------------------------------------


@pytest.mark.parametrize(
    "text, expected",
    [
        ("/usr/local/bin/dotenv-stripout", "/usr/local/bin/dotenv-stripout"),
        ("C:/Users/me/bin/dotenv-stripout.exe", "C:/Users/me/bin/dotenv-stripout.exe"),
        ("/Users/John Doe/bin/x", "'/Users/John Doe/bin/x'"),
        ("/home/o'brien/bin/x", "'/home/o'\\''brien/bin/x'"),
        ("/opt/a$b/x", "'/opt/a$b/x'"),
        ("/opt/a~b/x", "'/opt/a~b/x'"),
        ("/opt/a=b/x", "'/opt/a=b/x'"),
        ("/opt/a%b/x", "'/opt/a%b/x'"),
        ("/opt/a#b/x", "'/opt/a#b/x'"),
        ("/opt/wow!/x", "/opt/wow!/x"),  # `!` alone is not a git metacharacter
        ("/opt/wow! x/y", "'/opt/wow'\\!' x/y'"),
    ],
)
def test_quote_if_needed_follows_git(text: str, expected: str) -> None:
    assert inst.quote_if_needed(text) == expected


def test_every_git_metacharacter_forces_quoting() -> None:
    for char in "|&;<>()$`\\\"' \t\n*?[#~=%":
        assert inst.needs_quoting("/a%sb" % char), repr(char)
    assert not inst.needs_quoting("/opt/homebrew/bin/dotenv-stripout")


@posix_only
def test_quoted_command_round_trips_through_sh() -> None:
    import subprocess

    for text in ["/Users/John Doe/x", "/a'b/c", "/a!b c", "/a$HOME`x`/c", "/a\\b c"]:
        quoted = inst.sq_quote(text)
        proc = subprocess.run(
            ["sh", "-c", "printf %s " + quoted], stdout=subprocess.PIPE, check=False
        )
        assert proc.stdout.decode() == text


# --- which command gets recorded ---------------------------------------------------


def no_which(name: str) -> Optional[str]:
    return None


def test_command_is_recorded_verbatim() -> None:
    assert inst.choose_command(command="/x/y --flag") == "/x/y --flag"
    with pytest.raises(inst.Refused):
        inst.choose_command(command="  ")


def test_portable_records_the_bare_name() -> None:
    assert inst.choose_command(portable=True) == "dotenv-stripout"


@posix_only
def test_default_records_the_path_found_on_path() -> None:
    recorded = inst.choose_command(
        argv0="/usr/bin/pytest", which=lambda n: "/home/me/.local/bin/" + n
    )
    assert recorded == "/home/me/.local/bin/dotenv-stripout"


@posix_only
def test_default_quotes_paths_with_metacharacters() -> None:
    recorded = inst.choose_command(
        argv0="/usr/bin/pytest", which=lambda n: "/Users/John Doe/.local/bin/" + n
    )
    assert recorded == "'/Users/John Doe/.local/bin/dotenv-stripout'"


def _script(path: Path) -> Path:
    path.parent.mkdir(parents=True)
    path.write_text("#!/bin/sh\n")
    path.chmod(0o755)
    return path


@posix_only
def test_default_falls_back_to_the_running_console_script(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _script(tmp_path / "venv" / "bin" / "dotenv-stripout")
    monkeypatch.chdir(tmp_path)

    def on_path(name: str) -> str:
        return "/usr/local/bin/" + name

    # a stable install on PATH wins over a uvx or unactivated venv script
    argv0 = "venv/bin/dotenv-stripout"
    assert inst.choose_command(argv0=argv0, which=on_path) == on_path("dotenv-stripout")
    recorded = inst.choose_command(argv0=argv0, which=no_which)
    assert recorded == inst.quote_if_needed(os.path.abspath(argv0))
    # `python -m dotenv_stripout` is not a console script
    main = str(tmp_path / "dotenv_stripout" / "__main__.py")
    with pytest.raises(git.GitError):
        inst.choose_command(argv0=main, which=no_which)


@posix_only
def test_default_keeps_a_symlink_as_is(tmp_path: Path) -> None:
    real = _script(tmp_path / "real" / "dotenv-stripout")
    link = tmp_path / "links" / "dotenv-stripout"
    link.parent.mkdir()
    link.symlink_to(real)
    recorded = inst.choose_command(argv0=str(link), which=no_which)
    assert recorded == inst.quote_if_needed(str(link))


@posix_only
def test_windows_launcher_argv0_without_exe(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    exe = _script(tmp_path / "Scripts" / "dotenv-stripout.exe")
    monkeypatch.setattr(os, "name", "nt")
    recorded = inst._running_script(str(exe)[: -len(".exe")])
    assert recorded == str(exe)


def test_default_without_an_executable_is_an_environment_error() -> None:
    with pytest.raises(git.GitError) as error:
        inst.choose_command(argv0="/usr/bin/pytest", which=no_which)
    assert error.value.exit_code == 3
    assert "--command CMD" in str(error.value)


# status warns about a filter command in a location that can disappear.


@pytest.mark.parametrize(
    "path, reason",
    [
        ("/home/me/.cache/uv/archive-v0/abc123/bin/dotenv-stripout", "uv"),
        ("/home/me/.cache/uv/builds-v0/.tmpXYZ/bin/dotenv-stripout", "uv"),
        (
            "C:\\Users\\me\\AppData\\Local\\uv\\cache\\archive-v0\\x\\Scripts\\dotenv-stripout.exe",
            "uv",
        ),
        ("/home/me/.npm/_npx/1a2b/node_modules/.bin/dotenv-stripout", "npx"),
        ("/home/me/.local/pipx/.cache/0123abcd/bin/dotenv-stripout", "pipx"),
        ("/home/me/.cache/pipx/0123abcd/bin/dotenv-stripout", "pipx"),
        ("/Users/me/Library/Caches/pipx/0123abcd/bin/dotenv-stripout", "pipx"),
        ("/home/me/.local/share/mise/shims/dotenv-stripout", "mise"),
        (
            "/home/me/.local/share/mise/installs/python/3.12.1/bin/dotenv-stripout",
            "mise",
        ),
        ("/home/me/.asdf/shims/dotenv-stripout", "asdf"),
        ("/home/me/.asdf/installs/python/3.12.1/bin/dotenv-stripout", "asdf"),
        ("/home/me/.pyenv/shims/dotenv-stripout", "pyenv"),
        ("/nix/store/abc-dotenv-stripout-0.2.0/bin/dotenv-stripout", "Nix"),
        ("/opt/homebrew/Cellar/dotenv-stripout/0.2.0/bin/dotenv-stripout", "Cellar"),
        ("/tmp/x/bin/dotenv-stripout", "temporary"),
    ],
)
def test_temporary_locations(path: str, reason: str) -> None:
    if path.startswith("/tmp") and os.name == "nt":
        pytest.skip("POSIX temporary directory")
    found = inst.temporary_location(path, {})
    assert found is not None and reason in found


def test_uv_cache_dir_and_tmpdir_variables(tmp_path: Path) -> None:
    cache = tmp_path / "custom-cache"
    assert inst.temporary_location(
        str(cache / "x" / "bin" / "d"), {"UV_CACHE_DIR": str(cache)}
    )
    temp = tmp_path / "my-temp"
    assert (
        inst.temporary_location(str(temp / "bin" / "d"), {"TMPDIR": str(temp)})
        == "a temporary directory"
    )


@pytest.mark.parametrize(
    "path",
    [
        "/usr/local/bin/dotenv-stripout",
        "/opt/homebrew/bin/dotenv-stripout",
        "/home/me/.local/bin/dotenv-stripout",
        "/home/me/.local/share/uv/tools/dotenv-stripout/bin/dotenv-stripout",
        "/home/me/.local/share/pipx/venvs/dotenv-stripout/bin/dotenv-stripout",
        "/home/me/project/.venv/bin/dotenv-stripout",
        "/home/me/.nix-profile/bin/dotenv-stripout",
    ],
)
def test_stable_locations(path: str) -> None:
    assert inst.temporary_location(path, {}) is None


def test_windows_paths_in_caches() -> None:
    for path in (
        "C:\\Users\\me\\AppData\\Local\\npm-cache\\_npx\\1a\\node_modules\\.bin\\dotenv-stripout.cmd",
        "C:\\Users\\me\\AppData\\Local\\pipx\\pipx\\.cache\\0a1b\\Scripts\\dotenv-stripout.exe",
        "C:\\Users\\me\\AppData\\Local\\mise\\shims\\dotenv-stripout.exe",
    ):
        assert inst.temporary_location(path, {}) is not None, path


@pytest.mark.parametrize(
    "command, program",
    [
        ("/usr/local/bin/dotenv-stripout", "/usr/local/bin/dotenv-stripout"),
        ("dotenv-stripout", "dotenv-stripout"),
        (
            "'/Users/John Doe/bin/dotenv-stripout'",
            "/Users/John Doe/bin/dotenv-stripout",
        ),
        ('"/usr/bin/python3" -I -m dotenv_stripout clean', "/usr/bin/python3"),
        ("FOO=1 dotenv-stripout clean", "dotenv-stripout"),
        ("'unterminated", None),
    ],
)
def test_command_program(command: str, program: Optional[str]) -> None:
    assert inst.command_program(command) == program


# --- the managed block -----------------------------------------------------------


def test_block_has_one_pattern_per_line_and_no_inline_comments() -> None:
    lines = git.block_lines()
    assert lines[0] == "# >>> dotenv-stripout (managed) >>>"
    assert lines[-1] == "# <<< dotenv-stripout <<<"
    assert lines[1:3] == [
        "*.env filter=dotenvstripout",
        "*.env.* filter=dotenvstripout",
    ]
    for line in lines[1:-1]:
        assert "#" not in line
        _, attribute = line.split(" ")
        assert attribute in ("filter=dotenvstripout", "-filter")
    assert "*.env.sh -filter" not in lines
    # templates first, in this order
    assert lines[3:14] == [
        "*.env.example -filter",
        "*.env.sample -filter",
        "*.env.template -filter",
        "*.env.*.example -filter",
        "*.env.*.sample -filter",
        "*.env.*.template -filter",
        "*.env.dist -filter",
        "*.env.defaults -filter",
        "example.env -filter",
        "sample.env -filter",
        "template.env -filter",
    ]
    extensions = ["ts", "js", "mjs", "cjs", "tsx", "mts", "cts"]
    extensions += ["py", "rb", "php", "go", "rs", "java", "kt"]
    for extension in extensions:
        assert "*.env.%s -filter" % extension in lines


@pytest.mark.parametrize(
    "name, candidate",
    [
        (".env", True),
        ("prod.env", True),
        (".env.local", True),
        (".env.production.local", True),
        (".env.sh", True),
        ("Prod.ENV", True),
        (".env.example", False),
        (".env.sample", False),
        (".env.template", False),
        (".env.local.example", False),
        (".env.development.sample", False),
        (".env.production.template", False),
        (".env.dist", False),
        ("app.env.dist", False),
        (".env.defaults", False),
        ("example.env", False),
        ("sample.env", False),
        ("template.env", False),
        (".env.example.local", True),
        ("my-example.env", True),
        (".env.vault", False),
        ("secrets.enc.env", False),
        ("secrets.sops.env", False),
        ("config.env.ts", False),
        ("settings.env.py", False),
        (".envrc", False),
        ("env", False),
        (".environment", False),
    ],
)
def test_candidate_names(name: str, candidate: bool) -> None:
    assert git.is_candidate_name(name) is candidate


@pytest.mark.parametrize(
    "before, after",
    [
        (None, BLOCK),
        (b"", BLOCK),
        (b"*.png binary\n", b"*.png binary\n\n" + BLOCK),
        (b"*.png binary", b"*.png binary\n\n" + BLOCK),
        (b"*.png binary\n\n", b"*.png binary\n\n" + BLOCK),
        # an existing (possibly outdated) block is replaced where it stands
        (
            b"a\n\n# >>> dotenv-stripout (managed) >>>\n*.env filter=dotenvstripout\n# <<< dotenv-stripout <<<\nsecret.env -filter\n",
            b"a\n\n" + BLOCK + b"secret.env -filter\n",
        ),
        # a block missing its end marker
        (
            b"a\n\n# >>> dotenv-stripout (managed) >>>\n*.env filter=dotenvstripout\nb\n",
            b"a\n\n" + BLOCK + b"b\n",
        ),
    ],
)
def test_with_block(before: Optional[bytes], after: bytes) -> None:
    assert inst.with_block(before) == after
    assert inst.with_block(after) == after  # idempotent


def test_with_block_keeps_crlf() -> None:
    result = inst.with_block(b"*.png binary\r\n")
    assert result == b"*.png binary\r\n\r\n" + BLOCK.replace(b"\n", b"\r\n")
    assert inst.with_block(result) == result


@pytest.mark.parametrize(
    "content",
    [b"", b"*.png binary\n", b"a\nb\n", b"x\n\n# comment\n*.txt text\n", b"no newline"],
)
def test_without_block_undoes_with_block(content: bytes) -> None:
    # (a last line without a newline gains one)
    expected = content + b"\n" if content and not content.endswith(b"\n") else content
    assert inst.without_block(inst.with_block(content)) == expected


def test_has_block() -> None:
    assert inst.has_block(BLOCK)
    assert inst.has_block(b"*.png binary\n\n" + BLOCK)
    assert not inst.has_block(b"*.env filter=dotenvstripout\n")
    assert not inst.has_block(None)


# --- atomic writes ---------------------------------------------------------------


@posix_only
def test_atomic_write_follows_symlinks_and_keeps_the_mode(tmp_path: Path) -> None:
    target = tmp_path / "dotfiles" / "attributes"
    target.parent.mkdir()
    target.write_bytes(b"old\n")
    target.chmod(0o640)
    link = tmp_path / "config" / "git" / "attributes"
    link.parent.mkdir(parents=True)
    link.symlink_to(target)
    inst.atomic_write(str(link), b"new\n")
    assert link.is_symlink()
    assert target.read_bytes() == b"new\n"
    assert stat.S_IMODE(target.stat().st_mode) == 0o640
    assert sorted(os.listdir(str(target.parent))) == [
        "attributes"
    ]  # no temp files left


def test_atomic_write_creates_parent_directories(tmp_path: Path) -> None:
    path = tmp_path / "a" / "b" / "attributes"
    inst.atomic_write(str(path), b"x\n")
    assert path.read_bytes() == b"x\n"


# --- small helpers -----------------------------------------------------------------


@pytest.mark.parametrize(
    "text, version",
    [
        ("git version 2.47.0", (2, 47, 0)),
        ("git version 2.39.3 (Apple Git-146)", (2, 39, 3)),
        ("git version 2.43.0.windows.1", (2, 43, 0)),
        ("git version 2.34.1", (2, 34, 1)),
        ("git version 3.0.0-rc1", (3, 0, 0)),
        ("garbage", (0,)),
    ],
)
def test_parse_version(text: str, version: tuple) -> None:
    assert git.parse_version(text) == version


@pytest.mark.parametrize(
    "path, shown",
    [
        (b".env", ".env"),
        (b"dir/caf\xc3\xa9.env", "dir/caf\u00e9.env"),
        (b"a\nb.env", '"a\\nb.env"'),
        (b'q"uote.env', '"q\\"uote.env"'),
        (b"bad\xff.env", '"bad\\\\xff.env"'),
    ],
)
def test_display_path(path: bytes, shown: str) -> None:
    assert check.display_path(path) == shown


def test_parse_bool() -> None:
    for value in ("true", "yes", "on", "1", "TRUE", ""):
        assert git.parse_bool(value) is True
    for value in ("false", "no", "off", "0"):
        assert git.parse_bool(value) is False
    assert git.parse_bool(None) is None
    assert git.parse_bool("maybe") is None


def test_xdg_attributes_path(monkeypatch: pytest.MonkeyPatch, sandbox: Sandbox) -> None:
    assert git.xdg_attributes_path() == str(sandbox.xdg / "git" / "attributes")
    monkeypatch.setenv("XDG_CONFIG_HOME", "")
    assert git.xdg_attributes_path() == os.path.join(
        str(sandbox.home), ".config", "git", "attributes"
    )


def test_global_attributes_path_is_never_gitconfig(
    sandbox: Sandbox, monkeypatch: pytest.MonkeyPatch
) -> None:
    path = git.global_attributes_path()
    assert path == str(sandbox.xdg_attributes)
    # also on git older than 2.42 (no `git var GIT_ATTR_GLOBAL`)
    monkeypatch.setattr(git, "_version", (2, 34, 0))
    assert git.global_attributes_path() == str(sandbox.xdg_attributes)
    sandbox.git("config", "--global", "core.attributesFile", "~/custom")
    assert git.global_attributes_path() == str(sandbox.home / "custom")
