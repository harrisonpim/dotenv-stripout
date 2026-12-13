"""Differential tests against real parsers: python-dotenv, npm dotenv,
docker's --env-file reader and POSIX sh.

For every input x (the corpus, generated documents and random fragments):
(a) parsing strip(x) yields only empty values, apart from lines a keep
    directive kept;
(b) no value a parser reads from x survives in strip(x).

npm dotenv runs through tests/differential/parse_node.js, with both its
default and its `fast` parser, decoding the input as UTF-8 and as latin-1.
Set it up with `npm ci --prefix tests/differential`.

docker's reader (docker/cli pkg/kvfile, behind `docker run --env-file`) is
small enough to port: see docker_pairs. sh is every shell of /bin/bash,
/bin/dash and /bin/sh that exists, reading the file with `set -a; . ./file`
in a scratch directory, with an empty PATH and nothing on stdin.
"""

from __future__ import annotations

import base64
import io
import json
import os
import re
import shutil
import subprocess
import tempfile
from typing import Dict, Iterator, List, Optional, Tuple

import pytest
from conftest import (
    DIFFERENTIAL_DIR,
    SOUP_MARK,
    Doc,
    corpus_case,
    corpus_names,
    env_documents,
    kept_keys,
    kept_lines,
    leaked_payload,
    marked_soup,
    payload_tags,
    prose_tags,
)
from hypothesis import given, settings

from dotenv_stripout.strip import strip

dotenv = pytest.importorskip("dotenv", reason="python-dotenv is not installed")
from dotenv.parser import parse_stream

Pairs = List[Tuple[bytes, Optional[bytes]]]

# Codecs used to hand bytes to python-dotenv; both map values back to bytes.
CODECS = [("utf-8", "surrogateescape"), ("latin-1", "strict")]


def python_dotenv_pairs(data: bytes) -> Pairs:
    """Every (key, value) binding python-dotenv reads, under each codec."""
    pairs = []  # type: Pairs
    for codec, errors in CODECS:
        for binding in parse_stream(io.StringIO(data.decode(codec, errors))):
            if binding.key is None:
                continue
            value = (
                None if binding.value is None else binding.value.encode(codec, errors)
            )
            pairs.append((binding.key.encode(codec, errors), value))
    return pairs


def python_dotenv_values(data: bytes) -> Dict[bytes, Optional[bytes]]:
    """`dotenv_values()` without interpolation, as the spec's check (a) states."""
    text = data.decode("utf-8", "surrogateescape")
    values = dotenv.dotenv_values(stream=io.StringIO(text), interpolate=False)
    return {
        k.encode("utf-8", "surrogateescape"): None
        if v is None
        else v.encode("utf-8", "surrogateescape")
        for k, v in values.items()
    }


class NodeDotenv:
    """A long-running `node parse_node.js` (one line of JSON per batch)."""

    def __init__(self) -> None:
        self.process = subprocess.Popen(
            ["node", str(DIFFERENTIAL_DIR / "parse_node.js")],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            cwd=str(DIFFERENTIAL_DIR),
        )

    def parse(self, inputs: List[bytes]) -> List[Dict[str, Pairs]]:
        assert self.process.stdin and self.process.stdout
        line = json.dumps([base64.b64encode(x).decode("ascii") for x in inputs])
        self.process.stdin.write(line.encode("ascii") + b"\n")
        self.process.stdin.flush()
        results = json.loads(self.process.stdout.readline())
        return [
            {
                name: [(base64.b64decode(k), base64.b64decode(v)) for k, v in pairs]
                for name, pairs in result.items()
            }
            for result in results
        ]

    def close(self) -> None:
        if self.process.stdin:
            self.process.stdin.close()
        self.process.wait(timeout=10)


@pytest.fixture(scope="module")
def node() -> Iterator[NodeDotenv]:
    if shutil.which("node") is None:
        pytest.skip("node is not on PATH; npm dotenv differential checks need it")
    if not (DIFFERENTIAL_DIR / "node_modules" / "dotenv").is_dir():
        pytest.skip(
            "tests/differential/node_modules is missing: run `npm ci --prefix tests/differential`"
        )
    process = NodeDotenv()
    yield process
    process.close()


# npm dotenv reads the line after `KEY:` (and, for `KEY=`, a quoted value on a
# later line) as KEY's value: `A:\nB=\n` gives A = "B=". In stripped output
# that "value" can only be another kept assignment prefix or blank text (such
# as U+2028, which is not whitespace once decoded as latin-1), so it is allowed.
_SPACE = (
    rb"(?:\s|\xe2\x80[\xa8\xa9]|\xc2[\x85\xa0]|\xef\xbb\xbf)*"  # also as latin-1 bytes
)
_PREFIX = re.compile(
    _SPACE
    + rb"(?:export\s+)?(?:[A-Za-z_][A-Za-z0-9_.-]*|'[A-Za-z_][A-Za-z0-9_.-]*'|\"[A-Za-z_][A-Za-z0-9_.-]*\")\s*[=:]"
    + _SPACE
)
_BLANK = re.compile(_SPACE)


def _unquote(key: bytes) -> bytes:
    return (
        key[1:-1]
        if len(key) > 1 and key[:1] in (b"'", b'"') and key[-1:] == key[:1]
        else key
    )


def check_python_dotenv(data: bytes, output: bytes, generated: bool = False) -> None:
    kept = set(kept_keys(output))
    for key, value in python_dotenv_values(output).items():
        assert value in (None, b"") or _unquote(key) in kept, (
            "(a) python-dotenv reads a value",
            key,
            value,
        )
    for key, value in python_dotenv_pairs(output):
        assert value in (None, b"") or _unquote(key) in kept, (
            "(a) python-dotenv reads a value",
            key,
            value,
        )
    check_values_gone(
        "python-dotenv", python_dotenv_pairs(data), data, output, generated
    )


def check_node(
    parsed_input: Dict[str, Pairs],
    parsed_output: Dict[str, Pairs],
    data: bytes,
    output: bytes,
    generated: bool = False,
) -> None:
    kept = set(kept_keys(output))
    for parser, pairs in parsed_output.items():
        for key, value in pairs:
            ok = key in kept or _BLANK.fullmatch(value) or _PREFIX.fullmatch(value)
            assert ok, ("(a) npm dotenv %s reads a value" % parser, key, value)
    for parser, pairs in parsed_input.items():
        check_values_gone("npm dotenv " + parser, pairs, data, output, generated)


def check_values_gone(
    parser: str, pairs: Pairs, data: bytes, output: bytes, generated: bool = False
) -> None:
    """(b) no value a parser reads from the input survives in the output.

    For the hand-written corpus: no value of 4 or more bytes appears in the
    output, and neither does any line of a multi-line value (such as a
    comment line inside it). Generated documents tag every payload run and
    prose comment uniquely, so there the check is exact: no tag inside a
    value survives (random short values would otherwise collide with
    unrelated text).
    """
    kept = set(kept_keys(output))
    for key, value in pairs:
        if not value or _unquote(key) in kept:
            continue
        if generated:
            for tag in payload_tags(value) + prose_tags(value):
                assert tag not in output, ("(b) %s value survives" % parser, key, value)
            continue
        for piece in [value] + _LINE_BREAKS.split(value):
            # (npm dotenv's `A:\nB=` reads A = "B=": a kept key, not a value)
            if len(piece) >= 4 and not _PREFIX.fullmatch(piece):
                assert piece not in output, (
                    "(b) %s value survives" % parser,
                    key,
                    value,
                )


_LINE_BREAKS = re.compile(rb"\r\n|[\r\n]|\xe2\x80[\xa8\xa9]")


NAMES = corpus_names()


@pytest.mark.parametrize("name", NAMES)
def test_corpus_python_dotenv(name: str) -> None:
    data, _ = corpus_case(name)
    check_python_dotenv(data, strip(data).output)


def test_corpus_npm_dotenv(node: NodeDotenv) -> None:
    inputs = [corpus_case(name)[0] for name in NAMES]
    outputs = [strip(x).output for x in inputs]
    parsed = node.parse(inputs + outputs)
    for i, name in enumerate(NAMES):
        try:
            check_node(parsed[i], parsed[len(NAMES) + i], inputs[i], outputs[i])
        except AssertionError as error:
            raise AssertionError("corpus case %s: %s" % (name, error)) from None


@given(env_documents(allow_risky=True))
def test_generated_python_dotenv(doc: Doc) -> None:
    output = strip(doc.data).output
    check_python_dotenv(doc.data, output, generated=True)
    if doc.safe:  # see test_invariants.test_no_value_byte_survives
        assert leaked_payload(output) == b""


@given(env_documents(allow_risky=True))
def test_generated_npm_dotenv(node: NodeDotenv, doc: Doc) -> None:
    output = strip(doc.data).output
    parsed_input, parsed_output = node.parse([doc.data, output])
    check_node(parsed_input, parsed_output, doc.data, output, generated=True)


# Random fragments, with every MARK a unique `%<n>%`: (a) as above, and (b)
# exactly: no mark inside a value a parser reads from the input survives
# (unless a keep directive kept that line).


def check_marks_gone(parser: str, pairs: Pairs, output: bytes) -> None:
    kept, kept_text = set(kept_keys(output)), b"\n".join(kept_lines(output))
    for key, value in pairs:
        if value and _unquote(key) not in kept:
            for mark in SOUP_MARK.findall(value):
                assert mark not in output or mark in kept_text, (parser, key, value)


@given(marked_soup)
def test_soup_python_dotenv(data: bytes) -> None:
    output = strip(data).output
    check_python_dotenv(data, output, generated=True)
    check_marks_gone("python-dotenv", python_dotenv_pairs(data), output)


@given(marked_soup)
def test_soup_npm_dotenv(node: NodeDotenv, data: bytes) -> None:
    output = strip(data).output
    parsed_input, parsed_output = node.parse([data, output])
    check_node(parsed_input, parsed_output, data, output, generated=True)
    for parser, pairs in parsed_input.items():
        check_marks_gone("npm dotenv " + parser, pairs, output)


# --- docker --env-file -------------------------------------------------------

# Go's unicode.IsSpace, which kvfile trims from the start of each line.
_GO_SPACE = "\t\n\v\f\r \x85\xa0\u1680\u2028\u2029\u202f\u205f\u3000" + "".join(
    chr(c) for c in range(0x2000, 0x200B)
)


def docker_pairs(data: bytes) -> Pairs:
    """What `docker run --env-file` reads (docker/cli pkg/kvfile).

    Lines end at LF (a CR before it is dropped); a BOM at the start of the
    file is dropped; leading whitespace is trimmed; blank lines and lines
    starting with `#` are skipped; the key is everything before the first
    `=` and the value everything after it, quotes and all. A line that is not
    valid UTF-8, or whose key holds a space or a tab, rejects the whole file
    (then docker reads nothing).
    """
    pairs = []  # type: Pairs
    lines = data.split(b"\n")
    if lines[-1] == b"":
        lines.pop()
    for number, raw in enumerate(lines, 1):
        if raw.endswith(b"\r"):
            raw = raw[:-1]
        try:
            text = raw.decode("utf-8")
        except UnicodeDecodeError:
            return []
        if number == 1 and text.startswith("\ufeff"):
            text = text[1:]
        line = text.lstrip(_GO_SPACE)
        if not line or line.startswith("#"):
            continue
        key, separator, value = line.partition("=")
        if not key or " " in key or "\t" in key:
            return []
        if separator:
            pairs.append((key.encode("utf-8"), value.encode("utf-8")))
    return pairs


def check_docker(data: bytes, output: bytes, generated: bool = False) -> None:
    kept = set(kept_keys(output))
    for key, value in docker_pairs(output):
        assert not value or key in kept, ("(a) docker reads a value", key, value)
    check_values_gone("docker", docker_pairs(data), data, output, generated)


@pytest.mark.parametrize("name", NAMES)
def test_corpus_docker(name: str) -> None:
    data, _ = corpus_case(name)
    check_docker(data, strip(data).output)


@given(env_documents(allow_risky=True))
def test_generated_docker(doc: Doc) -> None:
    check_docker(doc.data, strip(doc.data).output, generated=True)


@given(marked_soup)
def test_soup_docker(data: bytes) -> None:
    output = strip(data).output
    check_docker(data, output, generated=True)
    check_marks_gone("docker", docker_pairs(data), output)


# --- POSIX sh -----------------------------------------------------------------

SHELLS = [s for s in ("/bin/bash", "/bin/dash", "/bin/sh") if os.access(s, os.X_OK)]
ENV = shutil.which("env") or "/usr/bin/env"

# Each file is read in a subshell; an EXIT trap prints its environment (also
# after an `exit` or a syntax error) on fd 9, then a separator.
_SH_SCRIPT = (
    "exec 9>&1; i=0; while [ $i -lt %d ]; do "
    '( trap \'%s -0 >&9; printf "\\001END\\001\\000" >&9\' EXIT; set -a; . "./f$i" )'
    " </dev/null >/dev/null 2>&1; i=$((i+1)); done"
)
_SH_ENVIRONMENT = {b"PATH", b"PWD", b"OLDPWD", b"SHLVL", b"HOME", b"_"}


def sh_pairs(shell: str, inputs: List[bytes]) -> List[Pairs]:
    """The variables `set -a; . ./file` sets, for each input, in one shell."""
    inputs = [b""] + inputs  # what the shell defines by itself (bash 5.3: BASH_TRAPSIG)
    with tempfile.TemporaryDirectory() as scratch:
        os.mkdir(os.path.join(scratch, "bin"))  # an empty PATH
        for i, data in enumerate(inputs):
            with open(os.path.join(scratch, "f%d" % i), "wb") as file:
                file.write(data)
        process = subprocess.run(
            [ENV, "-i", "PATH=" + os.path.join(scratch, "bin"), "HOME=" + scratch]
            + [shell, "-c", _SH_SCRIPT % (len(inputs), ENV)],
            cwd=scratch,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=120,
            check=False,  # a file may make the shell exit non-zero
        )
    chunks = process.stdout.split(b"\x01END\x01\x00")
    results = []
    for i in range(len(inputs)):
        pairs = []  # type: Pairs
        for item in chunks[i].split(b"\x00") if i < len(chunks) else []:
            key, separator, value = item.partition(b"=")
            if separator and key not in _SH_ENVIRONMENT:
                pairs.append((key, value))
        results.append(pairs)
    own = {key for key, _ in results[0]}
    return [[(k, v) for k, v in pairs if k not in own] for pairs in results[1:]]


@pytest.fixture(scope="module")
def shells() -> List[str]:
    if not SHELLS:
        pytest.skip("no /bin/bash, /bin/dash or /bin/sh")
    return SHELLS


def check_sh(
    shell: str,
    parsed_input: Pairs,
    parsed_output: Pairs,
    data: bytes,
    output: bytes,
    generated: bool = False,
) -> None:
    kept = set(kept_keys(output))
    for key, value in parsed_output:
        # (`K=\r\n` leaves K = CR: sh does not know CRLF)
        ok = key in kept or _BLANK.fullmatch(value)
        assert ok, ("(a) %s reads a value" % shell, key, value)
    check_values_gone(shell, parsed_input, data, output, generated)


def test_corpus_sh(shells: List[str]) -> None:
    inputs = [corpus_case(name)[0] for name in NAMES]
    outputs = [strip(x).output for x in inputs]
    for shell in shells:
        parsed = sh_pairs(shell, inputs + outputs)
        for i, name in enumerate(NAMES):
            try:
                check_sh(
                    shell, parsed[i], parsed[len(NAMES) + i], inputs[i], outputs[i]
                )
            except AssertionError as error:
                raise AssertionError("corpus case %s: %s" % (name, error)) from None


@settings(max_examples=60)
@given(env_documents(allow_risky=True))
def test_generated_sh(shells: List[str], doc: Doc) -> None:
    output = strip(doc.data).output
    for shell in shells:
        parsed_input, parsed_output = sh_pairs(shell, [doc.data, output])
        check_sh(shell, parsed_input, parsed_output, doc.data, output, generated=True)


@settings(max_examples=60)
@given(marked_soup)
def test_soup_sh(shells: List[str], data: bytes) -> None:
    output = strip(data).output
    for shell in shells:
        parsed_input, parsed_output = sh_pairs(shell, [data, output])
        check_sh(shell, parsed_input, parsed_output, data, output, generated=True)
        check_marks_gone(shell, parsed_input, output)
