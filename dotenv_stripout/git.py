"""Run git, find the repository, and find the attribute files git reads."""

from __future__ import annotations

import contextlib
import fnmatch
import os
import re
import subprocess
import tempfile
from collections import namedtuple

MIN_VERSION = (2, 34)
DRIVER = "dotenvstripout"
SECTION = "filter." + DRIVER
PROBE_PATH = "dotenv-stripout-probe.env"

BLOCK_BEGIN = "# >>> dotenv-stripout (managed) >>>"
BLOCK_END = "# <<< dotenv-stripout <<<"
FILTER_PATTERNS = ("*.env", "*.env.*")
# Templates, encrypted files and source code named like env files are
# committed on purpose. `.env.sh` stays filtered: it is usually a dotenv file.
_TEMPLATES = ("example", "sample", "template")
_JS_EXTENSIONS = ("ts", "js", "mjs", "cjs", "tsx", "mts", "cts")
_SOURCE_EXTENSIONS = _JS_EXTENSIONS + ("py", "rb", "php", "go", "rs", "java", "kt")
EXEMPT_PATTERNS = (
    *["*.env.%s" % word for word in _TEMPLATES],
    *["*.env.*.%s" % word for word in _TEMPLATES],
    "*.env.dist",
    "*.env.defaults",
    *["%s.env" % word for word in _TEMPLATES],
    "*.env.vault",
    "*.enc.env",
    "*.sops.env",
    *["*.env.%s" % extension for extension in _SOURCE_EXTENSIONS],
)

# Variables that point git at a particular repository or index.
_REPO_ENV = (
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
)

# Absolute paths. In a linked worktree git_dir is .git/worktrees/<id>, and
# common_dir is where config and info/attributes live.
Repo = namedtuple("Repo", "toplevel git_dir common_dir")

Outside = namedtuple("Outside", "path env")
ConfigValue = namedtuple("ConfigValue", "scope origin value")


def block_lines() -> list[str]:
    # No comments inside the block: git rejects them on attribute lines.
    return (
        [BLOCK_BEGIN]
        + ["%s filter=%s" % (pattern, DRIVER) for pattern in FILTER_PATTERNS]
        + ["%s -filter" % pattern for pattern in EXEMPT_PATTERNS]
        + [BLOCK_END]
    )


class GitError(Exception):
    """An environment problem: git missing, too old or failing, a file error,
    or no executable to record (exit code 3)."""

    exit_code = 3


class NotARepository(GitError):
    pass


def _decode(data: bytes) -> str:
    return data.decode("utf-8", "replace")


def run(
    args: list[str],
    cwd: str | None = None,
    input: bytes | None = None,
    env: dict[str, str] | None = None,
    check: bool = True,
) -> subprocess.CompletedProcess:
    # LC_ALL=C keeps git's messages untranslated, so they can be matched.
    environment = dict(os.environ if env is None else env, LC_ALL="C")
    try:
        # Without input, stdin is /dev/null so git never waits on a terminal.
        proc = subprocess.run(
            ["git", *args],
            cwd=cwd,
            input=input,
            stdin=subprocess.DEVNULL if input is None else None,
            env=environment,
            capture_output=True,
            check=False,
        )
    except FileNotFoundError:
        raise GitError("git is not installed, or it is not on PATH") from None
    except OSError as error:
        raise GitError("could not run git: %s" % (error.strerror or error)) from None
    if check and proc.returncode != 0:
        raise GitError(describe_failure(args, proc))
    return proc


def _subcommand(args: list[str]) -> str | None:
    words = iter(args)
    for word in words:
        if word == "-c":
            next(words, None)
        elif not word.startswith("-"):
            return word
    return None


def describe_failure(args: list[str], proc: subprocess.CompletedProcess) -> str:
    subcommand = _subcommand(args)
    command = "git" if subcommand is None else "git " + subcommand
    message = _decode(proc.stderr or b"").strip()
    if message:
        return "%s failed: %s" % (command, message)
    return "%s failed with exit code %d" % (command, proc.returncode)


def output(args: list[str], cwd: str | None = None) -> str:
    return _decode(run(args, cwd=cwd).stdout).rstrip("\n")


_version = None


def version() -> tuple[int, ...]:
    global _version
    if _version is None:
        _version = parse_version(output(["--version"]))
    return _version


def parse_version(text: str) -> tuple[int, ...]:
    """Parse ``git version 2.39.3 (Apple Git-146)`` or ``2.43.0.windows.1``."""
    words = text.split()
    numbers = []
    word = words[2] if len(words) > 2 else ""
    for part in word.split(".")[:3]:
        digits = re.match(r"\d+", part)
        if not digits:
            break
        numbers.append(int(digits.group()))
    return tuple(numbers) or (0,)


def require_version() -> tuple[int, ...]:
    found = version()
    if found < MIN_VERSION:
        raise GitError(
            "git %s or later is required (found %s)"
            % (".".join(map(str, MIN_VERSION)), ".".join(map(str, found)))
        )
    return found


def find_repo(cwd: str | None = None) -> Repo | None:
    """The work tree containing ``cwd``, or None (no repository, a bare one,
    or inside .git). Raises GitError when git refuses the repository."""
    proc = run(
        [
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-dir",
            "--git-common-dir",
        ],
        cwd=cwd,
        check=False,
    )
    if proc.returncode == 0:
        # Split at LF only: a path may hold other line separators.
        lines = os.fsdecode(proc.stdout).split("\n")
        if len(lines) < 3:
            return None
        return Repo(*(os.path.normpath(line) for line in lines[:3]))
    if run(["rev-parse", "--git-dir"], cwd=cwd, check=False).returncode == 0:
        return None  # a repository, but no work tree here
    # No exit status tells "no repository" from "refused" (e.g. dubious ownership).
    if b"not a git repository" in proc.stderr:
        return None
    raise GitError(describe_failure(["rev-parse"], proc))


def require_repo(cwd: str | None = None) -> Repo:
    repo = find_repo(cwd)
    if repo is None:
        raise NotARepository("not inside a git work tree")
    return repo


@contextlib.contextmanager
def outside_repo():
    """An empty directory where only global and system git config applies."""
    with tempfile.TemporaryDirectory(prefix="dotenv-stripout-") as tmp:
        path = os.path.join(tmp, "empty")
        os.mkdir(path)
        env = {k: v for k, v in os.environ.items() if k not in _REPO_ENV}
        env["GIT_CEILING_DIRECTORIES"] = tmp
        yield Outside(path, env)


def local_attributes_path(repo: Repo) -> str:
    """$GIT_COMMON_DIR/info/attributes, which git reads in worktrees too."""
    path = output(
        ["rev-parse", "--path-format=absolute", "--git-path", "info/attributes"],
        cwd=repo.toplevel,
    )
    return os.path.normpath(os.path.join(repo.toplevel, path))


def shared_attributes_path(repo: Repo) -> str:
    return os.path.join(repo.toplevel, ".gitattributes")


def xdg_attributes_path() -> str:
    home = os.path.expanduser("~")
    config = os.environ.get("XDG_CONFIG_HOME") or os.path.join(home, ".config")
    return os.path.join(config, "git", "attributes")


def global_attributes_path(cwd: str | None = None) -> str:
    """The per-user attributes file (never ~/.gitconfig). With ``cwd`` None, as
    seen outside any repository; else with that repository's config applied."""
    if cwd is None:
        with outside_repo() as outside:
            return _attributes_file(outside.path, outside.env, ["--global"])
    return _attributes_file(cwd, None, [])


def _printed_path(proc: subprocess.CompletedProcess, cwd: str) -> str | None:
    path = os.fsdecode(proc.stdout).rstrip("\n")
    if proc.returncode == 0 and path:
        return os.path.normpath(os.path.join(cwd, os.path.expanduser(path)))
    return None


def _attributes_file(cwd: str, env: dict[str, str] | None, scope: list[str]) -> str:
    if version() >= (2, 42):
        proc = run(["var", "GIT_ATTR_GLOBAL"], cwd=cwd, env=env, check=False)
        path = _printed_path(proc, cwd)
        if path:
            return path
    args = ["config", *scope, "--includes", "--path", "--get", "core.attributesFile"]
    proc = run(args, cwd=cwd, env=env, check=False)
    path = _printed_path(proc, cwd)
    if path:
        return path
    if proc.returncode not in (0, 1):
        raise GitError(describe_failure(args, proc))
    return xdg_attributes_path()


def _records(data: bytes) -> list[list[bytes]]:
    """Split git's -z output into records of three fields."""
    fields = data.split(b"\0")
    return [fields[i : i + 3] for i in range(0, len(fields) - 2, 3)]


def config_values(
    key: str, cwd: str | None = None, env: dict[str, str] | None = None
) -> list[ConfigValue]:
    """Every value of ``key`` in effect, last one wins."""
    args = ["config", "--show-scope", "--show-origin", "-z", "--get-all", key]
    proc = run(args, cwd=cwd, env=env, check=False)
    if proc.returncode == 1:
        return []
    if proc.returncode != 0:
        raise GitError(describe_failure(args, proc))
    return [
        ConfigValue(_decode(where), os.fsdecode(origin), _decode(value))
        for where, origin, value in _records(proc.stdout)
    ]


def config_get(
    key: str, cwd: str | None = None, env: dict[str, str] | None = None
) -> str | None:
    values = config_values(key, cwd=cwd, env=env)
    return values[-1].value if values else None


def parse_bool(value: str | None) -> bool | None:
    """git's boolean syntax; None for unset or unparseable values."""
    if value is None:
        return None
    lowered = value.strip().lower()
    if lowered in ("true", "yes", "on", "1", ""):
        return True
    if lowered in ("false", "no", "off", "0"):
        return False
    return None


def check_attr(
    paths: list[bytes],
    cwd: str,
    env: dict[str, str] | None = None,
    extra=(),
) -> dict[bytes, str]:
    """The ``filter`` attribute of each path (relative to ``cwd``):
    "unspecified", "unset", "set" or the driver name."""
    if not paths:
        return {}
    args = ["check-attr", *extra, "--stdin", "-z", "filter"]
    proc = run(args, cwd=cwd, env=env, input=b"\0".join(paths) + b"\0")
    return {path: _decode(value) for path, _, value in _records(proc.stdout)}


def read_blobs(shas: list[str], cwd: str) -> dict[str, bytes | None]:
    """Blob contents from one ``git cat-file --batch`` (None if missing)."""
    unique = list(dict.fromkeys(shas))
    if not unique:
        return {}
    proc = run(
        ["cat-file", "--batch"],
        cwd=cwd,
        input="".join(sha + "\n" for sha in unique).encode("ascii"),
    )
    data, pos, blobs = proc.stdout, 0, {}
    for sha in unique:
        eol = data.index(b"\n", pos)
        header = data[pos:eol].split()
        pos = eol + 1
        if len(header) < 3 or header[1] == b"missing":
            blobs[sha] = None
            continue
        size = int(header[2])
        blobs[sha] = data[pos : pos + size] if header[1] == b"blob" else None
        pos += size + 1
    return blobs


def hash_object(
    data: bytes,
    cwd: str,
    env: dict[str, str] | None = None,
    path: str | None = None,
) -> subprocess.CompletedProcess:
    """``git hash-object``, with the filters for ``path``, or none if None."""
    option = "--path=" + path if path is not None else "--no-filters"
    return run(
        ["hash-object", option, "--stdin"], cwd=cwd, env=env, input=data, check=False
    )


def basename(path: bytes) -> str:
    return os.fsdecode(path.rsplit(b"/", 1)[-1])


def matches_exactly(name: str, patterns: tuple[str, ...]) -> bool:
    """Case-sensitive, as git matches attributes when core.ignorecase is false."""
    return any(fnmatch.fnmatchcase(name, pattern) for pattern in patterns)


def matches(name: str, patterns: tuple[str, ...]) -> bool:
    """Case-insensitive, so that it errs towards more candidates."""
    lowered = name.lower()
    return any(fnmatch.fnmatchcase(lowered, pattern.lower()) for pattern in patterns)


def is_candidate_name(name: str) -> bool:
    """Would the managed block filter a file with this name?"""
    return matches(name, FILTER_PATTERNS) and not matches(name, EXEMPT_PATTERNS)
