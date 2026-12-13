"""The Rust stripper against the Python one: the same output, findings and
notices for every input.

Rust results come from examples/strip_dump.rs, built once and run on many
inputs at a time. Skipped when cargo is not on PATH.
"""

from __future__ import annotations

import json
import shutil
import subprocess
import tempfile
from pathlib import Path
from typing import List

import pytest
from conftest import CORPUS_DIR, env_documents, marked_soup
from hypothesis import given
from hypothesis import strategies as st
from test_invariants import ADVERSARIAL, token_soup
from test_spec import TRICKY

from dotenv_stripout.strip import strip

ROOT = Path(__file__).resolve().parent.parent


def batches(strategy: st.SearchStrategy[bytes]) -> st.SearchStrategy[List[bytes]]:
    return st.lists(strategy, min_size=1, max_size=50)


@pytest.fixture(scope="module")
def strip_dump() -> Path:
    cargo = shutil.which("cargo")
    if cargo is None:
        pytest.skip("cargo is not on PATH")
    command = [cargo, "build", "--quiet", "--example", "strip_dump"]
    built = subprocess.run(
        [*command, "--message-format=json"],
        cwd=str(ROOT),
        check=True,
        stdout=subprocess.PIPE,
    )
    for line in built.stdout.decode("utf-8").splitlines():
        message = json.loads(line)
        if (
            message.get("reason") == "compiler-artifact"
            and message["target"]["name"] == "strip_dump"
        ):
            return Path(message["executable"])
    raise AssertionError("cargo built no strip_dump executable")


def python_dump(data: bytes) -> str:
    """strip()'s result in strip_dump's format."""
    result = strip(data)
    lines = ["output " + result.output.hex()]
    lines += ["finding %d %s %r" % finding for finding in result.findings]
    lines += ["notice %d %s %s" % notice for notice in result.notices]
    return "\n".join(lines) + "\nend\n"


def rust_dumps(strip_dump: Path, inputs: List[bytes]) -> List[str]:
    with tempfile.TemporaryDirectory() as tmp:
        paths = []
        for index, data in enumerate(inputs):
            path = Path(tmp) / ("%d.env" % index)
            path.write_bytes(data)
            paths.append(str(path))
        run = subprocess.run(
            [str(strip_dump), *paths], check=True, stdout=subprocess.PIPE
        )
    dumps, lines = [], []  # type: List[str], List[str]
    for line in run.stdout.decode("utf-8").splitlines(keepends=True):
        lines.append(line)
        if line == "end\n":
            dumps.append("".join(lines))
            lines = []
    assert len(dumps) == len(inputs)
    return dumps


def assert_same(strip_dump: Path, inputs: List[bytes]) -> None:
    for data, rust in zip(inputs, rust_dumps(strip_dump, inputs)):
        assert rust == python_dump(data), data


def test_corpus_and_tricky_inputs(strip_dump: Path) -> None:
    corpus = [path.read_bytes() for path in sorted(CORPUS_DIR.glob("*.env"))]
    assert_same(strip_dump, corpus + [case[0] for case in TRICKY])


@pytest.mark.parametrize("size", [1000, 8 * 1024 + 3])
def test_adversarial_inputs(strip_dump: Path, size: int) -> None:
    assert_same(strip_dump, [make(size) for _, make in sorted(ADVERSARIAL.items())])


@given(batches(env_documents(allow_risky=True).map(lambda doc: doc.data)))
def test_env_documents(strip_dump: Path, inputs: List[bytes]) -> None:
    assert_same(strip_dump, inputs)


@given(batches(st.one_of(marked_soup, token_soup, st.binary(max_size=300))))
def test_soups(strip_dump: Path, inputs: List[bytes]) -> None:
    assert_same(strip_dump, inputs)
