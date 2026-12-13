"""The stripping corpus, plus the strip() API contract.

Each tests/corpus/<name>.env must strip to exactly <name>.expected, and
tests/test_differential.py also reads each pair with python-dotenv, npm dotenv,
docker's `--env-file` reader and POSIX sh. To add a case, write both files by
hand, never by running strip(). If it raises notices or pins down findings, add
it to NOTICES or FINDINGS below. tests/corpus/.gitattributes turns off filters
and line-ending conversion there, so the files stay byte-exact.

Names: audit_* come from the 0.1.3 audit, r1_*/r2_* from the red-team rounds,
review_* from the review of realistic files.
"""

from __future__ import annotations

import copy
import pickle
import re
from pathlib import Path

import pytest
from conftest import corpus_case, corpus_names, is_subsequence

from dotenv_stripout.strip import _MESSAGES, Finding, Notice, StripResult, strip

NAMES = corpus_names()

# Notice codes each case must produce, in order. Cases not listed produce none.
NOTICES = {
    "audit_c3_multiline_values": ["dropped_line", "continuation"],
    "audit_h10_source_file": ["dropped_line"],
    "audit_h2_colon_and_bare_lines": ["dropped_line"],
    "bom_then_junk": ["dropped_line"],
    "continuation_after_quote": ["continuation"],
    "continuation_line_opens_quote": ["continuation"],
    "continuation_multi": ["continuation"],
    "continuation_swallows_comment": ["continuation"],
    "export_variants": ["dropped_line"],
    "keep_lone_cr_in_kept_line": ["keep_multiline"],
    "keep_multiline": ["keep_multiline", "keep_multiline", "continuation"],
    "keep_unused": ["keep_unused", "keep_unused", "keep_unused"],
    "lone_cr_junk_segments": ["dropped_line", "dropped_line"],
    "lone_quote_line": ["dropped_line"],
    "line_separator_after_dropped_key": ["dropped_line"],
    "lone_cr_after_dropped_key": ["dropped_line"],
    "colon_quote_invisible_to_python_dotenv": ["dropped_line"],
    "dropped_key_quote_invisible_to_npm_dotenv": ["dropped_line"],
    "npm_dotenv_unclosed_next_line_quote": ["dropped_line"],
    "npm_dotenv_value_on_next_line": ["dropped_line", "dropped_line"],
    "nul_bytes": ["dropped_line"],
    "pem_bare_block": ["private_key_block"],
    "pem_commented_multiline": ["private_key_block"],
    "pem_mention_in_comment": ["private_key_block", "pem_unterminated"],
    "pem_unterminated": ["pem_unterminated"],
    "ported_strip_line_cases": ["dropped_line"],
    "quoted_key_spanning_lines": ["dropped_line"],
    "table_backslash_continuation": ["continuation"],
    "table_bare_key": ["dropped_line"],
    "table_junk_line": ["dropped_line"],
    "table_unterminated_quote": ["unterminated_quote"],
    "unterminated_at_eof": ["unterminated_quote"],
    "unterminated_in_dropped_line": ["dropped_line", "unterminated_quote"],
    # consecutive dropped units make one finding and one notice
    "unusual_keys": ["dropped_line", "dropped_line"],
    "utf16_be": ["utf16", "dropped_line"],
    "utf16_le": ["utf16", "dropped_line"],
    # hardening round 1
    "r1_assignment_after_line_separator": ["dropped_line"],
    "r1_bom_comment_continues": ["not_a_comment"],
    "r1_bom_comment_opens_quote": ["not_a_comment"],
    "r1_bom_comment_with_command": ["not_a_comment"],
    "r1_bom_dropped_line_keeps_terminator": ["dropped_line"],
    "r1_docker_comment_after_dropped_segment": ["dropped_line"],
    "r1_dropped_line_every_separator_quote": ["dropped_line"],
    "r1_escaped_quote_in_dropped_span": ["dropped_line"],
    "r1_export_quoted_key": ["dropped_line"],
    "r1_export_quoted_key_spanning": ["dropped_line", "unterminated_quote"],
    "r1_keep_unused_before_pem": [
        "keep_unused",
        "private_key_block",
        "pem_unterminated",
    ],
    "r1_keep_unused_in_order": [
        "keep_unused",
        "dropped_line",
        "keep_unused",
        "unterminated_quote",
    ],
    "r1_npm_next_line_escaped_close": ["dropped_line"],
    "r1_pem_begin_in_key": ["dropped_line"],
    "r1_npm_next_line_escaped_close_colon": ["dropped_line"],
    "r1_quoted_key_after_continuation": ["continuation"],
    "r1_quoted_key_escaped_close": ["dropped_line"],
    "r1_quoted_key_escaped_close_multiline": ["dropped_line"],
    "r1_second_assignment_after_keep": ["keep_multiline"],
    "r1_segment_break_before_comment": ["not_a_comment"] * 4,
    "r1_sh_continuation_then_quote": ["continuation", "not_a_comment"],
    "r1_sh_continued_rule8_lines": ["dropped_line"],
    "r1_sh_keep_inside_quote": ["not_a_comment", "not_a_comment"],
    "r1_sh_mid_word_quotes": ["not_a_comment"] * 4,
    "r1_sh_nested_expansion_quote": ["not_a_comment"] * 2,
    "r1_sh_nul_bytes": ["not_a_comment", "not_a_comment"],
    "r1_sh_second_assignment": ["not_a_comment"] * 4,
    "r1_sh_simple_expansions": ["not_a_comment"],
    # hardening round 2 (the narrowed sh reader)
    "r2_docker_control_byte_before_comment": ["dropped_line"],
    "r2_keep_after_unterminated_sh_quote": ["keep_multiline"],
    "r2_line_start_quote_after_non_ascii_value": ["dropped_line"],
    "r2_sh_command_substitution_gives_up": ["not_a_comment"] * 2,
    "r2_sh_dollar_split_by_continuation": ["continuation", "not_a_comment"],
    "r2_sh_dquote_dollar_split_by_continuation": ["not_a_comment"],
    "r2_sh_escaped_space_before_hash": ["not_a_comment"],
    "r2_sh_heredoc_split_by_continuation": ["dropped_line"],
    # independent review fixes
    "review_backslash_in_inline_comment": ["continuation"],
}

# Exact findings (line, kind, key) for cases that pin down kinds and lines.
FINDINGS = {
    "table_simple": [(1, "value", "A")],
    "table_commented_assignment": [(1, "commented_value", "A")],
    "table_bare_key": [(1, "dropped_line", None)],
    "whitespace_only_values": [(1, "whitespace", "A"), (2, "whitespace", "B")],
    "commented_empty_and_whitespace": [(2, "whitespace", "B")],
    "pem_commented_multiline": [
        (1, "private_key_block", "PRIVATE_KEY"),
        (4, "private_key_block", None),
        (7, "private_key_block", "OLD_KEY"),
        (10, "value", "NEXT"),
    ],
    "pem_bare_block": [(1, "private_key_block", None), (5, "value", "NEXT")],
    "audit_c3_multiline_values": [
        (1, "private_key_block", "PRIVATE_KEY"),
        (5, "value", "GOOGLE_CREDENTIALS"),
        (6, "value", "type"),
        (7, "value", "private_key_id"),
        (8, "value", "client_email"),
        (9, "dropped_line", None),
        (10, "value", "SINGLE"),
        (12, "value", "CONT"),
    ],
    "lone_cr_junk_segments": [
        (1, "dropped_line", None),
        (1, "value", "A"),
        (2, "dropped_line", None),
        (3, "value", "B"),
    ],
    "keep_directive": [(3, "value", "SECRET"), (10, "value", "OTHER")],
    "keep_at_eof_line": [],
    "ported_test_data_env": [],
    "empty_file": [],
    "utf16_le": [(1, "dropped_line", None)],
    # a `-----BEGIN ` in a key does not start a block
    "r1_pem_begin_in_key": [
        (1, "value", "KEY-----BEGIN"),
        (3, "dropped_line", None),
        (4, "value", "N"),
        (5, "commented_value", "K-----BEGIN"),
        (8, "value", "M"),
    ],
    "r1_export_quoted_key": [
        (1, "dropped_line", None),
        (9, "value", "A"),
        (11, "value", "N"),
    ],
    "r1_sh_second_assignment": [
        (1, "value", "A"),
        (2, "dropped_line", None),
        (4, "value", "KEY"),
        (5, "dropped_line", None),
        (6, "value", "X"),
        (7, "dropped_line", None),
        (8, "value", "A"),
        (9, "dropped_line", None),
        (11, "value", "N"),
    ],
    "r1_docker_comment_after_dropped_segment": [
        (1, "dropped_line", None),
        (4, "value", "N"),
    ],
}

KINDS = {"value", "commented_value", "dropped_line", "private_key_block", "whitespace"}
CODES = {
    "utf16",
    "dropped_line",
    "not_a_comment",
    "private_key_block",
    "unterminated_quote",
    "pem_unterminated",
    "continuation",
    "keep_multiline",
    "keep_unused",
}


def test_corpus_is_complete() -> None:
    assert len(NAMES) >= 130
    for name in set(NOTICES) | set(FINDINGS):
        assert name in NAMES, name


@pytest.mark.parametrize("name", NAMES)
def test_corpus_output(name: str) -> None:
    data, expected = corpus_case(name)
    assert strip(data).output == expected


@pytest.mark.parametrize("name", NAMES)
def test_corpus_notices(name: str) -> None:
    data, _ = corpus_case(name)
    assert [n.code for n in strip(data).notices] == NOTICES.get(name, [])


@pytest.mark.parametrize("name", sorted(FINDINGS))
def test_corpus_findings(name: str) -> None:
    data, _ = corpus_case(name)
    assert [(f.line, f.kind, f.key) for f in strip(data).findings] == FINDINGS[name]


@pytest.mark.parametrize("name", NAMES)
def test_corpus_contract(name: str) -> None:
    """Invariants that hold for every corpus file (test_invariants fuzzes them)."""
    data, _ = corpus_case(name)
    result = strip(data)
    assert (result.output == data) == (not result.findings)
    assert is_subsequence(result.output, data)
    assert strip(result.output).output == result.output
    lines = data.count(b"\n") + 1
    for finding in result.findings:
        assert finding.kind in KINDS
        assert 1 <= finding.line <= lines
        assert finding.key is None or re.fullmatch(
            r"[A-Za-z_][A-Za-z0-9_.-]*", finding.key
        )
    for notice in result.notices:
        assert notice.code in CODES
        assert 1 <= notice.line <= lines
    assert [n.line for n in result.notices] == sorted(n.line for n in result.notices)
    assert [f.line for f in result.findings] == sorted(f.line for f in result.findings)


@pytest.mark.parametrize("name", NAMES)
def test_notice_messages_hold_no_input_bytes(name: str) -> None:
    """A message is a fixed text, optionally prefixed by `KEY: `."""
    data, _ = corpus_case(name)
    result = strip(data)
    keys = {f.key for f in result.findings if f.key} | set(
        re.findall(r"[A-Za-z_][A-Za-z0-9_.-]*", data.decode("latin-1"))
    )
    fixed = set(_MESSAGES.values())
    for notice in result.notices:
        message = notice.message
        if message not in fixed:
            key, _, rest = message.partition(": ")
            assert rest in fixed and key in keys, message
        assert notice.message.isascii()


def test_utf16_message() -> None:
    (notice,) = [
        n for n in strip("A=1\n".encode("utf-16")).notices if n.code == "utf16"
    ]
    assert notice.message == "file looks like UTF-16; save it as UTF-8"


def test_notice_names_the_key() -> None:
    result = strip(b'API_TOKEN="never closed\nB=2\n')
    assert result.notices == (
        Notice(
            1,
            "unterminated_quote",
            "API_TOKEN: quote is never closed; removed everything to the end of the file",
        ),
    )


def test_notice_never_contains_the_value() -> None:
    secret = b"sk_live_0123456789abcdef"
    inputs = [
        b"A=" + secret + b"\\\nmore\n",
        b'A="' + secret + b"\n",
        b"A=-----BEGIN " + secret + b"\n",
        secret + b"\n",
        b"# dotenv-stripout: keep\nA='" + secret + b"\nb'\n",
        b"# dotenv-stripout: keep\n" + secret + b"\n",
    ]
    for data in inputs:
        result = strip(data)
        assert result.notices
        for notice in result.notices:
            assert secret.decode() not in notice.message
            assert "sk_live" not in notice.message


# --- tricky inputs -----------------------------------------------------------

# Short inputs whose output is easy to get wrong: (input, output, why).
TRICKY = [
    (b"A=1\n", b"A=\n", "plain assignment"),
    (
        b"  A = 1 \n",
        b"  A =\n",
        "indent and spaces before the separator are kept; the value and trailing spaces go",
    ),
    (b"A=1\r\nB=2\r\n", b"A=\r\nB=\r\n", "CRLF is kept"),
    (b"A=1", b"A=", "no newline is added"),
    (b"A=1\n\n# c\n", b"A=\n\n# c\n", "blank lines and prose comments are kept"),
    (b"A=x # note\n", b"A=\n", "an inline comment is part of the value"),
    (b"A: secret\n", b"A:\n", "KEY: value (Ruby dotenv, godotenv, compose)"),
    (b"URL:http://h=1\n", b"URL:\n", "the first separator wins"),
    (b'K="l1\nl2=x\nl3"\nB=2\n', b"K=\nB=\n", "a quoted value spans lines"),
    (b"K='it\\'s\nC=c'\nD=4\n", b"K=\nD=\n", "\\' does not close the quote"),
    (
        b'K="open\nB=2\n',
        b"K=\n",
        "unclosed quote: removed to EOF, notice unterminated_quote",
    ),
    (b"A=abc\\\nhunter2\n", b"A=\n", "sh continuation, notice continuation"),
    (
        b"A=don't\nB=2\nC=it's\nD=4\n",
        b"A=\nB=\nC=\nD=\n",
        "mid-word quotes do not extend a value; lines inside sh's quote keep their keys",
    ),
    (
        b"NAME=Harrison's\n# secret'\nN=1\n",
        b"NAME=\nN=\n",
        "sh reads line 2 inside a quote, so it is no comment: notice not_a_comment",
    ),
    (
        b"NAME=Joe's\n# c\n",
        b"NAME=\n# c\n",
        "a quote that never closes is a syntax error: sh runs nothing after it",
    ),
    (
        b"A=x # it's\n# c\n",
        b"A=\n# c\n",
        "after  # sh reads a comment, so the apostrophe opens nothing",
    ),
    (
        b"K='a\\'b'\nB=s'\nC=3\n",
        b"K=\nB=\nC=\n",
        "sh would re-open the quote on line 2; dotenv parsers do not",
    ),
    (
        b'KEY=\\\n"line1\n# secret\n"\nN=1\n',
        b"KEY=\nN=\n",
        "sh continues line 1 into line 2, where a quote opens",
    ),
    (
        b'KEY="${X:-"}\n# s\n"}"\nN=1\n# c\n',
        b"KEY=\nN=\n",
        "sh nests quotes in ${...}; not followed, so every later comment goes",
    ),
    (b"# A=old\n", b"# A=\n", "commented-out value"),
    (b"KEY\n", b"", "a bare key is dropped"),
    (b"\xef\xbb\xbfA=1\n", b"\xef\xbb\xbfA=\n", "a UTF-8 BOM is copied"),
    (
        b"\xef\xbb\xbf# Settings\nN=1\n",
        b"\xef\xbb\xbf# Settings\nN=\n",
        "sh reads <BOM># as a command, which here can do nothing",
    ),
    (
        b"\xef\xbb\xbf# x;B=s\nN=1\n",
        b"\xef\xbb\xbf\nN=\n",
        "but ; would run B=s: notice not_a_comment",
    ),
    (b"A=\xff\xfe\n", b"A=\n", "bytes are never decoded"),
    (b"junk line\n", b"", "unrecognised lines are dropped"),
    (b"A=1\rB=2\n", b"A=\n", "a lone CR inside a value: the value runs to the LF"),
    (
        b"# note\rSECRET=x\n",
        b"# note\rSECRET=\n",
        "a lone CR inside a comment starts a new segment",
    ),
    (
        b"# note\xe2\x80\xa8KEY=secret\n",
        b"# note\xe2\x80\xa8KEY=\n",
        "so does U+2028 (npm dotenv)",
    ),
    (
        b"x\r#y!=secret\nN=1\n",
        b"N=\n",
        "docker reads x\\r#y! as a key: the # does not start the line",
    ),
    (
        b"KEY=-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjE=\nAAAA\n-----END OPENSSH PRIVATE KEY-----\nNEXT=1\n",
        b"KEY=\nNEXT=\n",
        "a PEM value runs through its -----END  line",
    ),
    (
        b"-----BEGIN CERTIFICATE-----\nMIIB\nabcd=\n-----END CERTIFICATE-----\nNEXT=1\n",
        b"NEXT=\n",
        "a bare private key block is dropped",
    ),
    (
        b"KEY-----BEGIN =x\n-----END X\nN=1\n",
        b"KEY-----BEGIN =\nN=\n",
        "a -----BEGIN  in a key starts no block",
    ),
    (
        b"KEY=\n\"abc\n# secret\"\nB=1\nC:\n  'x\n# s'\nD=1\n",
        b"KEY=\nB=\nC:\nD=\n",
        "npm dotenv reads a quoted value on a later line for an empty KEY=",
    ),
    (
        b'KEY=\n"abc\n# secret\\"\nN=1\n',
        b"KEY=\nN=\n",
        "npm dotenv's regex backtracks to an escaped closing quote",
    ),
    (
        b'B:\nKEY="x\nI="\n# s\n"\nN=1\n',
        b"B:\nKEY=\nN=\n",
        "npm dotenv reads line 2 as B's value, so it never sees KEY's quote",
    ),
    (
        b'A=x\rB="multi\n# secret"\nC=3\n',
        b"A=\nC=\n",
        'after a lone CR, B="... opens a value for python-dotenv and npm dotenv',
    ),
    (
        b"A=x\r'E'=\"l1\n# s\n\"\nC=1\n",
        b"A=\nC=\n",
        "after a lone CR, python-dotenv reads the quoted key 'E', then a value",
    ),
    (
        b'A="x" B="l1\n# s\n"\nC=1\n',
        b"A=\nC=\n",
        "godotenv and sh start another assignment after a closing quote",
    ),
    (
        b'A=abc\\\nB="multi\n# secret"\nC=3\n',
        b"A=\nC=\n",
        "a continued line is still a line for dotenv parsers",
    ),
    (
        b"K='abc\\\\'\nB=\"multi\n'\n# secret\"\nC=1\n",
        b"K=\nC=\n",
        "python-dotenv closes at \\\\'; the rest of its reading is covered too",
    ),
    (
        b'KEY: "abc\nB="multi\n# secret"\n"\nC=1\n',
        b"KEY:\nC=\n",
        "python-dotenv sees no quote after :, so line 2 opens B's value",
    ),
    (
        b'A: \xc2\xa0="s\n# t"\nN=1\n',
        b"A:\nN=\n",
        "python-dotenv reads key A:, Unicode whitespace, = and a quote",
    ),
    (
        b"# OLD='open\n@@@='\n# secret'\nB=1\n",
        b"# OLD=\nB=\n",
        "a quote in a comment does not hide line 2 from parsers",
    ),
    (
        b"export '\n# x'=secret\nN=1\n",
        b"N=\n",
        "python-dotenv reads a quoted key after export, over two lines",
    ),
    (
        b"'K\n# x\\'=secret\nN=1\n",
        b"N=\n",
        "python-dotenv's quoted key ignores the backslash and closes there",
    ),
    (
        b"# dotenv-stripout: keep\nURL=https://x.org\nTOKEN=abc\n",
        b"# dotenv-stripout: keep\nURL=https://x.org\nTOKEN=\n",
        "# dotenv-stripout: keep keeps the next line as it is",
    ),
    (
        b'# dotenv-stripout: keep\nCERT="line1\nline2"\nA=1\n# dotenv-stripout: keep\nB=abc\\\ndef\n',
        b"# dotenv-stripout: keep\nCERT=\nA=\n# dotenv-stripout: keep\nB=\n",
        "but not a multi-line value (notice keep_multiline)",
    ),
    (
        b'# dotenv-stripout: keep\nURL="a" B="s\n# t"\n',
        b"# dotenv-stripout: keep\nURL=\n",
        "nor a line whose second assignment spans lines",
    ),
    (
        b"#A=1\n## B = 2\n# export C=3\n# D_E: 4\n# Note: 5\n",
        b"#A=\n## B =\n# export C=\n# D_E:\n# Note: 5\n",
        "commented-out forms; # Note: and # TODO: stay prose",
    ),
    (
        b'# K="-----BEGIN X-----\n# MIIE\n# -----END X-----"\nN=1\n',
        b"# K=\nN=\n",
        "a commented-out private key",
    ),
    (
        b"1KEY=\"a\n# b\"\n@@@='c\n# d'\nN=1\n",
        b"N=\n",
        "keys only some parsers accept: their quoted values are consumed",
    ),
    (b"\xff\xfeA\x00=\x001\x00\n\x00", b"", "UTF-16: notice utf16, lines dropped"),
    (
        b"# paste it with the -----BEGIN line\nA=1\nB=2\n",
        b"",
        "fail closed: a -----BEGIN  with no -----END  removes the rest",
    ),
]


@pytest.mark.parametrize("data, expected, why", TRICKY, ids=[t[2] for t in TRICKY])
def test_tricky_input(data: bytes, expected: bytes, why: str) -> None:
    assert strip(data).output == expected


# --- API -----------------------------------------------------------------------


def test_result_types() -> None:
    result = strip(b"A=1\n")
    assert isinstance(result, StripResult)
    assert isinstance(result.output, bytes)
    assert isinstance(result.findings, tuple) and isinstance(result.notices, tuple)
    assert result == StripResult(b"A=\n", (Finding(1, "value", "A"),), ())
    assert result.findings[0] == Finding(line=1, kind="value", key="A")


def test_records_are_frozen_value_objects() -> None:
    finding = Finding(1, "value", "A")
    with pytest.raises(AttributeError):
        finding.line = 2  # type: ignore[misc]
    with pytest.raises(AttributeError):
        del finding.kind
    assert finding == Finding(1, "value", "A")
    assert finding != Finding(1, "value", "B")
    assert finding == (1, "value", "A")  # a namedtuple
    assert hash(finding) == hash(Finding(1, "value", "A"))
    assert repr(finding) == "Finding(line=1, kind='value', key='A')"
    assert repr(Notice(2, "c", "m")) == "Notice(line=2, code='c', message='m')"
    assert pickle.loads(pickle.dumps(finding)) == finding
    assert copy.deepcopy(strip(b"A=1\n")) == strip(b"A=1\n")
    with pytest.raises(TypeError):
        Finding(1, "value")  # type: ignore[call-arg]
    with pytest.raises(TypeError):
        Finding(1, "value", "A", "extra")  # type: ignore[call-arg]
    with pytest.raises(TypeError):
        Finding(1, "value", key="A", line=2)  # type: ignore[misc]


@pytest.mark.parametrize("make", [bytes, bytearray, memoryview])
def test_accepts_bytes_like(make: type) -> None:
    result = strip(make(b"A=1\n"))
    assert result.output == b"A=\n" and type(result.output) is bytes


def test_output_equals_input_iff_no_findings() -> None:
    for data in [b"", b"A=\n", b"# c\n", b"\n\n", b"A=1\n", b" \n", b"x\n"]:
        result = strip(data)
        assert (result.output == data) == (not result.findings)


def test_imports_nothing_heavy() -> None:
    """strip.py is on the filter's hot path: it must not pull in heavy modules."""
    import subprocess
    import sys

    code = (
        "import sys; before = set(sys.modules); import dotenv_stripout.strip; "
        "new = set(sys.modules) - before; "
        "print(','.join(sorted(m for m in new if not m.startswith('dotenv_stripout'))))"
    )
    out = subprocess.run(
        [sys.executable, "-c", code],
        capture_output=True,
        text=True,
        check=True,
        env=_child_env(),
    ).stdout.strip()
    heavy = {"dataclasses", "inspect", "typing", "argparse", "subprocess", "ast"}
    assert not heavy & set(out.split(",")), out


def _child_env() -> dict:
    import os

    env = dict(os.environ)
    root = str(Path(__file__).resolve().parent.parent)
    env["PYTHONPATH"] = root + os.pathsep + env.get("PYTHONPATH", "")
    return env
