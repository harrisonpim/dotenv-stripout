"""Shared test helpers.

Test modules import these with ``from conftest import ...`` (pytest puts this
directory on sys.path in its default "prepend" import mode).

The hypothesis strategies here build .env documents in which every value
byte that matters comes from PAYLOAD, an alphabet that never appears in keys,
comments, the keep directive or any other text the stripper may keep. So "no
payload byte in the output" is a stronger check than the spec's "no value
substring of 4 or more bytes survives".
"""

from __future__ import annotations

import os
import re
from pathlib import Path
from typing import List, NamedTuple, Optional, Tuple

from hypothesis import HealthCheck, settings
from hypothesis import strategies as st

TESTS_DIR = Path(__file__).resolve().parent
CORPUS_DIR = TESTS_DIR / "corpus"
DIFFERENTIAL_DIR = TESTS_DIR / "differential"

# Hypothesis profiles: "dev" by default; DOTENV_STRIPOUT_HYPOTHESIS_PROFILE=thorough
# runs 5000 examples per property (a few minutes).
settings.register_profile(
    "dev",
    deadline=None,
    max_examples=300,
    suppress_health_check=[HealthCheck.too_slow],
    # Reproducible runs in CI (older hypothesis releases, as on Python 3.8,
    # do not derandomise there on their own).
    derandomize=bool(os.environ.get("CI")),
)
settings.register_profile(
    "thorough",
    deadline=None,
    max_examples=5000,
    suppress_health_check=[HealthCheck.too_slow],
)
settings.load_profile(os.environ.get("DOTENV_STRIPOUT_HYPOTHESIS_PROFILE", "dev"))


def corpus_names() -> List[str]:
    """Names of the corpus cases: tests/corpus/<name>.env + <name>.expected."""
    return sorted(p.stem for p in CORPUS_DIR.glob("*.env"))


def corpus_case(name: str) -> Tuple[bytes, bytes]:
    return (CORPUS_DIR / (name + ".env")).read_bytes(), (
        CORPUS_DIR / (name + ".expected")
    ).read_bytes()


def is_subsequence(needle: bytes, haystack: bytes) -> bool:
    """True if ``needle`` is an ordered (not necessarily contiguous) subsequence."""
    it = iter(haystack)
    return all(byte in it for byte in needle)


_KEEP_LINE = re.compile(
    rb"^(?:\xef\xbb\xbf)?[ \t]*#+[ \t]*dotenv-stripout:[ \t]*keep[ \t]*\r?\n(.*)$",
    re.MULTILINE,
)
_KEY_OF_LINE = re.compile(rb"[ \t]*(?:export[ \t]+)?['\"]?([A-Za-z_][A-Za-z0-9_.-]*)")


def kept_lines(output: bytes) -> List[bytes]:
    """The lines a keep directive kept verbatim in ``output``."""
    return [match.group(1) for match in _KEEP_LINE.finditer(output)]


def kept_keys(output: bytes) -> List[bytes]:
    """Keys of the lines a keep directive kept verbatim in ``output``."""
    keys = []
    for match in _KEEP_LINE.finditer(output):
        key = _KEY_OF_LINE.match(match.group(1))
        if key:
            keys.append(key.group(1))
    return keys


# --- alphabets ---------------------------------------------------------------

# Value bytes. Disjoint from keys (A-Z 0-9 _ . -), prose (PROSE), `export`,
# the UTF-8 of the BOM, NBSP, U+2028 and U+2029,
# `dotenv-stripout: keep`, the PEM markers and the structural characters.
# Every run of payload in a generated document then gets a unique tag
# `~<code>~` (see payload_tags), so a test can trace a value a parser reads.
PAYLOAD_ASCII = b"abcfgh!%&*+,/;<>?@^|"
PAYLOAD_UNITS = [bytes([b]) for b in PAYLOAD_ASCII] + [b"\xc3\xb1", b"\xff", b"\xfe"]
PAYLOAD = frozenset(PAYLOAD_ASCII + b"~\xc3\xb1\xff\xfe")
# Prose comment words: letters in none of PAYLOAD, `export` or the directive.
# Each prose comment also carries a unique tag `q<letters>q` (see prose_tags),
# so a test can tell when a parser reads a comment that was kept as a value.
PROSE = b"jlmwyz"
KEPT_VALUE = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
SEGMENT_BREAKS = [b"\r", b"\xe2\x80\xa8", b"\xe2\x80\xa9"]
PEM_BEGIN = b"-----BEGIN RSA PRIVATE KEY-----"
PEM_END = b"-----END RSA PRIVATE KEY-----"

payload_char = st.sampled_from(PAYLOAD_UNITS)
payload_word = st.lists(payload_char, min_size=1, max_size=6).map(b"".join)
indent = st.sampled_from([b"", b"", b"", b" ", b"  ", b"\t"])
spaces = st.sampled_from([b"", b"", b" ", b"  ", b"\t"])
newline = st.sampled_from([b"\n", b"\n", b"\n", b"\r\n"])


def leaked_payload(output: bytes) -> bytes:
    """The payload bytes present in ``output`` (empty if none leaked)."""
    return bytes(sorted(set(output) & PAYLOAD))


class Doc(NamedTuple):
    data: bytes
    prefixes: Tuple[bytes, ...]  # bytes expected in the output, in order
    safe: bool  # True if no construct may swallow a later key


class _Chunk(NamedTuple):
    data: bytes
    prefix: Optional[bytes]  # expected verbatim in the output
    safe: bool = True


@st.composite
def key_name(draw: st.DrawFn, index: int) -> bytes:
    first = draw(st.sampled_from(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ_"))
    rest = draw(
        st.lists(
            st.sampled_from(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_.-"), max_size=5
        )
    )
    return bytes([first, *rest]) + b"_%d" % index


@st.composite
def unquoted_value(
    draw: st.DrawFn, breaks: bool = True, comments: bool = True
) -> bytes:
    """A single-line unquoted value: starts with payload, never ends with `\\`.

    Quotes appear only straight after a payload character (mid-word, like
    `Harrison's`), so no rule can read them as opening a quoted span. With
    ``comments=False`` it holds no ` #` (an inline comment).
    """
    parts = [draw(payload_word)]
    extras = [b" ", b"\t", b"=", b":", b"$", b"{", b"}", b"\\"]
    if comments:
        extras.append(b" #")
    if breaks:
        extras += SEGMENT_BREAKS
    for _ in range(draw(st.integers(0, 4))):
        parts.append(draw(st.sampled_from(extras)))
        parts.append(draw(payload_word))
        if draw(st.booleans()):
            parts.append(draw(st.sampled_from([b"'", b'"', b"`"])) + draw(payload_word))
    return b"".join(parts)


@st.composite
def quoted_value(draw: st.DrawFn, comment_lines: bool = False) -> bytes:
    """A quoted value, possibly over several lines, always closed."""
    quote = draw(st.sampled_from([b'"', b"'", b"`"]))
    others = [q for q in (b'"', b"'", b"`") if q != quote]
    parts = [quote, draw(st.one_of(st.just(b""), payload_word))]
    for _ in range(draw(st.integers(0, 5))):
        kind = draw(st.integers(0, 5))
        if kind == 0:
            line_head = draw(st.sampled_from([b"", b"# ", b"KEYLIKE=", b"  ", b"#"]))
            if comment_lines:
                line_head = b"# " + line_head
            parts.append(draw(st.sampled_from([b"\n", b"\r\n", b"\r"])) + line_head)
        elif kind == 1:
            parts.append(draw(st.sampled_from([b" ", b"\t", b"#", b"=", b":", b" # "])))
        elif kind == 2:  # an escaped quote or another quote char, after payload
            parts.append(
                draw(payload_word) + draw(st.sampled_from([b"\\" + quote] + others))
            )
        parts.append(draw(payload_word))
    parts.append(quote)
    parts.append(
        draw(
            st.sampled_from(
                [b"", b"", b" # " + draw(payload_word), b" " + draw(payload_word)]
            )
        )
    )
    return b"".join(parts)


@st.composite
def continued_value(draw: st.DrawFn) -> bytes:
    """An unquoted value continued over lines with a trailing backslash.

    The first line holds no inline comment: a trailing backslash inside one
    is not a continuation, so the lines
    after it would not be part of the value."""
    lines = [draw(unquoted_value(breaks=False, comments=False))]
    for _ in range(draw(st.integers(1, 3))):
        head = draw(st.sampled_from([b"", b"# ", b"KEYLIKE=", b"  "]))
        lines.append(head + draw(payload_word))
    return b"\\\n".join(lines)


@st.composite
def pem_value(draw: st.DrawFn, comment: bool = False) -> bytes:
    body_char = st.sampled_from(list(b"abcfgh+/"))
    body = draw(
        st.lists(
            st.lists(body_char, min_size=1, max_size=12).map(bytes),
            min_size=1,
            max_size=4,
        )
    )
    if draw(st.booleans()):
        body[-1] += b"=="
    nl = draw(newline)
    hash_ = b"# " if comment else b""
    lines = [PEM_BEGIN] + [hash_ + line for line in body] + [hash_ + PEM_END]
    text = nl.join(lines)
    if draw(st.booleans()):
        text = b'"' + text + b'"'
    return text


def json_value() -> st.SearchStrategy[bytes]:
    # Field names avoid payload letters: an earlier unclosed quote can turn
    # them into quoted keys, which are kept.
    field = st.tuples(st.sampled_from([b"type", b"token_uri", b"user"]), payload_word)
    return st.lists(field, min_size=1, max_size=3).map(
        lambda fields: (
            b"'{\n" + b",\n".join(b'  "%s": "%s"' % (k, v) for k, v in fields) + b"\n}'"
        )
    )


@st.composite
def assignment(draw: st.DrawFn, index: int) -> _Chunk:
    key = draw(key_name(index))
    style = draw(st.integers(0, 4))
    quoted_key = {0: key, 1: key, 2: key, 3: b"'" + key + b"'", 4: b'"' + key + b'"'}[
        style
    ]
    export = draw(st.sampled_from([b"", b"", b"export ", b"export\t"]))
    separator = draw(st.sampled_from([b"=", b"=", b"=", b":"]))
    prefix = draw(indent) + export + quoted_key + draw(spaces) + separator
    value = draw(
        st.one_of(
            st.sampled_from([b"", b" ", b"\t"]),
            unquoted_value(),
            spaces.flatmap(lambda s: unquoted_value().map(lambda v: s + v)),
            spaces.flatmap(lambda s: quoted_value().map(lambda v: s + v)),
            continued_value(),
            pem_value(),
            json_value(),
        )
    )
    return _Chunk(prefix + value, prefix)


@st.composite
def commented_assignment(draw: st.DrawFn, index: int) -> _Chunk:
    hashes = draw(st.sampled_from([b"#", b"# ", b"## ", b"#\t"]))
    if draw(st.booleans()):
        key = draw(key_name(index))
        prefix = (
            draw(indent)
            + hashes
            + draw(st.sampled_from([b"", b"export "]))
            + key
            + draw(spaces)
            + b"="
        )
        value = draw(
            st.one_of(
                st.just(b""),
                unquoted_value(),
                quoted_value(comment_lines=True),
                pem_value(comment=True),
            )
        )
    else:  # `# UPPER_KEY: value`: the key needs a `_` or a digit, which key_name has
        key = (
            b"K"
            + bytes(draw(st.lists(st.sampled_from(b"ABCXYZ"), max_size=4)))
            + b"_%d" % index
        )
        prefix = draw(indent) + hashes + key + draw(spaces) + b":"
        value = draw(st.one_of(st.just(b""), unquoted_value()))
    return _Chunk(prefix + value, prefix)


_PROSE_TAG = re.compile(rb"q[jlmwyz]+q")
_PAYLOAD_TAG = re.compile(rb"~[abcfgh]+~")
_PAYLOAD_RUN = re.compile(rb"(?:[abcfgh!%&*+,/;<>?@^|]|\xc3\xb1|\xff|\xfe)+")


def prose_tags(data: bytes) -> List[bytes]:
    """The unique tags of the prose comments in ``data``."""
    return _PROSE_TAG.findall(data)


def payload_tags(data: bytes) -> List[bytes]:
    """The unique tags of the payload runs in ``data``."""
    return _PAYLOAD_TAG.findall(data)


def _code(number: int, letters: bytes) -> bytes:
    digits = b""
    while True:
        number, digit = divmod(number, len(letters))
        digits += letters[digit : digit + 1]
        if not number:
            return digits


def _tag(number: int) -> bytes:
    return b"q" + _code(number, PROSE) + b"q"


def _tag_payload(data: bytes) -> bytes:
    """Append a unique `~<code>~` to every payload run (payload bytes only,
    so no rule reads the document differently)."""
    numbers = iter(range(1 << 30))
    return _PAYLOAD_RUN.sub(
        lambda m: m.group(0) + b"~" + _code(next(numbers), b"abcfgh") + b"~", data
    )


@st.composite
def prose(draw: st.DrawFn, number: int) -> bytes:
    words = draw(
        st.lists(
            st.lists(st.sampled_from(PROSE), min_size=1, max_size=6).map(bytes),
            max_size=3,
        )
    )
    head = draw(st.sampled_from([b"", b"", b"NOTE: ", b"TODO: "]))
    hashes = draw(st.sampled_from([b"#", b"# ", b"## "]))
    return draw(indent) + hashes + head + b" ".join([_tag(number)] + words)


@st.composite
def dropped(draw: st.DrawFn) -> _Chunk:
    """Lines no rule recognises: all of them must vanish."""
    kind = draw(st.integers(0, 4))
    if kind == 0:  # junk starting with a symbol
        text = draw(st.sampled_from([b"!", b"%", b"&", b"@@", b"*"])) + draw(
            payload_word
        )
    elif kind == 1:  # a bare key
        text = draw(key_name(9999))
    elif kind == 2:  # keys only python-dotenv / npm dotenv accept, with quotes
        text = draw(st.sampled_from([b"@@@=", b"1KEY=", b"1KEY: ", b"a b="])) + draw(
            quoted_value()
        )
    elif kind == 3:  # npm dotenv reads a quoted value on a later line for `KEY=`
        key = draw(key_name(7777)) + draw(st.sampled_from([b"=", b":"]))
        blank = draw(st.sampled_from([b"", b"\n", b"\n  \n"]))
        text = key + draw(newline) + blank + draw(indent) + draw(quoted_value())
    else:  # a bare private key block
        text = draw(pem_value())
        if text.startswith(b'"'):
            text = text[1:-1]
    return _Chunk(text, None)


@st.composite
def segmented_line(draw: st.DrawFn, index: int) -> _Chunk:
    """Segments joined by lone CR / U+2028 / U+2029, maybe ending in an assignment."""
    segments = []
    for _ in range(draw(st.integers(1, 3))):
        kind = draw(st.integers(0, 2))
        if kind == 0:
            segments.append(draw(spaces))
        elif kind == 1:
            segments.append(draw(prose(index * 8 + len(segments))))
        else:
            segments.append(draw(st.sampled_from([b"!", b"@@"])) + draw(payload_word))
    pieces = []
    for segment in segments:
        pieces.append(segment + draw(st.sampled_from(SEGMENT_BREAKS)))
    tail = draw(st.integers(0, 2))
    if tail == 0:
        key = draw(key_name(index))
        prefix = key + b"="
        return _Chunk(b"".join(pieces) + prefix + draw(unquoted_value()), prefix)
    if tail == 1:
        key = draw(key_name(index))
        prefix = b"# " + key + b"="
        return _Chunk(b"".join(pieces) + prefix + draw(unquoted_value()), prefix)
    return _Chunk(b"".join(pieces) + draw(prose(index * 8 + 7)), None)


@st.composite
def kept(draw: st.DrawFn, index: int) -> _Chunk:
    key = draw(key_name(index))
    # unique, so that one kept line never matches another line's value
    value = (
        bytes(draw(st.lists(st.sampled_from(KEPT_VALUE), max_size=8))) + b"Z%d" % index
    )
    directive = draw(
        st.sampled_from(
            [
                b"# dotenv-stripout: keep",
                b"#dotenv-stripout:keep",
                b"  ## dotenv-stripout: keep ",
            ]
        )
    )
    line = key + b"=" + value
    return _Chunk(directive + b"\n" + line, directive + b"\n" + line)


@st.composite
def risky(draw: st.DrawFn) -> _Chunk:
    """Constructs that may legitimately swallow later keys (fail closed)."""
    key = draw(key_name(8888))
    word = draw(payload_word)
    text = draw(
        st.sampled_from(
            [
                key + b'="never closed ' + word,
                key
                + b"='"
                + word
                + b"\\\\'",  # python-dotenv closes here; this rule does not
                key + b"=" + PEM_BEGIN + word,
                b"# " + key + b"='open " + word,
                b'@@@="open ' + word,
                key + b"=" + word + b"\\",  # continues onto the next line
                b"# mentions " + PEM_BEGIN,
            ]
        )
    )
    return _Chunk(text, None, safe=False)


@st.composite
def env_documents(
    draw: st.DrawFn, allow_risky: bool = False, allow_keep: bool = True
) -> Doc:
    """A .env document plus the prefixes that must survive in the output."""
    kinds = [
        "blank",
        "prose",
        "assignment",
        "assignment",
        "commented",
        "dropped",
        "segmented",
    ]
    if allow_keep:
        kinds.append("kept")
    if allow_risky:
        kinds.append("risky")
    chunks = []
    for index in range(draw(st.integers(0, 8))):
        kind = draw(st.sampled_from(kinds))
        if kind == "blank":
            chunk = _Chunk(draw(spaces), None)
        elif kind == "prose":
            chunk = _Chunk(draw(prose(index * 8)), None)
        elif kind == "assignment":
            chunk = draw(assignment(index))
        elif kind == "commented":
            chunk = draw(commented_assignment(index))
        elif kind == "dropped":
            chunk = draw(dropped())
        elif kind == "segmented":
            chunk = draw(segmented_line(index))
        elif kind == "kept":
            chunk = draw(kept(index))
        else:
            chunk = draw(risky())
        chunks.append(chunk)
    data = b""
    for i, chunk in enumerate(chunks):
        data += chunk.data
        if i < len(chunks) - 1 or draw(st.booleans()):
            data += draw(newline)
    data = _tag_payload(data)
    if draw(st.integers(0, 9)) == 0:
        data = b"\xef\xbb\xbf" + data
    prefixes = tuple(c.prefix for c in chunks if c.prefix is not None)
    return Doc(data, prefixes, all(c.safe for c in chunks))


# --- token soup ----------------------------------------------------------------

# Fragments that exercise every rule. In marked_soup() each MARK becomes a
# unique `%<n>%`, so a test can tell exactly which text a parser read as a
# value and whether that text survived.
SOUP_TOKENS = [
    b"A", b"KEY", b"k.e-y", b"1K", b"@@", b"export ", b"=", b":", b" ", b"\t", b"#",
    b"# ", b"'", b'"', b"`", b"\\", b"\n", b"\r", b"\r\n", b"\xe2\x80\xa8",
    b"\xc2\xa0", b"\x0c", b"-----BEGIN ", b"-----END ", b"$", b"\xef\xbb\xbf",
    b"# dotenv-stripout: keep\n", b"MARK", b"MARK", b"MARK",
]  # fmt: skip
SOUP_MARK = re.compile(rb"%[0-9]+%")


def _number_marks(tokens: List[bytes]) -> bytes:
    numbers = iter(range(1 << 30))
    return b"".join(b"%%%d%%" % next(numbers) if t == b"MARK" else t for t in tokens)


marked_soup = st.lists(st.sampled_from(SOUP_TOKENS), max_size=50).map(_number_marks)
