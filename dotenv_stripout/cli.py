"""The `dotenv-stripout` command.

Exit codes: 0 ok; 1 findings, not protected, or refused; 2 usage error;
3 environment error (not a repository, git missing or too old, I/O, too large).
"""

from __future__ import annotations

import os
import sys

MAX_INPUT = 64 * 1024 * 1024
ISSUES = "https://github.com/harrisonpim/dotenv-stripout/issues"
# Global pathspec settings (Magit's `git --literal-pathspecs` exports one to
# hooks) change what this tool's pathspecs select, and git rejects mixing them.
_PATHSPEC_ENV = (
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
)


def _isatty(stream) -> bool:
    try:
        return bool(stream.isatty())
    except (AttributeError, ValueError, OSError):
        return False


def _say(stream, text: str) -> None:
    try:
        stream.write("dotenv-stripout: " + text + "\n")
        stream.flush()
    except (OSError, ValueError, AttributeError):
        pass


def main(argv: list[str] | None = None) -> int:
    # git runs the filter once per staged file, so it skips argparse entirely.
    args = list(sys.argv[1:] if argv is None else argv)
    if args == ["clean"] or (not args and not _isatty(sys.stdin)):
        return run_filter()
    return _main(args)


def run_filter(stdin=None, stdout=None, stderr=None, limit: int = MAX_INPUT) -> int:
    """The clean filter, stdin to stdout. Notices go only to a terminal, to
    keep them out of IDE git panes."""
    err = stderr if stderr is not None else sys.stderr
    try:
        source = stdin if stdin is not None else sys.stdin.buffer
        data = source.read(limit + 1) or b""
    except (OSError, ValueError, AttributeError):
        _say(err, "cannot read standard input")
        return 3
    if len(data) > limit:
        _say(err, "input is larger than %d MiB; refusing to filter it" % (limit >> 20))
        return 3
    from .strip import strip

    try:
        result = strip(data)
    except Exception:  # strip does not raise, but never write half a file
        _say(err, "internal error while stripping; nothing was written")
        return 3
    try:
        sink = stdout if stdout is not None else sys.stdout.buffer
        sink.write(result.output)
        sink.flush()
    except (OSError, ValueError, AttributeError):
        _say(err, "cannot write standard output")
        return 3
    if result.notices and _isatty(err):
        for notice in result.notices:
            _say(err, "line %d: %s" % (notice.line, notice.message))
    return 0


def _prepare_git_env() -> None:
    # Hooks may set these relative to where they started; git resolves them
    # against its cwd, and we run git from the top, so make them absolute.
    # git resolves a relative GIT_INDEX_FILE against the top already (`git
    # commit` passes `.git/index`), so leave it.
    for name in ("GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"):
        value = os.environ.get(name)
        if value and not os.path.isabs(value):
            os.environ[name] = os.path.abspath(value)
    for name in _PATHSPEC_ENV:
        os.environ.pop(name, None)


def _build_parser():
    import argparse

    from . import __version__

    version = "dotenv-stripout " + __version__
    parser = argparse.ArgumentParser(
        prog="dotenv-stripout",
        description=(
            "A git filter that strips values from .env files when they are"
            " staged, so the committed file is a template. Run"
            " `dotenv-stripout install` in a repository to set it up."
        ),
        epilog=(
            "With no command and input on a pipe, filters stdin to stdout (what"
            " git runs). Exit codes: 0 ok, 1 findings / not protected / refused,"
            " 2 usage error, 3 environment error."
        ),
    )
    parser.add_argument("-V", "--version", action="version", version=version)
    parser.add_argument("-v", action="version", version=version, help=argparse.SUPPRESS)
    commands = parser.add_subparsers(dest="command", metavar="COMMAND")

    commands.add_parser(
        "clean",
        help="filter stdin to stdout (what git runs)",
        description="Read a .env file on stdin and write it without values.",
    )

    strip = commands.add_parser(
        "strip",
        help="print FILE without its values (never edits it)",
        description=(
            "Print FILE (or stdin) with every value removed, e.g. to write a"
            " template: dotenv-stripout strip .env > .env.example. Never edits"
            " FILE. Warnings go to stderr."
        ),
    )
    strip.add_argument("file", nargs="?", metavar="FILE", help="default: stdin")

    check = commands.add_parser(
        "check",
        help="fail if staged (or committed) .env files hold values",
        description=(
            "Fail (exit 1) if a .env file in the index, or in the tree of REV,"
            " still holds values. Reads only what git stores, never the working"
            " tree. Prints keys and line numbers, never values."
        ),
    )
    which = check.add_mutually_exclusive_group()
    which.add_argument(
        "--staged", action="store_true", help="check the index (default)"
    )
    which.add_argument("--rev", metavar="REV", help="check the tree of a commit")
    check.add_argument(
        "--require-filter",
        action="store_true",
        help="also fail if the filter is not installed for this repository",
    )

    install = commands.add_parser(
        "install",
        help="set up the filter (default: this repository)",
        description=(
            "Define the filter driver in git config and add the managed"
            " attribute block. Idempotent; rolls back if git does not strip a probe."
            " With no scope flag, in a repository whose committed .gitattributes"
            " already has the current block, it only defines the driver."
        ),
    )
    _scope_options(install)
    command = install.add_mutually_exclusive_group()
    command.add_argument(
        "--portable",
        action="store_true",
        help="record the bare name `dotenv-stripout` (found on PATH when git runs)",
    )
    command.add_argument(
        "--command", dest="record", metavar="CMD", help="record CMD verbatim"
    )
    install.add_argument(
        "--if-repo",
        action="store_true",
        help=(
            "exit 0 when not in a git work tree or git is missing; with --shared,"
            " verify .gitattributes instead of rewriting it"
        ),
    )
    install.add_argument(
        "--dry-run", action="store_true", help="show what would change; change nothing"
    )

    uninstall = commands.add_parser(
        "uninstall",
        help="remove the filter (default: this repository)",
        description="Remove the managed attribute block, then the filter driver.",
    )
    _scope_options(uninstall)

    status = commands.add_parser(
        "status",
        help="exit 0 if and only if .env files are protected",
        description=(
            "Check that the filter is effectively installed: a runnable command,"
            " required=true, attributes that select it, and a probe that git"
            " strips. Exit 0 if protected, else 1. Never changes anything."
        ),
    )
    status.add_argument(
        "--global",
        dest="global_scope",
        action="store_true",
        help="check your global setup, outside any repository",
    )
    return parser


def _scope_options(parser) -> None:
    scope = parser.add_mutually_exclusive_group()
    scope.add_argument(
        "--local",
        dest="scope",
        action="store_const",
        const="local",
        help="this repository only (.git/info/attributes; the default)",
    )
    scope.add_argument(
        "--global",
        dest="scope",
        action="store_const",
        const="global",
        help="all your repositories (global git config and attributes)",
    )
    scope.add_argument(
        "--shared",
        dest="scope",
        action="store_const",
        const="shared",
        help="commit the attributes in .gitattributes for your team (driver stays local)",
    )
    # No scope flag: install follows a committed .gitattributes.
    parser.set_defaults(scope=None)


def _main(args: list[str]) -> int:
    parser = _build_parser()
    try:
        options = parser.parse_args(args)
    except SystemExit as exit:
        code = exit.code
        return code if isinstance(code, int) else (0 if code is None else 2)

    if options.command is None:
        parser.print_help()  # a person typed it, at a terminal
        sys.stdout.write("\n" + _status_summary() + "\n")
        return 2
    if options.command == "clean":
        return run_filter()

    from . import git
    from .install import Refused

    try:
        _prepare_git_env()
        return _run_command(options)
    except Refused as error:
        _say(sys.stderr, "error: %s" % error)
        return 1
    except git.GitError as error:
        _say(sys.stderr, "error: %s" % error)
        return 3
    except KeyboardInterrupt:
        return 130
    except OSError as error:
        _say(sys.stderr, "error: %s" % (error.strerror or type(error).__name__))
        return 3
    except Exception as error:  # no tracebacks: they can show file contents
        _say(
            sys.stderr,
            "internal error (%s); please report it at %s"
            % (type(error).__name__, ISSUES),
        )
        return 3


def _run_command(options) -> int:
    if options.command == "strip":
        return _strip_command(options.file)
    if options.command == "check":
        from .check import run_check

        return run_check(rev=options.rev, require_filter=options.require_filter)
    from . import install

    if options.command == "install":
        return install.install(
            scope=options.scope,
            portable=options.portable,
            command=options.record,
            if_repo=options.if_repo,
            dry_run=options.dry_run,
        )
    if options.command == "uninstall":
        return install.uninstall(scope=options.scope)
    if options.command == "status":
        return install.status(global_scope=options.global_scope)
    raise AssertionError(options.command)


def _strip_command(path: str | None) -> int:
    from .check import display_path
    from .strip import strip

    from_stdin = path in (None, "-")
    name = "<stdin>" if from_stdin else path
    try:
        if from_stdin:
            data = sys.stdin.buffer.read(MAX_INPUT + 1) or b""
        else:
            with open(path, "rb") as handle:
                data = handle.read(MAX_INPUT + 1)
    except OSError as error:
        _say(sys.stderr, "error: cannot read %s: %s" % (name, error.strerror or error))
        return 3
    if len(data) > MAX_INPUT:
        _say(sys.stderr, "error: %s is larger than 64 MiB" % name)
        return 3
    result = strip(data)
    sys.stdout.flush()
    sys.stdout.buffer.write(result.output)
    sys.stdout.buffer.flush()
    # Shown as typed, since a backslash is a path character on Windows; only
    # control characters would split the line.
    if any(ord(char) < 0x20 or char == "\x7f" for char in name):
        name = display_path(os.fsencode(name))
    for notice in result.notices:
        sys.stderr.write("%s:%d: warning: %s\n" % (name, notice.line, notice.message))
    return 0


def _status_summary() -> str:
    try:
        from . import git
        from .install import diagnose

        if git.find_repo() is None:
            return "Status: not inside a git repository (see `dotenv-stripout status --global`)."
        diagnosis = diagnose()
    except Exception as error:  # a summary must not fail
        return "Status: unavailable (%s)." % error
    if diagnosis.protected:
        return "Status: this repository is protected."
    return (
        "Status: this repository is NOT protected: %s\n"
        "Run `dotenv-stripout status` for details." % diagnosis.problems[0]
    )
