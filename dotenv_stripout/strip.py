"""Remove the values from a .env file, in one linear pass that only deletes bytes.

Where .env parsers disagree about where a value ends, remove the longer reading.
"""

from __future__ import annotations

# On the git filter's hot path: import nothing that `re` has not already loaded.
import re
from collections import namedtuple

__all__ = ["Finding", "Notice", "StripResult", "strip"]

# kind: "value", "commented_value", "dropped_line", "private_key_block" or "whitespace"
Finding = namedtuple("Finding", "line kind key")
Notice = namedtuple("Notice", "line code message")
StripResult = namedtuple("StripResult", "output findings notices")

_MESSAGES = {
    "utf16": "file looks like UTF-16; save it as UTF-8",
    "dropped_line": "unrecognised line removed",
    "not_a_comment": (
        "comment removed: sh or docker may read it as part of a value or command"
        " (an open quote, or shell syntax earlier in the file)"
    ),
    "private_key_block": "private key block removed",
    "unterminated_quote": "quote is never closed; removed everything to the end of the file",
    "pem_unterminated": "private key block has no -----END line; removed everything to the end of the file",
    "continuation": "value continues onto the next line (trailing backslash); removed those lines too",
    "keep_multiline": (
        "keep directive ignored: the value spans several lines, or sh would not"
        " read the line on its own (an unclosed quote, or shell syntax such as"
        " ${VAR:-x})"
    ),
    "keep_unused": "keep directive is not followed by an assignment; ignored",
}

_LF = ord("\n")
_CR = ord("\r")
_TAB = ord("\t")
_SPACE = ord(" ")
_HASH = ord("#")
_COLON = ord(":")
_BACKSLASH = ord("\\")
_SQUOTE = ord("'")
_DQUOTE = ord('"')
_BACKTICK = ord("`")
_DOLLAR = ord("$")
_BOM_UTF8 = b"\xef\xbb\xbf"
_BEGIN = b"-----BEGIN "
_END = b"-----END "

_KEY = rb"[A-Za-z_][A-Za-z0-9_.-]*"
# `KEY: value` is YAML style, read by Ruby dotenv, godotenv and docker compose.
_ASSIGNMENT = re.compile(
    rb"[ \t]*(?:export[ \t]+)?(?:(%s)|'(%s)'|\"(%s)\")[ \t]*[=:]" % (_KEY, _KEY, _KEY)
)
# The keep directive, or a commented-out `# KEY=` or `# UPPER_KEY:`. Editors
# toggling comments produce `# # KEY=`; macOS types a no-break space on Option+Space.
_COMMENT = re.compile(
    rb"[ \t]*#+[ \t]*(dotenv-stripout:[ \t]*keep[ \t]*\Z)"
    rb"|[ \t]*#(?:(?:[ \t]|\xc2\xa0)*#)*(?:[ \t]|\xc2\xa0)*"
    rb"(?:(?:export[ \t]+)?(%s)[ \t]*=|([A-Z][A-Z0-9_]*)[ \t]*:)" % _KEY
)
_SNAKE = re.compile(rb"[_0-9]")
_BLANK_OR_COMMENT = re.compile(rb"[ \t]*(?:#[^\r\n]*)?")
_SEPARATOR = re.compile(rb"[=:]")
_INDENT = re.compile(rb"[ \t]*")
# python-dotenv and npm dotenv also break lines at a lone CR, and npm dotenv's
# regex anchors at U+2028 / U+2029.
_SEGMENT_BREAK = re.compile(rb"\r|\xe2\x80[\xa8\xa9]")
_ANY_SEGMENT_BREAK = re.compile(rb"\r(?!\n)|\xe2\x80[\xa8\xa9]")
# Whitespace some parser skips before an opening quote: Python's str whitespace
# and JavaScript's \s (BOM included), as UTF-8 and as latin-1 bytes. After a
# separator npm dotenv's \s also crosses a lone CR, U+2028 and U+2029.
_ONE_SPACE = (
    rb"[ \t\v\f\x1c-\x1f\x85\xa0]|\xc2[\x85\xa0]|\xe1\x9a\x80"
    rb"|\xe2\x80[\x80-\x8a\xaf]|\xe2\x81\x9f|\xe3\x80\x80|\xef\xbb\xbf"
)
_INLINE_SPACE = rb"(?:" + _ONE_SPACE + rb")*"
_SPACE_RUN = rb"(?:" + _ONE_SPACE + rb"|\r|\xe2\x80[\xa8\xa9])*"
# python-dotenv reads `export` + whitespace before a quoted key.
_EXPORT = rb"(?:export(?:" + _ONE_SPACE + rb")+)?"
# What docker's --env-file reader trims before looking for `#`: Go's
# unicode.IsSpace, as UTF-8 (not \x1c-\x1f, and a BOM only on line 1).
_DOCKER_SPACE = re.compile(
    rb"(?:[\t\n\v\f\r ]|\xc2[\x85\xa0]|\xe1\x9a\x80|\xe2\x80[\x80-\x8a\xa8\xa9\xaf]"
    rb"|\xe2\x81\x9f|\xe3\x80\x80)*"
)
_QUOTE_AFTER_SPACE = re.compile(_SPACE_RUN + rb"['\"`]")
_LINE_START_QUOTE = re.compile(_SPACE_RUN + _EXPORT + rb"['\"`]")
_QUOTE_AFTER_SEPARATOR = re.compile(rb"[=:]" + _SPACE_RUN + rb"['\"`]")
# A dropped segment without any of these opens nothing, so it is cheap to drop.
_DROP_TRIGGER = re.compile(rb"[=:'\"`]|-----BEGIN ")
# python-dotenv's key is `[^=#\s]+`, so it reads `A:B="x` as key `A:B`. The key
# is matched atomically (lookahead + backreference): its bytes overlap the
# whitespace after it, and backtracking between them would be quadratic.
# Taking the longest key only ever matches more, never fewer.
_PYTHON_DOTENV_EQUALS = re.compile(rb"(?=([^=#\s]*))\1" + _INLINE_SPACE + rb"=")
# A line start some parser sees, with an optional opening quote after its indent.
_LINE_START = (
    rb"(?:\n|\r(?!\n)|\xe2\x80[\xa8\xa9])" + _INLINE_SPACE + _EXPORT + rb"(['\"`])?"
)
_WALK_SKIP = re.compile(_LINE_START)
_WALK_SCAN = re.compile(_LINE_START + rb"|[=:]" + _SPACE_RUN + rb"(['\"`])")

# Lines with nothing that can open a quote, continue or start a construct in sh,
# and comment lines, are skipped in bulk.
_SH_QUIET_LINES = re.compile(rb"(?:[ \t]*#[^\n]*\n|[^'\"`\\$<>(\x00\n]*\n)*")
_SH_TOKEN = re.compile(rb"['\"`\\$#<>(\x00\n]")
_SH_IN_DQUOTE = re.compile(rb"[\"`\\$\x00]")
_SH_PLAIN_BRACE = re.compile(rb"\$\{[A-Za-z_][A-Za-z0-9_]*\}")
# What after `$`, `<`, `>` or `(` starts a construct the sh reader does not
# follow; a backslash could join such a pair across a backslash-newline.
_SH_GIVE_UP_AFTER = {
    _DOLLAR: b"({'\"`\\",
    ord("<"): b"<(\\",
    ord(">"): b"(\\",
    ord("("): b"(\\",
}
_SH_WORD_BREAK = b" \t\n;&|()<>"
_SH_COMMAND_SPECIAL = re.compile(rb"[;&|()<>$`'\"\\\x00]")
_WORD = ord("A")  # the byte before a `#` when that byte was escaped
_UNCLOSED, _UNFOLLOWED = -1, -2
_FAR = 1 << 62


def strip(data: bytes) -> StripResult:
    if not isinstance(data, bytes):
        data = bytes(data)
    return _Stripper(data).run()


def _quote_can_open(data: bytes, i: int) -> bool:
    """Can a quote at the start of a line open a value?

    npm dotenv reads it as the value of an empty `KEY=` above it, and
    python-dotenv reads a `'` there as a quoted key. Bytes >= 0x80 stand in for
    Unicode whitespace.
    """
    if data[i] == _SQUOTE:
        return True
    while i > 0 and (data[i - 1] in b" \t\n\r\x0b\x0c" or data[i - 1] >= 0x80):
        i -= 1
    return i > 0 and data[i - 1] in b"=:"


def _line_start_quote(data: bytes, pos: int, first: int, seg_end: int) -> int:
    """The quote that opens a segment no rule recognised, or -1."""
    c = data[first]
    if c in b"'\"`":
        quote = first
    elif c == ord("e") or c >= 0x80 or c in b"\x0b\x0c\x1c\x1d\x1e\x1f":
        found = _LINE_START_QUOTE.match(data, pos, seg_end)
        quote = found.end() - 1 if found else -1
    else:
        return -1
    return quote if quote >= 0 and _quote_can_open(data, quote) else -1


def _clean_close(data: bytes, i: int) -> bool:
    """Is the rest of the line after a closing quote blank or a comment?

    If not, npm dotenv reads an unquoted one-line value instead.
    """
    rest = _BLANK_OR_COMMENT.match(data, i).end()
    return rest >= len(data) or data[rest] in b"\r\n"


def _after_empty_colon(data: bytes, pos: int) -> bool:
    """Does the line before ``pos`` end in `:`? npm dotenv reads this line as its value."""
    i = pos - 1
    if i < 1 or data[i] != _LF:
        return False
    i -= 1
    if data[i] == _CR:
        i -= 1
    return i >= 0 and data[i] == _COLON


def _snake_case(key: bytes | None) -> bytes | None:
    """``key`` if it holds a `_` or a digit, so that `# NOTE: x` stays prose."""
    return key if key and _SNAKE.search(key) else None


def _odd_backslashes_before(data: bytes, i: int) -> bool:
    line = data[data.rfind(b"\n", 0, i) + 1 : i]
    return (len(line) - len(line.rstrip(b"\\"))) % 2 == 1


def _line_end(data: bytes, i: int) -> int:
    lf = data.find(b"\n", i)
    return len(data) if lf < 0 else lf


def _sh_reads_line_alone(data: bytes, start: int, lf: int) -> bool:
    """Read from ``start`` in sh's normal state, is sh back in it at the next line?"""
    sh = _Sh(data, start)
    return sh.normal(lf + 1) and not sh.open


class _Sh:
    """Follows POSIX sh (`set -a; . ./.env`) far enough to tell where comments are.

    ``normal(p)`` says whether a `#` at line start ``p`` begins a comment. After a
    construct the reader does not follow, no later line start is normal (fail
    closed). Calls must come with increasing ``p``: the file is read once.
    """

    def __init__(self, data: bytes, pos: int = 0) -> None:
        self.data = data
        self.pos = pos  # read up to here, in the normal state
        self.lo, self.hi = -1, -1  # line starts in (lo, hi] are not normal
        self.cont_end, self.cont_prev = -1, _LF  # sh's byte before a continued line
        self.escaped = -1  # just after the latest byte escaped by a backslash
        self.open = False  # a quote was never closed

    def normal(self, p: int) -> bool:
        data = self.data
        while self.pos < p:
            i = self.pos
            if (i == 0 or data[i - 1] == _LF) and i != self.cont_end:
                i = _SH_QUIET_LINES.match(data, i, p).end()
                if i >= p:
                    self.pos = i
                    break
            token = _SH_TOKEN.search(data, i)
            if token is None or token.start() >= p:
                self.pos = token.start() if token else len(data)
                break
            self.pos = self.token(token.start())
        return not self.lo < p <= self.hi

    def span(self, start: int, close: int) -> int:
        """Mark the line starts up to ``close`` not normal; return where reading resumes."""
        if close == _UNFOLLOWED:
            self.lo, self.hi = start, _FAR
            return _FAR
        if close == _UNCLOSED:  # a syntax error at EOF: sh runs nothing after it
            self.open = True
            return _FAR
        self.lo, self.hi = start, close
        return close + 1

    def byte_before(self, i: int) -> int:
        if i == self.cont_end:
            return self.cont_prev
        if i == self.escaped:
            return _WORD
        return self.data[i - 1] if i else _LF

    def token(self, i: int) -> int:
        data = self.data
        c = data[i]
        if c == _LF:
            return i + 1
        if c == _HASH:
            if self.byte_before(i) not in _SH_WORD_BREAK:
                return i + 1
            return _line_end(data, i)
        if c == _SQUOTE:
            return self.span(i, data.find(b"'", i + 1))
        if c == _DQUOTE:
            return self.span(i, self.dquote(i + 1))
        if c == _BACKSLASH:
            return self.backslash(i)
        if c == _BACKTICK or c == 0:  # dash drops a NUL, bash stops at it
            return self.span(i, _UNFOLLOWED)
        resume = self.construct(i)
        return resume if resume >= 0 else self.span(i, _UNFOLLOWED)

    def backslash(self, i: int) -> int:
        following = self.data[i + 1 : i + 2]
        if following == b"\n":
            self.cont_prev = self.byte_before(i)
            self.cont_end = i + 2
            self.lo, self.hi = i, i + 2
        elif following == b"\x00":
            return self.span(i, _UNFOLLOWED)
        else:
            self.escaped = i + 2
        return i + 2

    def construct(self, i: int) -> int:
        """At a `$`, `<`, `>` or `(`: where reading resumes, or _UNFOLLOWED."""
        data = self.data
        following = data[i + 1 : i + 2]
        if not following or following not in _SH_GIVE_UP_AFTER[data[i]]:
            return i + 1
        if following == b"{":
            plain = _SH_PLAIN_BRACE.match(data, i)
            if plain:
                return plain.end()
        return _UNFOLLOWED

    def dquote(self, j: int) -> int:
        """The double quote that closes one opened before ``j``."""
        data = self.data
        while True:
            m = _SH_IN_DQUOTE.search(data, j)
            if m is None:
                return _UNCLOSED
            k = m.start()
            c = data[k]
            if c == _DQUOTE:
                return k
            if c == _BACKSLASH:
                if data[k + 1 : k + 2] == b"\x00":
                    return _UNFOLLOWED
                j = k + 2
            elif c == _DOLLAR:
                if data[k + 1 : k + 2] in (b'"', b"'"):
                    j = k + 1  # `$"` and `$'` are a literal `$` inside double quotes
                    continue
                j = self.construct(k)
                if j < 0:
                    return _UNFOLLOWED
            else:
                return _UNFOLLOWED


class _Stripper:
    """One pass over the input, one line segment at a time.

    The output is the input minus the ranges passed to ``cut``, in order.
    """

    def __init__(self, data: bytes) -> None:
        self.data = data
        self.n = len(data)
        self.out = bytearray()
        self.kept_from = 0
        self.findings = []
        self.notices = []
        self.counted, self.counted_line = 0, 1
        # A region that runs to EOF stops before a final LF, as any value does.
        self.last = self.n - 1 if data.endswith(b"\n") else self.n
        self.segmented = _ANY_SEGMENT_BREAK.search(data) is not None
        self.sh = _Sh(data)
        self.bom = data.startswith(_BOM_UTF8)
        self.drop_next, self.drop_kind = -1, ""
        self.closes = {}  # quote -> (searched from, found at)
        self.verdict_line, self.verdict, self.plain_upto = -1, None, 0

    def cut(self, start: int, stop: int) -> None:
        if start > self.kept_from:
            self.out += self.data[self.kept_from : start]
        self.kept_from = stop

    def line_at(self, pos: int) -> int:
        self.counted_line += self.data.count(b"\n", self.counted, pos)
        self.counted = pos
        return self.counted_line

    def notice(self, line: int, code: str, key: str | None = None) -> None:
        message = _MESSAGES[code]
        self.notices.append(
            Notice(line, code, key + ": " + message if key else message)
        )

    def terminator(self, end: int, floor: int) -> tuple[int, int]:
        """Bounds of the line terminator at ``end`` (an LF, or EOF)."""
        if end >= self.n:
            return self.n, self.n
        if end > floor and self.data[end - 1] == _CR:
            return end - 1, end + 1
        return end, end + 1

    def close_quote(self, quote: int, start: int) -> int:
        """The first ``quote`` from ``start`` not after a backslash, or -1."""
        cached = self.closes.get(quote)
        if cached and cached[0] <= start and (start <= cached[1] or cached[1] < 0):
            return cached[1]
        data = self.data
        close = data.find(quote, start)
        while close > 0 and data[close - 1] == _BACKSLASH:
            close = data.find(quote, close + 1)
        self.closes[quote] = (start, close)
        return close

    def comment_survives(self, pos: int, phys: int, seg_end: int) -> bool:
        """Do docker and sh also read the comment segment at ``pos`` as a comment?"""
        if pos == phys:  # a `#` that starts its line: only sh's state matters
            return self.sh.normal(phys)
        data = self.data
        if self.verdict_line != phys:
            self.verdict_line, self.plain_upto = phys, phys
            # docker needs only whitespace before the line's first `#`.
            docker_first = _DOCKER_SPACE.match(
                data, 3 if self.bom and phys == 0 else phys
            )
            if data[docker_first.end()] != _HASH or not self.sh.normal(phys):
                self.verdict = False
            elif data[_INDENT.match(data, phys).end()] == _HASH:
                self.verdict = True
            else:
                self.verdict = None
        # None: sh reads it as a comment only if it starts a word, or if the line
        # holds nothing that lets a command assign anything.
        if self.verdict is None and self.plain_upto < seg_end:
            if _SH_COMMAND_SPECIAL.search(data, self.plain_upto, seg_end):
                self.verdict = False
            self.plain_upto = seg_end
        return self.verdict is not False

    def extent(
        self,
        start: int,
        lf: int,
        openers: list[tuple[int, bool]],
        continues: bool,
        invisible: bool,
        comment: bool = False,
        scanning: bool = False,
    ) -> tuple[int, list[str]]:
        """Where a value or dropped region from ``start`` ends, and its notice codes.

        Returns the LF that ends its last line (``self.n`` at EOF). ``lf`` ends
        the first line. ``openers`` are (quote, soft) pairs; a soft quote opens a
        value only if it is closed. ``continues``: backslash continuations apply.
        ``invisible``: some parser does not see the quotes, so the lines inside
        them are still read. ``comment``: the first line is a comment.
        ``scanning``: the first segment is a line no rule recognised.

        The region grows while any parser's reading extends it. ``walk`` and
        ``scan`` only move forward, so the pass stays linear.
        """
        data = self.data
        end, codes = lf, []
        walk = scan = start
        pending = openers
        while True:
            if pending:
                opener, soft = pending.pop()
                quote = data[opener]
                # What the npm dotenv, python-dotenv and godotenv regexes find,
                # and never before sh's closing quote.
                close = self.close_quote(quote, opener + 1)
                if close < 0:
                    if not soft:
                        return self.last, codes + ["unterminated_quote"]
                    # Those regexes backtrack to the last matching quote, and
                    # python-dotenv's quoted key and sh's '...' ignore backslashes.
                    close = data.rfind(quote)
                    if close <= opener:
                        continue
                if close > end:
                    end = _line_end(data, close)
                if invisible or not _clean_close(data, close + 1):
                    # Some parser reads past this quote, and godotenv and sh may
                    # start another assignment right after it.
                    scanning = scanning or not comment
                else:
                    # An escaped quote inside is where python-dotenv (`\\"`), sh
                    # (`'...\'`) or npm dotenv's backtracking may close it instead.
                    alt = data.find(quote, opener + 1, close)
                    if alt >= 0:
                        walk, scanning = max(walk, alt + 1), True
                    else:
                        walk, scanning = max(walk, close + 1), False
                continue
            walker = _WALK_SCAN if scanning else _WALK_SKIP
            found = walk < end and walker.search(data, walk, end)
            if found:
                # These lines matched no rule, so some parser does not see them.
                walk, scanning, invisible = found.end(), True, True
                at_line_start = found.lastindex == 1
                if found.lastindex == 2 or (
                    at_line_start and _quote_can_open(data, walk - 1)
                ):
                    pending.append((walk - 1, at_line_start))
                continue
            begin = data.find(_BEGIN, scan, end)
            if begin >= 0:
                stop = data.find(_END, begin + len(_BEGIN))
                if stop < 0:
                    return self.last, codes + ["pem_unterminated"]
                scan = stop + len(_END)
                if stop > end:
                    end = _line_end(data, stop)
            elif (
                continues
                and end + 1 < self.n
                and data[end - 1] == _BACKSLASH
                and _odd_backslashes_before(data, end)
                # sh does not continue a ` #` comment, and dotenv parsers never do.
                and not (end == lf and _sh_reads_line_alone(data, start, lf))
            ):
                if "continuation" not in codes:
                    codes.append("continuation")
                scan = end
                end = _line_end(data, end + 1)
            else:
                return end, codes

    def assignment(
        self,
        pos: int,
        sep_end: int,
        key: str,
        lf: int,
        commented: bool = False,
        quoted_key: bool = False,
        keep: int = 0,
        after_break: bool = False,
        whole_line: bool = False,
    ) -> int:
        """Keep the line through its separator and drop the value."""
        data = self.data
        openers = []
        quote = _QUOTE_AFTER_SPACE.match(data, sep_end, lf)
        if quote:
            openers.append((quote.end() - 1, False))
        colon = data[sep_end - 1] == _COLON
        if not commented and colon:
            equals = _PYTHON_DOTENV_EQUALS.match(data, sep_end - 1, lf)
            quote = equals and _QUOTE_AFTER_SPACE.match(data, equals.end(), lf)
            if quote:
                openers.append((quote.end() - 1, False))
        # Quotes some parser does not see: in a comment, after `:` (python-dotenv),
        # a quoted key (npm dotenv), a latin-1 BOM, a segment break, whitespace
        # other than spaces and tabs (python-dotenv stops at a CR), a line ending
        # in `:` (npm dotenv), or a backtick (python-dotenv).
        invisible = commented or bool(
            openers
            and (
                colon
                or quoted_key
                or after_break
                or (pos == 3 and data.startswith(_BOM_UTF8))
                or data[openers[0][0]] == _BACKTICK
                or data[sep_end : openers[0][0]].strip(b" \t")
                or _after_empty_colon(data, pos)
            )
        )
        # A `-----BEGIN ` in the key is not looked for: the key would stay but
        # its `-----END ` line would not, so a second pass would differ.
        if (
            openers
            or self.segmented
            or data[lf - 1] == _BACKSLASH
            or data.find(_BEGIN, sep_end, lf) >= 0
        ):
            end, codes = self.extent(
                sep_end,
                lf,
                openers,
                continues=not commented,
                invisible=invisible,
                comment=commented,
            )
        else:
            end, codes = lf, ()
        if keep:
            # Judged on the line alone: the kept bytes are the only value bytes
            # left, and a second pass must read them the same way.
            if end == lf and whole_line and _sh_reads_line_alone(data, pos, lf):
                return min(lf + 1, self.n)
            self.notice(keep, "keep_multiline", key)
        term_start, term_end = self.terminator(end, sep_end)
        if term_start == sep_end and not codes:
            return term_end
        line = self.line_at(pos)
        for code in codes:
            self.notice(line, code, key)
        if term_start > sep_end:
            self.cut(sep_end, term_start)
            if data.find(_BEGIN, sep_end, term_start) >= 0:
                kind = "private_key_block"
            elif not data[sep_end:term_start].strip(b" \t"):
                kind = "whitespace"
            else:
                kind = "commented_value" if commented else "value"
            self.findings.append(Finding(line, kind, key))
        return term_end

    def drop(
        self,
        pos: int,
        seg_end: int,
        nxt: int,
        lf: int,
        emitted: bool,
        first: int = -1,
        code: str = "dropped_line",
    ) -> int:
        """Drop the segment and any region it opens.

        ``first`` is its first non-blank byte, or -1 for a comment line, where no
        parser reads quotes.
        """
        data = self.data
        codes = ()
        term_start, term_end = seg_end, nxt
        kind = "dropped_line"
        trigger = _DROP_TRIGGER.search(data, pos, seg_end)
        if trigger is not None:
            at = trigger.start()
            openers = []
            if first >= 0:
                quote = _line_start_quote(data, pos, first, seg_end)
                if quote >= 0:
                    openers.append((quote, True))
            # A segment that looks like `KEY=` to some parser (`@@@="..."`,
            # `1KEY: "..."`) keeps the rest of the physical line as its value for
            # parsers that do not break the line here.
            sep = first >= 0 and _SEPARATOR.search(data, at, seg_end)
            mid_line = nxt <= lf
            if (
                openers
                or data.find(_BEGIN, at, seg_end) >= 0
                or sep
                and (
                    mid_line
                    or _QUOTE_AFTER_SEPARATOR.search(data, sep.start(), seg_end)
                )
            ):
                end, codes = self.extent(
                    pos,
                    lf,
                    openers,
                    continues=False,
                    invisible=True,
                    scanning=first >= 0,
                )
                term_start, term_end = self.terminator(end, pos)
                if data.find(_BEGIN, pos, term_start) >= 0:
                    kind = code = "private_key_block"
        # After a kept segment the terminator stays, so the next line still
        # starts a line and a second pass reads the same.
        self.cut(pos, term_start if emitted else term_end)
        # Back-to-back dropped units are one finding, with the first one's notice.
        if pos != self.drop_next or kind != self.drop_kind:
            line = self.line_at(pos)
            self.findings.append(Finding(line, kind, None))
            self.notice(line, code)
        if codes:
            line = self.line_at(pos)
            for extra in codes:
                self.notice(line, extra)
        self.drop_next, self.drop_kind = term_end, kind
        return term_end

    def run(self) -> StripResult:
        data, n = self.data, self.n
        bom = self.bom
        pos = 3 if bom else 0
        if not bom and data[:2] in (b"\xff\xfe", b"\xfe\xff"):
            self.notice(1, "utf16")
        segmented = self.segmented
        keep_line = 0  # a keep directive waiting for its line
        while pos < n:
            lf = data.find(b"\n", pos)
            if lf < 0:
                lf = n
            cend = lf - 1 if pos < lf < n and data[lf - 1] == _CR else lf
            # sh and docker see the BOM as part of the first line, and a copied
            # BOM counts as kept content: no later segment may be glued onto it.
            phys = 0 if bom and pos == 3 else pos
            line_start, emitted = pos, phys != pos
            while True:
                brk = segmented and _SEGMENT_BREAK.search(data, pos, cend)
                if brk:
                    seg_end, nxt = brk.start(), brk.end()
                else:
                    seg_end, nxt = cend, lf + 1
                keep, keep_line = keep_line, 0
                first = pos
                if first < seg_end and data[first] in (_SPACE, _TAB):
                    first = _INDENT.match(data, pos, seg_end).end()
                if keep and not _ASSIGNMENT.match(data, pos, seg_end):
                    self.notice(keep, "keep_unused")
                if first == seg_end:
                    pos, emitted = nxt, True
                elif data[first] == _HASH:
                    m = _COMMENT.match(data, pos, seg_end)
                    key = m and (m.group(2) or _snake_case(m.group(3)))
                    if key:
                        pos = self.assignment(pos, m.end(), key.decode(), lf, True)
                    elif data.find(_BEGIN, pos, seg_end) >= 0:
                        pos = self.drop(pos, seg_end, nxt, lf, emitted)
                    elif not self.comment_survives(pos, phys, seg_end):
                        pos = self.drop(
                            pos, seg_end, nxt, lf, emitted, code="not_a_comment"
                        )
                    elif m and m.group(1) and pos == line_start and not brk:
                        pos, keep_line = nxt, self.line_at(pos)
                    else:
                        pos, emitted = nxt, True
                else:
                    m = _ASSIGNMENT.match(data, pos, seg_end)
                    if m is None:
                        pos = self.drop(pos, seg_end, nxt, lf, emitted, first)
                    else:
                        key = m.group(1) or m.group(2) or m.group(3)
                        pos = self.assignment(
                            pos,
                            m.end(),
                            key.decode("ascii"),
                            lf,
                            quoted_key=m.group(1) is None,
                            keep=keep,
                            after_break=pos != line_start,
                            whole_line=pos == line_start and not brk,
                        )
                if pos > lf or pos >= n:
                    break
        if keep_line:
            self.notice(keep_line, "keep_unused")
        self.out += data[self.kept_from :]
        return StripResult(bytes(self.out), tuple(self.findings), tuple(self.notices))
