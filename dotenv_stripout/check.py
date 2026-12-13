"""`dotenv-stripout check`: fail if a staged or committed .env file holds values.

Messages name keys and line numbers, never values."""

from __future__ import annotations

import os
import sys
from collections import namedtuple

from . import git
from .strip import Finding, strip

REGULAR_MODES = ("100644", "100755")
MAX_BLOB = 64 * 1024 * 1024
# Paths whose filter attribute --require-filter checks, as `status` does.
PROBE_PATHS = (b".env", b".env.local")
ENV_PATHSPECS = (":(icase)*.env", ":(icase)*.env.*")

_FINDING_MESSAGES = {
    "value": "%s has a value",
    "commented_value": "commented-out %s has a value",
    "whitespace": "%s has trailing whitespace",
    "dropped_line": "unrecognised line",
    "private_key_block": "contains a private key block",
}
# Notices that only repeat a finding.
_REPEATED_NOTICES = ("dropped_line", "private_key_block")

_STAGED_SUMMARY = {
    "values": "values (shown by key and line only).",
    "unrecognised": "values or unrecognised lines (shown by key and line only).",
    "whitespace": "only trailing whitespace (no values).",
}
_COMMITTED_SUMMARY = {
    "values": "values in %s. Those values are in git history: rotate them.",
    "unrecognised": "values or unrecognised lines in %s. If any of them is a"
    " secret, it is in git history: rotate it.",
    "whitespace": "only trailing whitespace in %s (no values).",
}

# path is relative to the top of the work tree, as git stores it.
Entry = namedtuple("Entry", "path mode sha stage skip_worktree", defaults=(0, False))
# messages and warnings are ":line: text" (or ": text") to follow the path;
# kinds says what the messages report.
Failure = namedtuple("Failure", "entry messages warnings kinds", defaults=((),))


def list_index(cwd: str, pathspecs=()) -> list[Entry]:
    """Index entries (GIT_INDEX_FILE is honoured), from the top level."""
    proc = git.run(["ls-files", "-z", "-s", "-t", "--", *pathspecs], cwd=cwd)
    entries = []
    for record in filter(None, proc.stdout.split(b"\0")):
        tag, _, rest = record.partition(b" ")
        meta, _, path = rest.partition(b"\t")
        fields = meta.split()
        if len(fields) == 3:
            mode, sha, stage = fields
            mode, sha = mode.decode("ascii"), sha.decode("ascii")
            entries.append(Entry(path, mode, sha, int(stage), tag == b"S"))
    return entries


def list_tree(cwd: str, rev: str) -> list[Entry]:
    proc = git.run(["ls-tree", "-r", "-z", "--full-tree", rev, "--"], cwd=cwd)
    entries = []
    for record in filter(None, proc.stdout.split(b"\0")):
        meta, _, path = record.partition(b"\t")
        fields = meta.split()
        if len(fields) != 3:
            continue
        mode, kind, sha = fields
        if kind == b"blob":
            entries.append(Entry(path, mode.decode("ascii"), sha.decode("ascii")))
    return entries


def is_candidate(entry: Entry, attribute: str | None) -> bool:
    if entry.mode not in REGULAR_MODES:
        return False  # symlinks and submodules are not files
    if attribute == git.DRIVER:
        return True
    if attribute in (None, "unspecified", "set"):
        return git.is_candidate_name(git.basename(entry.path))
    return False  # another filter, or -filter


def finding_message(finding: Finding) -> str:
    template = _FINDING_MESSAGES.get(finding.kind, "value removed")
    if "%s" in template:
        template = template % (finding.key or "value")
    return ":%d: %s" % (finding.line, template)


def examine(entry: Entry, blob: bytes | None) -> Failure | None:
    """The failure for one candidate, or None if its blob is already stripped."""
    if blob is None:
        return Failure(
            entry, (": could not read the blob (missing object)",), (), ("unreadable",)
        )
    if len(blob) > MAX_BLOB:
        message = ": larger than 64 MiB; the filter refuses to commit it"
        return Failure(entry, (message,), (), ("too_large",))
    result = strip(blob)
    warnings = tuple(
        ":%d: warning: %s" % (notice.line, notice.message)
        for notice in result.notices
        if notice.code not in _REPEATED_NOTICES
    )
    if result.output != blob:
        messages = tuple(finding_message(f) for f in result.findings)
        return Failure(
            entry, messages, warnings, tuple(f.kind for f in result.findings)
        )
    if warnings:
        return Failure(entry, (), warnings)
    return None


def scan(cwd: str, entries: list[Entry], attributes: dict[bytes, str]) -> list[Failure]:
    """Check every candidate among `entries`, reading blobs in one batch."""
    candidates = [e for e in entries if is_candidate(e, attributes.get(e.path))]
    blobs = git.read_blobs([e.sha for e in candidates], cwd)
    failures = [examine(e, blobs.get(e.sha)) for e in candidates]
    return [f for f in failures if f is not None]


def _unique(items) -> list:
    return list(dict.fromkeys(items))


def staged(cwd: str, extra_paths=()) -> tuple[list[Failure], dict[bytes, str]]:
    """Check the index: (failures, filter attribute of each path and extra_paths)."""
    entries = list_index(cwd, (":(attr:filter=%s)" % git.DRIVER, *ENV_PATHSPECS))
    paths = _unique([*(e.path for e in entries), *extra_paths])
    attributes = git.check_attr(paths, cwd, extra=["--cached"])
    return scan(cwd, entries, attributes), attributes


def committed(
    cwd: str, rev: str, extra_paths=()
) -> tuple[list[Failure], dict[bytes, str]]:
    """Check the tree of `rev` (attributes from that tree on git >= 2.40)."""
    entries = [e for e in list_tree(cwd, rev) if e.mode in REGULAR_MODES]
    paths = _unique([*(e.path for e in entries), *extra_paths])
    extra = ["--source=" + rev] if git.version() >= (2, 40) else []
    attributes = git.check_attr(paths, cwd, extra=extra)
    return scan(cwd, entries, attributes), attributes


def display_path(path: bytes) -> str:
    """C-quoted if needed, so that one finding is always one line."""
    text = path.decode("utf-8", "backslashreplace")
    if any(ord(c) < 0x20 or c in '"\\\x7f' for c in text):
        escaped = text.encode("unicode_escape").decode("ascii").replace('"', '\\"')
        return '"%s"' % escaped
    return text


def shell_word(text: str) -> str:
    if text and all(c.isalnum() or c in "@%+=:,./-_" for c in text):
        return text
    return "'" + text.replace("'", "'\\''") + "'"


def emit(stream, text: str) -> None:
    """Write a line and flush, so stdout and stderr stay in order on one pipe."""
    try:
        stream.write(text + "\n")
    except UnicodeEncodeError:
        stream.write(text.encode("ascii", "backslashreplace").decode("ascii") + "\n")
    try:
        stream.flush()
    except (OSError, ValueError):
        pass


def require_index(toplevel: str) -> None:
    # git reads a missing GIT_INDEX_FILE as an empty index, which would pass.
    # A relative one is resolved against the top of the work tree.
    value = os.environ.get("GIT_INDEX_FILE")
    if not value:
        return
    path = os.path.join(toplevel, value)
    if not os.path.exists(path):
        raise git.GitError(
            "GIT_INDEX_FILE names %s, which does not exist; refusing to check an"
            " empty index" % path
        )


def _summary(failures: list[Failure]) -> str:
    kinds = {kind for failure in failures for kind in failure.kinds}
    if kinds and kinds <= {"whitespace"}:
        return "whitespace"
    if "dropped_line" in kinds:
        return "unrecognised"
    return "values"


def _letter_case_only(cwd: str, paths: list[bytes]) -> list[bytes]:
    """Paths that match the filter's patterns only when case is ignored, which
    git does not do here: re-staging cannot strip them."""
    variants = [
        path
        for path in paths
        if not git.matches_exactly(git.basename(path), git.FILTER_PATTERNS)
    ]
    if not variants or git.parse_bool(git.config_get("core.ignorecase", cwd=cwd)):
        return []
    return variants


def _find_failures(rev, extra_paths):
    """(cwd, failures, attributes) for ``rev``, or for the index if None."""
    repo = git.find_repo()
    if rev is not None:
        cwd = repo.toplevel if repo is not None else os.getcwd()
        failures, attributes = committed(cwd, rev, extra_paths)
        return cwd, failures, attributes
    if repo is None:
        raise git.NotARepository("not inside a git work tree")
    require_index(repo.toplevel)
    failures, attributes = staged(repo.toplevel, extra_paths)
    return repo.toplevel, failures, attributes


def _report(failures: list[Failure], out, err) -> list[bytes]:
    """Print each failure; return the paths that failed."""
    failed = []
    for failure in failures:
        name = display_path(failure.entry.path)
        for message in failure.messages:
            emit(out, name + message)
        for warning in failure.warnings:
            emit(err, name + warning)
        if failure.messages:
            failed.append(failure.entry.path)
    return _unique(failed)


def _advise_restaging(
    cwd: str, failed: list[bytes], attributes: dict[bytes, str], err
) -> None:
    unassigned = [p for p in failed if attributes.get(p) != git.DRIVER]
    unmatched = _letter_case_only(cwd, unassigned)
    restage = [p for p in failed if p not in unmatched]
    if restage:
        words = " ".join(shell_word(os.fsdecode(p)) for p in restage)
        emit(
            err,
            "  With the filter installed (dotenv-stripout install), re-stage"
            " them stripped:\n    git add --renormalize -- %s" % words,
        )
    if unmatched:
        emit(
            err,
            "  git does not match these files to the filter (letter case?), so"
            " re-staging cannot strip them: rename them or add an attribute"
            " line for them:",
        )
        for path in unmatched:
            emit(err, "    " + display_path(path))


def run_check(
    rev: str | None = None, require_filter: bool = False, out=None, err=None
) -> int:
    out = out or sys.stdout
    err = err or sys.stderr
    git.require_version()
    extra_paths = PROBE_PATHS if require_filter else ()
    cwd, failures, attributes = _find_failures(rev, extra_paths)
    failed = _report(failures, out, err)

    problems = []
    if require_filter:
        from .install import driver_problems

        problems = driver_problems(cwd, attributes)
        for problem in problems:
            emit(err, "dotenv-stripout: filter not installed: " + problem)

    if failed:
        noun = "file holds" if len(failed) == 1 else "files hold"
        held = _summary([f for f in failures if f.messages])
        if rev is None:
            what = _STAGED_SUMMARY[held]
            emit(err, "dotenv-stripout: %d staged %s %s" % (len(failed), noun, what))
            _advise_restaging(cwd, failed, attributes, err)
        else:
            what = _COMMITTED_SUMMARY[held] % rev
            emit(err, "dotenv-stripout: %d %s %s" % (len(failed), noun, what))
    return 1 if failed or problems else 0
