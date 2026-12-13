"""Property tests for the stripper's invariants.

strip() never raises; it is idempotent; its output is a subsequence of its
input; keys survive; no value of 4 or more bytes survives; and it runs in
linear time.
"""

from __future__ import annotations

import gc
import time
from typing import List, Tuple

import pytest
from conftest import Doc, env_documents, is_subsequence, leaked_payload
from hypothesis import example, given
from hypothesis import strategies as st

from dotenv_stripout.strip import strip

# Fragments that exercise every rule; joined at random they make adversarial
# inputs that are far more likely to hit edge cases than uniform bytes.
TOKENS = [
    b"A",
    b"KEY",
    b"k.e-y",
    b"1K",
    b"@@",
    b"export ",
    b"export",
    b"=",
    b":",
    b" ",
    b"\t",
    b"#",
    b"# ",
    b"'",
    b'"',
    b"`",
    b"\\",
    b"\\\\",
    b"\n",
    b"\r",
    b"\r\n",
    b"\x00",
    b"\xe2\x80\xa8",
    b"\xe2\x80\xa9",
    b"\xc2\xa0",
    b"\x0c",
    b"\xef\xbb\xbf",
    b"\xff\xfe",
    b"-----BEGIN ",
    b"-----END ",
    b"-----BEGIN X-----\n",
    b"-----END X-----",
    b"# dotenv-stripout: keep\n",
    b"x",
    b"value",
    b"$",
    b"{",
    b"}",
    b"\xff",
]
token_soup = st.lists(st.sampled_from(TOKENS), max_size=60).map(b"".join)
any_input = st.one_of(
    st.binary(max_size=300),
    token_soup,
    env_documents(allow_risky=True).map(lambda d: d.data),
)


@given(any_input)
@example(b"")
@example(b"\xff\xfe")
@example(b"\r")
@example(b'"')
def test_never_raises_and_keeps_the_contract(data: bytes) -> None:
    result = strip(data)
    assert isinstance(result.output, bytes)
    assert (result.output == data) == (not result.findings)


@given(any_input)
@example(b"# c\rjunk\n# dotenv-stripout: keep\nA=1\n")
@example(b'# c\r@@@="x\ny"\n# dotenv-stripout: keep\nA=1\n')
@example(b"# dotenv-stripout: keep\rjunk\nA=1\n")
def test_idempotent(data: bytes) -> None:
    once = strip(data).output
    assert strip(once).output == once


@given(any_input)
def test_output_is_a_subsequence_of_the_input(data: bytes) -> None:
    assert is_subsequence(strip(data).output, data)


@given(env_documents())
def test_keys_survive(doc: Doc) -> None:
    """Every top-level assignment's prefix (live or commented) survives, in order.

    Documents without "risky" constructs (unterminated quotes, a PEM header
    without an end line, a trailing backslash) never swallow a later key.

    A keep chunk (directive + `KEY=value`) survives whole, or, when an
    earlier unquoted value holds a quote that sh reads as still open at the
    directive (so sh does not read the directive as a comment), as `KEY=`.
    test_keep_directive_keeps_its_line checks keep chunks on their own.
    """
    assert doc.safe
    output = strip(doc.data).output
    position = 0
    for prefix in doc.prefixes:
        found = output.find(prefix, position)
        if found < 0 and b"dotenv-stripout" in prefix:
            prefix = prefix.rsplit(b"\n", 1)[1].split(b"=", 1)[0] + b"="
            found = output.find(prefix, position)
        assert found >= 0, (prefix, output)
        position = found + len(prefix)


# Documents of keep chunks among lines with nothing sh or a dotenv parser
# could read as spanning lines: every keep chunk survives verbatim.
_plain_key = st.from_regex(r"[A-Z][A-Z0-9_]{0,6}", fullmatch=True)
_plain_value = st.from_regex(r"[a-z0-9./:@%+-]{0,12}", fullmatch=True)
_directive = st.sampled_from(
    [
        b"# dotenv-stripout: keep",
        b"#dotenv-stripout:keep",
        b"  ## dotenv-stripout: keep ",
    ]
)


@st.composite
def _keep_documents(draw: st.DrawFn) -> Tuple[bytes, List[bytes]]:
    lines, kept = [], []
    for index in range(draw(st.integers(1, 8))):
        kind = draw(st.integers(0, 3))
        if kind == 0:
            line = draw(_directive) + b"\n%s_%d=%s" % (
                draw(_plain_key).encode(),
                index,
                draw(_plain_value).encode(),
            )
            kept.append(line)
        elif kind == 1:
            line = b"%s=%s" % (draw(_plain_key).encode(), draw(_plain_value).encode())
        elif kind == 2:
            line = b"# note " + draw(_plain_value).encode()
        else:
            line = b""
        lines.append(line)
    newline = draw(st.sampled_from([b"\n", b"\r\n"]))
    bom = draw(st.sampled_from([b"", b"", b"\xef\xbb\xbf"]))
    data = bom + b"".join(line.replace(b"\n", newline) + newline for line in lines)
    return data, [k.replace(b"\n", newline) for k in kept]


@given(_keep_documents())
def test_keep_directive_keeps_its_line(case: Tuple[bytes, List[bytes]]) -> None:
    data, kept = case
    output = strip(data).output
    position = 0
    for chunk in kept:
        found = output.find(chunk, position)
        assert found >= 0, (chunk, output)
        position = found + len(chunk)


@given(env_documents())
def test_no_value_byte_survives(doc: Doc) -> None:
    """Values use an alphabet nothing else uses, so no byte of one may survive.

    This is stronger than the spec's "no value substring of 4 or more bytes
    survives". It covers multi-line quoted, continued, commented-out, PEM and
    CR-separated values, lines after a keep directive's line, and lines that
    no rule recognises.

    Only "safe" documents: after an unterminated quote, every parser re-pairs
    the later quotes, so text the generator meant as a value can really be a
    comment (`A="open` / `#B="` / `# x"` makes `# x"` a comment). Those
    documents are checked against the parsers' own readings in
    test_differential.py instead.
    """
    assert doc.safe
    output = strip(doc.data).output
    assert leaked_payload(output) == b"", output


# --- linear time -----------------------------------------------------------------

MB = 1 << 20


def _repeat(unit: bytes, head: bytes = b"", tail: bytes = b""):  # type: ignore[no-untyped-def]
    """An input of about ``size`` bytes: head + unit * k + tail."""
    return lambda size: (
        head + unit * max(1, (size - len(head) - len(tail)) // len(unit)) + tail
    )


# Inputs built to hit every rule's worst case: long runs, many tiny units,
# unterminated constructs, and nesting that a naive scanner would rescan.
ADVERSARIAL = {
    "quotes": _repeat(b'"'),
    "escaped_quotes": _repeat(b'\\"', head=b'A="'),
    "lone_crs": _repeat(b"\r"),
    "line_separators": _repeat(b"\xe2\x80\xa8"),
    "hashes": _repeat(b"#"),
    "hash_lines": _repeat(b"#\n"),
    "backslash_run": _repeat(b"\\", head=b"A=", tail=b"\n"),
    "continuations": _repeat(b"A=x\\\n"),
    "even_backslash_lines": _repeat(b"A=\\\\\n"),
    "begins": _repeat(b"-----BEGIN "),
    "begin_lines": _repeat(b"A=-----BEGIN X\n"),
    "pem_blocks": _repeat(b"-----BEGIN X-----\n-----END X-----\n"),
    "separators_and_quotes": _repeat(b'@="x"'),
    "line_start_quotes": _repeat(b"'\n"),
    "alternating_quotes": _repeat(b"'\"`"),
    "cr_quote_lines": _repeat(b'A=\r"\n'),
    "escaped_quote_walk": _repeat(b"'x'\n", head=b'K="\\"\n', tail=b'"\n'),
    "long_key": _repeat(b"A", tail=b"=1\n"),
    "long_commented_key": _repeat(b"A", head=b"# "),
    "spaces_after_separator": _repeat(b" ", head=b"A=", tail=b"x"),
    "nbsp_after_separator": _repeat(b"\xc2\xa0", head=b"A="),
    "equals": _repeat(b"="),
    "equals_spaces": _repeat(b"= "),
    "colon_equals": _repeat(b"B", head=b"A:", tail=b"="),
    "export_run": _repeat(b"export "),
    "keep_directives": _repeat(b"# dotenv-stripout: keep\n"),
    "assignments": _repeat(b"KEY=value\n"),
    "segments": _repeat(b"# c\rA=1\n"),
    "dropped_lines": _repeat(b"junk\n"),
    # quotes that some parser does not see, whose lines are walked
    "nested_rule8_quotes": _repeat(b"@=\"\n@='\n@=`\n"),
    "commented_quotes": _repeat(b"# A='x\n@=\"y\n# B=`z\n"),
    "colon_quotes": _repeat(b"A: \"x\nB='y\nC: `z\n"),
    "escaped_alternative_close": _repeat(b"K='a\\'\n@=\"b\n'\n"),
    "line_start_quotes_after_keys": _repeat(b"A=\n\"x\nB:\n'y\n"),
    # 2-byte dropped units (hardening round 1: one finding per unit used to
    # take over 1 s per MB)
    "cr_quote_units": _repeat(b'\r"'),
    "quote_lines": _repeat(b'"\n'),
    "backtick_lines": _repeat(b"`\n"),
    "junk_segments": _repeat(b"x\r"),
    "bare_key_lines": _repeat(b"A\n"),
    "separator_lines": _repeat(b"=\n"),
    "quote_lines_after_key": _repeat(b'"\n', head=b"K=\n"),
    # comments that need the sh reader
    "mid_word_quote_comments": _repeat(b"A=x'\n# c\n"),
    "dquote_comments": _repeat(b'A="x"\n# c\n'),
    "backtick_comments": _repeat(b"A=`x`\n# c\n"),
    "ansi_c_comments": _repeat(b"A=$'x'\n# c\n"),
    "expansion_comments": _repeat(b'A="${X}$(d)"\n# c\n'),
    "cr_comments_with_specials": _repeat(b"\r# c;\n"),
    "quote_and_prose_lines": _repeat(b"'\n#\n"),
    # hardening round 2
    "continued_comments": _repeat(b"\\\n#\n"),
    "colon_unicode_spaces": _repeat(b"\x1c", head=b"A:"),
    "colon_space_then_unicode_spaces": _repeat(b"\xc2\xa0", head=b"A: "),
    "plain_brace_comments": _repeat(b"A=${X}\n# c\n"),
    "escaped_space_comments": _repeat(b"A=\\ #\n# c\n"),
    # review fixes
    "doubled_comment_markers": _repeat(b"# ", tail=b"K=v\n"),
    "doubled_marker_lines": _repeat(b"# # K=v\n"),
    "comment_backslash_lines": _repeat(b"A=x # c\\\n"),
    "dquote_dollar_comments": _repeat(b'A="$"\n# c\n'),
    # each keep directive reads the line alone with a fresh sh reader
    "kept_assignments": _repeat(b"# dotenv-stripout: keep\nA=1\n\n"),
}


def _best_of(runs: int, func, *args) -> float:  # type: ignore[no-untyped-def]
    """The fastest of `runs` calls. The cyclic garbage collector is off while
    timing: its pauses measure the interpreter, not the code under test."""
    best = float("inf")
    enabled = gc.isenabled()
    gc.disable()
    try:
        for _ in range(runs):
            start = time.perf_counter()
            func(*args)
            best = min(best, time.perf_counter() - start)
    finally:
        if enabled:
            gc.enable()
    return best


def _per_line_loop(data: bytes) -> None:
    """About the cheapest per-line Python loop: a measure of interpreter speed."""
    pos, n, out = 0, len(data), []
    while pos < n:
        lf = data.find(b"\n", pos)
        lf = n if lf < 0 else lf
        out.append(data[pos : lf + 1])
        pos = lf + 1
    b"".join(out)


@pytest.fixture(scope="module")
def time_budget() -> float:
    """2 s per MB, scaled up on slower interpreters and machines.

    The slowest input (continued_comments) takes about 1.0 s on CPython 3.13
    and 1.3 s on 3.8 on an Apple M-series laptop, where the budget is about
    2.2 s and 3 s. Shared CI runners run it up to half as fast again, relative
    to the loop. A quadratic blowup on 1 MB takes minutes; test_linear_scaling
    catches gentler growth.
    """
    return max(2.0, 24 * _best_of(3, _per_line_loop, b"#\n" * (MB // 2)))


@pytest.mark.parametrize("name", sorted(ADVERSARIAL))
def test_linear_time(name: str, time_budget: float) -> None:
    data = ADVERSARIAL[name](MB)
    elapsed = _best_of(3, strip, data)  # shared CI runners stall now and then
    assert elapsed < time_budget, "%s: %.2fs for 1 MB (budget %.2fs)" % (
        name,
        elapsed,
        time_budget,
    )


@pytest.mark.parametrize("name", sorted(ADVERSARIAL))
def test_linear_scaling(name: str) -> None:
    """Four times the input takes about four times as long, not sixteen."""
    # Shared CI runners stall now and then: measure again before failing. A
    # quadratic blowup fails every attempt.
    for _ in range(3):
        small = _best_of(3, strip, ADVERSARIAL[name](MB // 4))
        large = _best_of(3, strip, ADVERSARIAL[name](MB))
        if large < 4 * small * 2 + 0.05:
            return
    raise AssertionError(
        "%s: %.3fs for 256 KiB, %.3fs for 1 MiB" % (name, small, large)
    )
