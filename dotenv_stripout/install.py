"""install, uninstall and status: wire the filter into git safely."""

from __future__ import annotations

import contextlib
import os
import re
import shlex
import shutil
import stat
import sys
import tempfile
from collections import namedtuple

from . import check, git
from .git import GitError

BARE_COMMAND = "dotenv-stripout"
DRIVER_KEYS = ("clean", "smudge", "required")
BLOCK = tuple(line.encode() for line in git.block_lines())
# git runs a filter command through sh if it holds any of these
# (run-command.c); otherwise it execs it directly.
GIT_SHELL_META = "|&;<>()$`\\\"' \t\n*?[#~=%"
DOTENVX_MARKER = b"DOTENV_PUBLIC_KEY"
DRIVER_ONLY = "driver-only"  # no scope flag, and .gitattributes has the block
NOT_A_REPO = "not inside a git work tree (run this in a repository, or use --global)"

Diagnosis = namedtuple("Diagnosis", "protected lines warnings problems")
FileWrite = namedtuple("FileWrite", "path old new")


class Refused(Exception):
    """install will not proceed (exit code 1)."""


class _NotInstalling(Exception):
    """--if-repo found nothing to install into (exit code 0)."""


class _Output:
    def __init__(self, out, err) -> None:
        self.out = out or sys.stdout
        self.err = err or sys.stderr

    def info(self, text: str) -> None:
        check.emit(self.out, text)

    def error(self, text: str) -> None:
        check.emit(self.err, text)

    def warn(self, text: str, paths=()) -> None:
        self.error("warning: " + text)
        for path in paths:
            self.error("    " + check.display_path(path))


def _os_error(action: str, path: str, error: OSError) -> GitError:
    return GitError("cannot %s %s: %s" % (action, path, error.strerror or error))


# --- which command gets recorded ---------------------------------------------


def needs_quoting(text: str) -> bool:
    return any(char in GIT_SHELL_META for char in text)


def sq_quote(text: str) -> str:
    """Quote for sh the way git's sq_quote_buf does."""
    return "'" + text.replace("'", "'\\''").replace("!", "'\\!'") + "'"


def quote_if_needed(text: str) -> str:
    return sq_quote(text) if needs_quoting(text) else text


def _executable(path: str) -> bool:
    return os.path.isfile(path) and os.access(path, os.X_OK)


def choose_command(
    command: str | None = None,
    portable: bool = False,
    argv0: str | None = None,
    which=shutil.which,
) -> str:
    """The clean command to record: CMD as given, the bare name, or the
    absolute path of the executable on PATH (else the running one)."""
    if command is not None:
        if not command.strip():
            raise Refused("--command must not be empty")
        return command
    if portable:
        return BARE_COMMAND
    argv0 = sys.argv[0] if argv0 is None else argv0
    path = which(BARE_COMMAND) or _running_script(argv0)
    if not path:
        raise GitError(
            "cannot find the `dotenv-stripout` executable to record as the filter"
            " command; pass --command CMD with a command that runs it"
        )
    return quote_if_needed(os.path.abspath(path))


def _running_script(argv0: str) -> str | None:
    # `python -m dotenv_stripout` runs with __main__.py as argv[0], and the
    # Windows launcher drops ".exe" from argv[0].
    if os.path.basename(argv0) != BARE_COMMAND:
        return None
    candidates = [argv0, argv0 + ".exe"] if os.name == "nt" else [argv0]
    return next((path for path in candidates if _executable(path)), None)


# --- attribute files ---------------------------------------------------------


def split_lines(content: bytes) -> list[bytes]:
    """Lines split at LF only (as git reads them), each keeping its LF."""
    parts = content.split(b"\n")
    lines = [part + b"\n" for part in parts[:-1]]
    if parts[-1]:
        lines.append(parts[-1])
    return lines


def _is_blank(line: bytes) -> bool:
    return not line.strip()


def _block_end(texts: list[bytes], start: int) -> int:
    if BLOCK[-1] in texts[start + 1 :]:
        return texts.index(BLOCK[-1], start + 1) + 1
    end = start + 1  # no end marker: take the lines that belong to a block
    while end < len(texts) and texts[end] in BLOCK:
        end += 1
    return end


def _strip_block(content: bytes, drop_separator=False):
    """The lines left without the managed block, and where the block stood
    (None if absent). ``drop_separator`` also drops the blank line install
    puts before the block."""
    lines = split_lines(content)
    texts = [line.strip() for line in lines]
    kept = []
    at = None
    i = 0
    while i < len(lines):
        if texts[i] != BLOCK[0]:
            kept.append(lines[i])
            i += 1
            continue
        i = _block_end(texts, i)
        if drop_separator and kept and _is_blank(kept[-1]):
            kept.pop()
        at = len(kept) if at is None else min(at, len(kept))
    return kept, at


def has_block(content: bytes | None) -> bool:
    return bool(content) and _strip_block(content)[1] is not None


def with_block(content: bytes | None) -> bytes:
    """``content`` with the current block, in place of an existing block,
    else appended after a blank line."""
    content = content or b""
    kept, at = _strip_block(content)
    newline = b"\r\n" if b"\r\n" in content else b"\n"
    at = len(kept) if at is None else at
    before, after = kept[:at], kept[at:]
    if before and not before[-1].endswith(b"\n"):
        before[-1] += newline
    separator = [newline] if before and not _is_blank(before[-1]) else []
    block = [line + newline for line in BLOCK]
    return b"".join(before + separator + block + after)


def without_block(content: bytes) -> bytes:
    return b"".join(_strip_block(content, drop_separator=True)[0])


def has_current_block(content: bytes | None) -> bool:
    return content is not None and with_block(content) == content


def read_file(path: str) -> bytes | None:
    try:
        with open(path, "rb") as handle:
            return handle.read()
    except (FileNotFoundError, NotADirectoryError):
        return None
    except OSError as error:
        raise _os_error("read", path, error) from None


def _mode_for(path: str) -> int:
    try:
        return stat.S_IMODE(os.stat(path).st_mode)
    except FileNotFoundError:
        umask = os.umask(0)
        os.umask(umask)
        return 0o666 & ~umask


def atomic_write(path: str, data: bytes) -> None:
    """Replace the file through a fsynced temp file, following symlinks so
    that a symlinked dotfile stays a symlink."""
    target = os.path.realpath(path)
    folder = os.path.dirname(target)
    os.makedirs(folder, exist_ok=True)
    mode = _mode_for(target)
    fd, temp = tempfile.mkstemp(
        prefix="." + os.path.basename(target) + ".", suffix=".tmp", dir=folder
    )
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(temp, mode)
        os.replace(temp, target)
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(temp)
        raise
    if os.name != "nt":
        with contextlib.suppress(OSError):
            dir_fd = os.open(folder, os.O_RDONLY)
            try:
                os.fsync(dir_fd)
            finally:
                os.close(dir_fd)


# --- driver config -----------------------------------------------------------


def _flag(scope: str) -> str:
    return "--global" if scope == "global" else "--local"


def _config_name(flag: str) -> str:
    return "global" if flag == "--global" else "repository's"


def read_section(flag: str, cwd: str | None) -> dict[str, list[str]]:
    """All keys of [filter "dotenvstripout"] in one config file."""
    args = ["config", flag, "-z", "--get-regexp", r"^filter\.dotenvstripout\."]
    proc = git.run(args, cwd=cwd, check=False)
    if proc.returncode == 1:
        return {}
    if proc.returncode != 0:
        raise GitError(git.describe_failure(args, proc))
    section: dict[str, list[str]] = {}
    for record in filter(None, proc.stdout.split(b"\0")):
        key, _, value = record.partition(b"\n")
        name = key.decode("utf-8", "replace").rsplit(".", 1)[-1].lower()
        section.setdefault(name, []).append(value.decode("utf-8", "replace"))
    return section


def restore_section(flag: str, cwd: str | None, previous: dict) -> str | None:
    """Put the driver keys back as they were. Returns why that failed, or None."""
    for key in DRIVER_KEYS:
        name = git.SECTION + "." + key
        git.run(["config", flag, "--unset-all", name], cwd=cwd, check=False)
        for value in previous.get(key, []):
            git.run(["config", flag, "--add", name, value], cwd=cwd, check=False)
    if not previous:
        git.run(["config", flag, "--remove-section", git.SECTION], cwd=cwd, check=False)
    # Judge the result by reading the config back, not by exit codes.
    try:
        now = read_section(flag, cwd)
    except GitError as error:
        return str(error)
    if any(now.get(key, []) != previous.get(key, []) for key in DRIVER_KEYS):
        return 'the [filter "%s"] section of the %s git config was not restored' % (
            git.DRIVER,
            _config_name(flag),
        )
    return None


# --- the probe ---------------------------------------------------------------


def probe(cwd: str, env=None) -> str | None:
    """None if git strips ``K=v`` from the probe file here, else what went wrong."""
    expected = git.hash_object(b"K=\n", cwd, env)
    raw = git.hash_object(b"K=v\n", cwd, env)
    filtered = git.hash_object(b"K=v\n", cwd, env, path=git.PROBE_PATH)
    for proc in (expected, raw):
        if proc.returncode != 0:
            return git.describe_failure(["hash-object"], proc)
    if filtered.returncode != 0:
        message = filtered.stderr.decode("utf-8", "replace").strip()
        return "git could not run the filter (%s)" % (
            message or "exit %d" % filtered.returncode
        )
    if filtered.stdout.strip() == expected.stdout.strip():
        return None
    if filtered.stdout.strip() == raw.stdout.strip():
        return "git committed the probe file unchanged: the filter is not applied"
    return "the filter's output was not the stripped probe"


# --- install -----------------------------------------------------------------


def _scope_name(scope: str) -> str:
    return {
        "global": "for all your repositories (--global)",
        "shared": "for this repository and your team (--shared, via .gitattributes)",
        DRIVER_ONLY: "for this repository (the filter driver only: the attributes"
        " come from the committed .gitattributes)",
    }.get(scope, "for this repository (--local)")


def _follows_shared(repo) -> bool:
    """Is the current block in .gitattributes, committed and in the work tree?
    Then a plain ``install`` defines only the driver, keeping team exemptions."""
    if not has_current_block(read_file(git.shared_attributes_path(repo))):
        return False
    proc = git.run(
        ["cat-file", "blob", "HEAD:.gitattributes"], cwd=repo.toplevel, check=False
    )
    return proc.returncode == 0 and has_current_block(proc.stdout)


def _default_scope(ui: _Output, repo, local_path: str | None) -> str:
    if repo is None or not _follows_shared(repo):
        return "local"
    ui.info(
        "note: this repository's committed .gitattributes has the current"
        " dotenv-stripout block, so install only defines the filter driver"
        " here (no block in .git/info/attributes; pass --local to write one"
        " anyway)"
    )
    if has_block(read_file(local_path)):
        ui.info(
            "note: %s still has a dotenv-stripout block from an earlier"
            " install, which overrides exemptions in .gitattributes; remove it"
            " with `dotenv-stripout uninstall --local`" % local_path
        )
    return DRIVER_ONLY


def _find_repo(ui: _Output, scope: str | None, if_repo: bool):
    """The repository, or None outside one for --global."""
    try:
        git.require_version()
    except GitError as error:
        if not if_repo:
            raise
        ui.info("dotenv-stripout: %s; not installing (--if-repo)" % error)
        raise _NotInstalling from None
    try:
        repo = git.find_repo()
    except GitError as error:
        if not if_repo:
            raise
        # e.g. git refuses a repository it calls dubiously owned
        ui.warn(
            "could not detect a git repository here (%s); not installing"
            " (--if-repo)" % str(error).splitlines()[0]
        )
        raise _NotInstalling from None
    if repo is None and if_repo:
        ui.info(
            "dotenv-stripout: not inside a git work tree; nothing to install (--if-repo)"
        )
        raise _NotInstalling
    if repo is None and scope != "global":
        raise git.NotARepository(NOT_A_REPO)
    return repo


def _attributes_path(scope: str, repo) -> str:
    if scope == "global":
        return git.global_attributes_path()
    if scope == "shared":
        return git.shared_attributes_path(repo)
    return git.local_attributes_path(repo)


def install(
    scope: str | None = None,
    portable: bool = False,
    command: str | None = None,
    if_repo: bool = False,
    dry_run: bool = False,
    out=None,
    err=None,
) -> int:
    """``scope`` is "local", "global", "shared", or None for no scope flag
    (local, unless the committed .gitattributes already has the block)."""
    ui = _Output(out, err)
    if dry_run:
        ui.info("dry run: nothing will be changed")
    try:
        repo = _find_repo(ui, scope, if_repo)
    except _NotInstalling:
        return 0

    recorded = choose_command(command, portable)
    local_path = git.local_attributes_path(repo) if repo else None
    named = scope or _default_scope(ui, repo, local_path)
    scope = "shared" if named == DRIVER_ONLY else named
    target = _attributes_path(scope, repo)
    write = _planned_write(ui, target, local_path, if_repo and scope == "shared")

    flag = _flag(scope)
    cwd = repo.toplevel if repo else None
    before = read_section(flag, cwd)
    desired = {"clean": recorded, "smudge": "cat", "required": "true"}
    config_changes = [(k, v) for k, v in desired.items() if before.get(k) != [v]]
    change = write if write and write.old != write.new else None

    if dry_run:
        _preview(ui, repo, named, config_changes, change)
        return 0

    _apply(flag, cwd, before, config_changes, change)
    problem = probe(repo.toplevel) if scope != "global" else _probe_outside()
    if problem:
        leftover = _rollback(flag, cwd, before, change)
        raise GitError(
            "self-test failed: %s.%s Check that `%s` runs, or pass --command CMD."
            % (
                problem,
                _rollback_note(leftover) or "\n  Everything was rolled back.",
                recorded,
            )
        )

    if config_changes or change:
        ui.info("installed dotenv-stripout %s" % _scope_name(named))
        if change:
            ui.info("  attributes: %s" % change.path)
    else:
        ui.info("dotenv-stripout is already installed %s" % _scope_name(named))
    ui.info("  filter command: %s" % recorded)
    ui.info("  self-test passed: K=v is committed as K=")

    if scope == "global":
        _global_notes(ui, repo, recorded, command is None and not portable)
    if repo is not None:
        _report_attributes(ui, repo)
        _report_index(ui, repo)
    return 0


def _preview(ui, repo, named, config_changes, change) -> None:
    where = "global" if named == "global" else "local"
    for key, value in config_changes:
        ui.info("would set %s.%s = %s (%s config)" % (git.SECTION, key, value, where))
    if change:
        verb = "update" if change.old is not None else "create"
        ui.info("would %s %s with the dotenv-stripout block" % (verb, change.path))
    if not config_changes and not change:
        ui.info("already installed %s: nothing to change" % _scope_name(named))
    if repo is not None:
        _report_index(ui, repo, dry_run=True)


def _planned_write(ui, target, local_path, verify_only):
    """The attribute file to write, if any. ``verify_only``: --if-repo never
    rewrites .gitattributes."""
    current = read_file(target)
    if not verify_only:
        return FileWrite(target, current, with_block(current))
    if has_current_block(current):
        ui.info(
            ".gitattributes has the current dotenv-stripout block (verified; --if-repo never rewrites it)"
        )
        return None
    ui.warn(
        ".gitattributes lacks the current dotenv-stripout block, and --if-repo"
        " never rewrites it: run `dotenv-stripout install --shared` and commit"
        " .gitattributes. Until then the block is installed locally"
        " (.git/info/attributes)."
    )
    local = read_file(local_path)
    return FileWrite(local_path, local, with_block(local))


def _probe_outside() -> str | None:
    with git.outside_repo() as outside:
        return probe(outside.path, outside.env)


def _apply(flag: str, cwd: str | None, before: dict, config_changes, change) -> None:
    """Write the config, then the attributes; roll back if either fails."""
    try:
        for key, value in config_changes:
            git.run(
                ["config", flag, "--replace-all", git.SECTION + "." + key, value],
                cwd=cwd,
            )
        if change:
            try:
                atomic_write(change.path, change.new)
            except OSError as error:
                raise _os_error("write", change.path, error) from None
    except GitError as error:
        # The attribute file is written last, so only the config needs undoing.
        leftover = _rollback(flag, cwd, before, None)
        raise GitError(str(error) + _rollback_note(leftover)) from None


def _rollback(flag: str, cwd: str | None, before: dict, change) -> list[str]:
    """Undo the config and attribute file changes; what could not be undone."""
    leftover = []
    if change:
        path = change.path
        try:
            if change.old is None:
                os.unlink(os.path.realpath(path))
            else:
                atomic_write(path, change.old)
        except FileNotFoundError:
            pass
        except OSError as error:
            leftover.append("cannot restore %s: %s" % (path, error.strerror or error))
    problem = restore_section(flag, cwd, before)
    if problem:
        leftover.append(problem)
    return leftover


def _rollback_note(leftover: list[str]) -> str:
    if not leftover:
        return ""
    return "\n  The rollback was incomplete: %s." % "; ".join(leftover)


def _report_attributes(ui, repo) -> None:
    """Name the .env files that git does not give this filter here."""
    tracked = [
        e.path
        for e in check.list_index(repo.toplevel, check.ENV_PATHSPECS)
        if e.mode in check.REGULAR_MODES
    ]
    args = ["ls-files", "-z", "--others", "--exclude-standard", "--"]
    untracked = git.run(args + list(check.ENV_PATHSPECS), cwd=repo.toplevel).stdout
    paths = [
        p
        for p in dict.fromkeys(tracked + untracked.split(b"\0"))
        if p and git.is_candidate_name(git.basename(p))
    ]
    values = git.check_attr(paths, repo.toplevel)
    unmatched = [p for p in paths if values.get(p) in (None, "unspecified", "set")]
    own = [p for p in paths if p not in unmatched and values[p] != git.DRIVER]
    if own:
        ui.info("These files keep their own filter attribute and are not stripped:")
        for path in own:
            ui.info("    %s: %s" % (check.display_path(path), _shown(values[path])))
    if unmatched:
        ui.warn(
            "these files look like .env files but git does not match them to the"
            " filter here (letter case?); rename them or add an attribute line:",
            unmatched,
        )


def _stale_paths(repo) -> list[bytes]:
    """Staged paths that hold values and that `git add --renormalize` can
    strip. It cannot re-stage unmerged or skip-worktree entries, the filter
    refuses unreadable and oversized ones, and stripping a dotenvx file
    would delete its ciphertext."""
    failures, _ = check.staged(repo.toplevel)
    entries = [
        f.entry
        for f in failures
        if f.messages
        and f.entry.stage == 0
        and not f.entry.skip_worktree
        and not {"unreadable", "too_large"} & set(f.kinds)
    ]
    blobs = git.read_blobs([e.sha for e in entries], repo.toplevel)
    return [e.path for e in entries if DOTENVX_MARKER not in (blobs[e.sha] or b"")]


def _report_index(ui, repo, dry_run: bool = False) -> None:
    paths = _stale_paths(repo)
    if paths:
        ui.warn(
            "these files are staged or committed with values, and the index still"
            " holds them:",
            paths,
        )
        ui.error(
            "  %s (your working-tree files are not changed):\n"
            "    git add --renormalize -- %s"
            % (
                "After installing, re-stage them stripped with"
                if dry_run
                else "Re-stage them stripped",
                " ".join(check.shell_word(os.fsdecode(p)) for p in paths),
            )
        )
    proc = git.run(
        ["rev-parse", "--verify", "-q", "HEAD^{tree}"], cwd=repo.toplevel, check=False
    )
    if proc.returncode != 0:
        return  # no commits yet
    failures, _ = check.committed(repo.toplevel, "HEAD")
    held = [f.entry.path for f in failures if f.messages]
    if held:
        ui.warn(
            "HEAD already contains values in these files. Removing them from the next"
            " commit does not remove them from history: rotate those secrets now.",
            held,
        )


def _global_notes(ui, repo, command: str, by_default: bool) -> None:
    if repo is not None:
        local = read_section("--local", repo.toplevel).get("clean")
        if local and local[-1] != command:
            ui.warn(
                "this repository's own filter command overrides the global one here:"
                " %s\n  Run `dotenv-stripout install` in it, or remove it with"
                " `git config --local --remove-section %s`." % (local[-1], git.SECTION)
            )
    if by_default:
        ui.info(
            "note: VS Code Dev Containers copy ~/.gitconfig into containers, where this"
            " path may not exist (git then refuses to add .env files there). Use"
            " --portable if you work in them."
        )


# --- uninstall ---------------------------------------------------------------


def uninstall(scope: str | None = None, out=None, err=None) -> int:
    ui = _Output(out, err)
    scope = scope or "local"
    git.require_version()
    repo = git.find_repo()
    if repo is None and scope != "global":
        raise git.NotARepository(NOT_A_REPO)
    removed_block = _remove_block(ui, scope, _attributes_path(scope, repo))
    flag = _flag(scope)
    cwd = repo.toplevel if repo else None
    other_scope = "shared" if scope == "local" else "local"
    keep_for = None
    if scope != "global":
        other = _attributes_path(other_scope, repo)
        keep_for = other if has_block(read_file(other)) else None
    if read_section(flag, cwd):
        if keep_for:
            ui.info(
                "kept the local filter driver: %s still assigns filter=%s (without the"
                " driver git would commit .env files unfiltered). Run `dotenv-stripout"
                " uninstall --%s` to remove that too."
                % (keep_for, git.DRIVER, other_scope)
            )
        else:
            _remove_driver(flag, cwd)
            ui.info(
                "removed the filter driver from the %s git config" % _config_name(flag)
            )
            return 0
    if not removed_block:
        ui.info("nothing to uninstall %s" % _scope_name(scope))
    return 0


def _remove_block(ui: _Output, scope: str, target: str) -> bool:
    current = read_file(target)
    if current is None:
        return False
    remaining = without_block(current)
    if remaining == current:
        return False
    try:
        if scope == "shared" and not remaining.strip():
            os.unlink(target)
            message = "removed %s (it held only the dotenv-stripout block)" % target
        else:
            atomic_write(target, remaining)
            message = "removed the dotenv-stripout block from %s" % target
    except OSError as error:
        raise _os_error("write", target, error) from None
    ui.info(message)
    return True


def _remove_driver(flag: str, cwd: str | None) -> None:
    args = ["config", flag, "--remove-section", git.SECTION]
    proc = git.run(args, cwd=cwd, check=False)
    # git exits non-zero both when it fails (a stale lock) and when the section
    # is already gone: judge by the config itself.
    if proc.returncode != 0 and read_section(flag, cwd):
        raise GitError(git.describe_failure(args, proc))


# --- status ------------------------------------------------------------------


def command_program(command: str) -> str | None:
    """The program a filter command runs, as git would run it."""
    if not needs_quoting(command):
        return command
    try:
        words = shlex.split(command)
    except ValueError:
        return None
    while words and re.match(r"[A-Za-z_][A-Za-z0-9_]*=", words[0]):
        words.pop(0)  # FOO=bar cmd
    return words[0] if words else None


def resolve_program(program: str, cwd: str) -> str | None:
    """Where ``program`` is, as git would find it from the work tree."""
    if "/" in program or (os.name == "nt" and "\\" in program):
        path = os.path.join(cwd, os.path.expanduser(program))
        for candidate in [path] + ([path + ".exe"] if os.name == "nt" else []):
            if _executable(candidate):
                return candidate
        return None
    return shutil.which(program)


def _shown(value: str) -> str:
    if value == "unset":
        return "-filter"
    if value == "unspecified":
        return value
    return "filter=" + value


def driver_problems(cwd: str, attributes: dict) -> list[str]:
    """Quick checks for ``check --require-filter``."""
    problems = []
    values = git.config_values(git.SECTION + ".clean", cwd=cwd)
    if not values:
        problems.append("no filter.%s.clean command is configured" % git.DRIVER)
    else:
        program = command_program(values[-1].value)
        if program is None or resolve_program(program, cwd) is None:
            problems.append(
                "the filter command's program cannot be found: %s" % values[-1].value
            )
    if git.parse_bool(git.config_get(git.SECTION + ".required", cwd=cwd)) is not True:
        problems.append("filter.%s.required is not true" % git.DRIVER)
    value = attributes.get(b".env")
    # `.env -filter` is a deliberate exemption (dotenvx, committed defaults)
    # as long as other .env files are still filtered.
    exempt = value == "unset" and attributes.get(b".env.local") == git.DRIVER
    if value is not None and value != git.DRIVER and not exempt:
        problems.append(
            ".env is not assigned filter=%s (it is %s)" % (git.DRIVER, _shown(value))
        )
    return problems


def _half_install_advice(repo) -> str:
    """What to run about attributes that select the filter with no driver,
    depending on where they come from (``repo`` None: --global)."""
    if repo is None:
        return (
            "Run `dotenv-stripout install --global` (or `dotenv-stripout"
            " uninstall --global` to remove the attributes)."
        )
    default = (
        "Run `dotenv-stripout install` (or `dotenv-stripout uninstall` to remove the"
        " attributes)."
    )
    if has_block(read_file(git.local_attributes_path(repo))):
        return default
    if has_block(read_file(git.shared_attributes_path(repo))):
        return (
            "The attributes come from this repository's .gitattributes: run"
            " `dotenv-stripout install` to define the driver."
        )
    global_path = git.global_attributes_path(repo.toplevel)
    if has_block(read_file(global_path)):
        return (
            "The attributes come from your global attributes file %s: run"
            " `dotenv-stripout install --global` (or `dotenv-stripout uninstall"
            " --global` to remove them)." % global_path
        )
    return default


def diagnose(global_scope: bool = False) -> Diagnosis:
    git.require_version()
    report = _Report()
    if global_scope:
        with git.outside_repo() as outside:
            scratch = os.path.join(outside.path, "repo")
            git.run(["init", "-q", "--template=", scratch], env=outside.env)
            _diagnose_in(scratch, outside.env, None, report)
    else:
        repo = git.require_repo()
        report.lines.append("repository: %s" % repo.toplevel)
        _diagnose_in(repo.toplevel, None, repo, report)
    problems = tuple(report.problems)
    return Diagnosis(
        not problems, tuple(report.lines), tuple(report.warnings), problems
    )


class _Report:
    def __init__(self) -> None:
        self.lines, self.warnings, self.problems = [], [], []


def _diagnose_in(cwd, env, repo, report) -> None:
    """Fill in the diagnosis for a repository, or (``repo`` None) for the
    global configuration seen from a scratch repository at ``cwd``."""
    global_scope = repo is None
    rerun = "dotenv-stripout install" + (" --global" if global_scope else "")
    attributes = git.check_attr(list(check.PROBE_PATHS), cwd, env=env)
    assigned = [p for p in check.PROBE_PATHS if attributes.get(p) == git.DRIVER]
    values = git.config_values(git.SECTION + ".clean", cwd=cwd, env=env)
    if global_scope:
        values = [v for v in values if v.scope in ("global", "system", "command")]
    if not values and assigned:
        report.problems.append(
            "CRITICAL: half-installed: attributes select the %s filter, but no"
            " filter driver is defined, so git commits .env files unfiltered. %s"
            % (git.DRIVER, _half_install_advice(repo))
        )
        return
    if not values:
        report.problems.append("not installed: run `%s`" % rerun)
        return
    _check_command(cwd, values, report)
    process = git.config_get(git.SECTION + ".process", cwd=cwd, env=env)
    if process is not None:
        report.warnings.append(
            "filter.%s.process is set (%s); git runs it instead of the clean command"
            % (git.DRIVER, process)
        )
    required = git.config_get(git.SECTION + ".required", cwd=cwd, env=env)
    if git.parse_bool(required) is True:
        report.lines.append("required: true")
    else:
        report.problems.append(
            "filter.%s.required is not true: if the filter fails, git commits the file"
            " unfiltered. Run `%s`." % (git.DRIVER, rerun)
        )
    for path in check.PROBE_PATHS:
        value = attributes.get(path, "unspecified")
        if value == git.DRIVER:
            continue
        if value == "unset" and assigned:  # a deliberate exemption
            report.warnings.append(
                "%s is exempt (-filter): git commits it as it is, values included"
                % path.decode()
            )
            continue
        report.problems.append(
            "%s is not assigned filter=%s (it is %s): run `%s`"
            % (path.decode(), git.DRIVER, _shown(value), rerun)
        )
    if assigned:
        report.lines.append(
            "attributes: %s -> filter=%s"
            % (", ".join(p.decode() for p in assigned), git.DRIVER)
        )
    result = probe(cwd, env)
    if result is None:
        report.lines.append("probe: K=v is committed as K=")
    else:
        report.problems.append("probe failed: %s" % result)


def _under(path: str, root: str | None) -> bool:
    if not root:
        return False
    path = os.path.normcase(os.path.realpath(path))
    root = os.path.normcase(os.path.realpath(root))
    return path == root or path.startswith(root.rstrip(os.sep) + os.sep)


def temporary_location(path: str, environ=None) -> str | None:
    """Why ``path`` may disappear, or None if it looks stable. The path itself
    is judged, not its symlink target: a stable symlink is the fix."""
    environ = os.environ if environ is None else environ
    normal = path.replace("\\", "/")
    parts = [part.lower() for part in normal.split("/") if part]
    if "/nix/store/" in normal:
        return "the Nix store, which changes with every rebuild"
    if "_npx" in parts:
        return "npx's cache"
    versioned_cache = any(re.match(r"(archive|builds)-v\d+$", p) for p in parts)
    if (versioned_cache and {"uv", ".cache", "cache"} & set(parts)) or _under(
        path, environ.get("UV_CACHE_DIR")
    ):
        return "uv's cache (a uvx or `uv run --with` environment, deleted by `uv cache clean`)"
    if "pipx" in parts:
        at = parts.index("pipx")
        if ".cache" in parts[at:] or {".cache", "caches"} & set(parts[:at]):
            return "pipx's cache (a `pipx run` environment)"
    versioned = {"shims", "installs"} & set(parts)
    if "mise" in parts and versioned:
        return "a mise shim or versioned install"
    if (".asdf" in parts or _under(path, environ.get("ASDF_DATA_DIR"))) and versioned:
        return "an asdf shim or versioned install"
    if ".pyenv" in parts and "shims" in parts:
        return "a pyenv shim"
    if "cellar" in parts:
        return "a versioned Homebrew Cellar directory"
    roots = [tempfile.gettempdir()] + [
        environ.get(n) for n in ("TMPDIR", "TEMP", "TMP")
    ]
    if os.name != "nt":
        roots += ["/tmp", "/var/tmp"]
    if any(_under(path, root) for root in roots):
        return "a temporary directory"
    return None


def _check_command(cwd, values, report) -> None:
    effective = values[-1]
    report.lines.append(
        "filter command: %s  (%s config, %s)"
        % (effective.value, effective.scope, effective.origin)
    )
    if effective.scope in ("local", "worktree") and "global" in [
        v.scope for v in values
    ]:
        report.warnings.append(
            "this repository's own filter command overrides your global one: %s"
            % effective.value
        )
    program = command_program(effective.value)
    found = resolve_program(program, cwd) if program else None
    if found is None:
        report.problems.append(
            "the filter command's program cannot be found: %s (recorded on another"
            " machine, or uninstalled?)" % (program or effective.value)
        )
        return
    reason = temporary_location(program if os.path.isabs(program) else found)
    if reason:
        report.warnings.append(
            "the filter command is in %s; it may disappear. Reinstall from a"
            " permanent install (e.g. `uv tool install dotenv-stripout`)." % reason
        )


def status(global_scope: bool = False, out=None, err=None) -> int:
    ui = _Output(out, err)
    diagnosis = diagnose(global_scope)
    ui.info(
        "dotenv-stripout status (%s)"
        % ("global: all repositories" if global_scope else "this repository")
    )
    for line in diagnosis.lines:
        ui.info("  " + line)
    for warning in diagnosis.warnings:
        ui.warn(warning)
    for problem in diagnosis.problems:
        ui.error(problem if problem.startswith("CRITICAL") else "problem: " + problem)
    ui.info("protected" if diagnosis.protected else "NOT protected")
    return 0 if diagnosis.protected else 1
