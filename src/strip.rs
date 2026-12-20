//! Remove the values from a .env file, in one linear pass that only deletes bytes.
//!
//! ```
//! use dotenv_stripout::strip::{strip, Kind};
//!
//! let result = strip(b"# Stripe\nAPI_KEY=sk_live_123\n");
//! assert_eq!(result.output, b"# Stripe\nAPI_KEY=\n");
//! assert_eq!(result.findings[0].kind, Kind::Value);
//! assert_eq!(result.findings[0].key.as_deref(), Some("API_KEY"));
//! ```

use std::ops::Range;

/// Something `strip` removed, on a 1-based line. `key` names the assignment
/// whose value it was, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub line: usize,
    pub kind: Kind,
    pub key: Option<String>,
}

/// What a finding removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Value,
    CommentedValue,
    Whitespace,
    DroppedLine,
    PrivateKeyBlock,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Value => "value",
            Kind::CommentedValue => "commented_value",
            Kind::Whitespace => "whitespace",
            Kind::DroppedLine => "dropped_line",
            Kind::PrivateKeyBlock => "private_key_block",
        }
    }
}

/// A warning about the input. The message never quotes a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub line: usize,
    pub code: Code,
    pub message: String,
}

/// Why a notice was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    Utf16,
    DroppedLine,
    NotAComment,
    PrivateKeyBlock,
    UnterminatedQuote,
    PemUnterminated,
    Continuation,
    KeepMultiline,
    KeepUnused,
}

impl Code {
    pub fn name(self) -> &'static str {
        match self {
            Code::Utf16 => "utf16",
            Code::DroppedLine => "dropped_line",
            Code::NotAComment => "not_a_comment",
            Code::PrivateKeyBlock => "private_key_block",
            Code::UnterminatedQuote => "unterminated_quote",
            Code::PemUnterminated => "pem_unterminated",
            Code::Continuation => "continuation",
            Code::KeepMultiline => "keep_multiline",
            Code::KeepUnused => "keep_unused",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Code::Utf16 => "file looks like UTF-16; save it as UTF-8",
            Code::DroppedLine => "unrecognised line removed",
            Code::NotAComment => {
                "comment removed: sh or docker may read it as part of a value or command \
                 (an open quote, or shell syntax earlier in the file)"
            }
            Code::PrivateKeyBlock => "private key block removed",
            Code::UnterminatedQuote => {
                "quote is never closed; removed everything to the end of the file"
            }
            Code::PemUnterminated => {
                "private key block has no -----END line; removed everything to the end of the file"
            }
            Code::Continuation => {
                "value continues onto the next line (trailing backslash); removed those lines too"
            }
            Code::KeepMultiline => {
                "keep directive ignored: the value spans several lines, or sh would not \
                 read the line on its own (an unclosed quote, or shell syntax such as \
                 ${VAR:-x})"
            }
            Code::KeepUnused => "keep directive is not followed by an assignment; ignored",
        }
    }
}

/// `output` is the input with every value removed: always a subsequence of
/// it, and unchanged by stripping again.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StripResult {
    pub output: Vec<u8>,
    pub findings: Vec<Finding>,
    pub notices: Vec<Notice>,
}

const BOM: &[u8] = b"\xef\xbb\xbf";
const BEGIN: &[u8] = b"-----BEGIN ";
const END: &[u8] = b"-----END ";

const SH_TOKENS: &[u8] = b"'\"`\\$#<>(\x00\n";
const SH_IN_DQUOTE: &[u8] = b"\"`\\$\x00";
const SH_WORD_BREAK: &[u8] = b" \t\n;&|()<>";
const SH_COMMAND_SPECIAL: &[u8] = b";&|()<>$`'\"\\\x00";
/// The byte before a `#` when that byte was escaped.
const WORD: u8 = b'A';

/// Strip the values from a .env file. Never fails: lines it does not
/// recognise are removed, and reported as findings.
pub fn strip(data: &[u8]) -> StripResult {
    Stripper::new(data, false).run().result
}

// --- byte searches -----------------------------------------------------------------

/// `data[..end]`, or all of it if `end` is past the end.
fn upto(data: &[u8], end: usize) -> &[u8] {
    &data[..end.min(data.len())]
}

/// `data[start..end]`, clamped to the data: empty if `start` is past `end`.
fn slice(data: &[u8], start: usize, end: usize) -> &[u8] {
    upto(data, end).get(start..).unwrap_or(&[])
}

fn find_byte(data: &[u8], byte: u8, start: usize) -> Option<usize> {
    let found = data.get(start..)?.iter().position(|&c| c == byte);
    found.map(|i| start + i)
}

fn find_any(data: &[u8], set: &[u8], start: usize) -> Option<usize> {
    let found = data.get(start..)?.iter().position(|c| set.contains(c));
    found.map(|i| start + i)
}

/// The first `needle` that starts at or after `start` and ends by `end`.
fn find(data: &[u8], needle: &[u8], start: usize, end: usize) -> Option<usize> {
    let hay = upto(data, end);
    let first = *needle.first()?;
    let mut from = start;
    while let Some(at) = find_byte(hay, first, from) {
        if hay[at..].starts_with(needle) {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

fn line_end(data: &[u8], i: usize) -> usize {
    find_byte(data, b'\n', i).unwrap_or(data.len())
}

fn starts(s: &[u8], i: usize, prefix: &[u8]) -> bool {
    s.get(i..).is_some_and(|rest| rest.starts_with(prefix))
}

fn byte_is(s: &[u8], i: usize, class: fn(u8) -> bool) -> bool {
    s.get(i).is_some_and(|&c| class(c))
}

fn skip(s: &[u8], mut i: usize, class: fn(u8) -> bool) -> usize {
    while byte_is(s, i, class) {
        i += 1;
    }
    i
}

/// Repeats a pattern that matches `unit(s, i)` bytes at `i` (0: no match).
fn run_of(s: &[u8], mut i: usize, unit: fn(&[u8], usize) -> usize) -> usize {
    loop {
        match unit(s, i) {
            0 => return i,
            len => i += len,
        }
    }
}

fn is_blank(c: u8) -> bool {
    c == b' ' || c == b'\t'
}

fn is_key_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn is_key_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"_.-".contains(&c)
}

fn is_blank_only(s: &[u8]) -> bool {
    s.iter().all(|&c| is_blank(c))
}

fn is_quote(s: &[u8], i: usize) -> bool {
    matches!(s.get(i), Some(b'\'' | b'"' | b'`'))
}

// --- matchers ---------------------------------------------------------------------
//
// Each matches at a position in a slice that ends where the match must stop, so
// "end of input" in a pattern below means the end of that slice. The patterns
// are written as regexes over bytes.

/// One unit of whitespace that some parser skips before an opening quote:
/// python-dotenv's (Python str) whitespace and npm dotenv's (JavaScript `\s`,
/// BOM included), as UTF-8 and as latin-1. Returns its length, or 0.
fn one_space(s: &[u8], i: usize) -> usize {
    match s.get(i..).unwrap_or(&[]) {
        [b' ' | b'\t' | 0x0b | 0x0c | 0x1c..=0x1f | 0x85 | 0xa0, ..] => 1,
        [0xc2, 0x85 | 0xa0, ..] => 2,
        [0xe1, 0x9a, 0x80, ..] => 3,
        [0xe2, 0x80, 0x80..=0x8a | 0xaf, ..] => 3,
        [0xe2, 0x81, 0x9f, ..] | [0xe3, 0x80, 0x80, ..] | [0xef, 0xbb, 0xbf, ..] => 3,
        _ => 0,
    }
}

/// A segment break, `\r|\xe2\x80[\xa8\xa9]`: its length, or 0.
fn segment_break(s: &[u8], i: usize) -> usize {
    match s.get(i..).unwrap_or(&[]) {
        [b'\r', ..] => 1,
        [0xe2, 0x80, 0xa8 | 0xa9, ..] => 3,
        _ => 0,
    }
}

/// A segment break that is not part of a CRLF, `\r(?!\n)|\xe2\x80[\xa8\xa9]`.
fn lone_break(s: &[u8], i: usize) -> usize {
    match s.get(i..).unwrap_or(&[]) {
        [b'\r', b'\n', ..] => 0,
        _ => segment_break(s, i),
    }
}

/// Whitespace after a separator: npm dotenv's `\s` also crosses a lone CR,
/// U+2028 and U+2029.
fn run_space(s: &[u8], i: usize) -> usize {
    match one_space(s, i) {
        0 => segment_break(s, i),
        len => len,
    }
}

/// Whitespace as docker reads it: Go's unicode.IsSpace, as UTF-8.
fn docker_space(s: &[u8], i: usize) -> usize {
    match s.get(i..).unwrap_or(&[]) {
        [b'\t' | b'\n' | 0x0b | 0x0c | b'\r' | b' ', ..] => 1,
        [0xc2, 0x85 | 0xa0, ..] => 2,
        [0xe1, 0x9a, 0x80, ..] => 3,
        [0xe2, 0x80, 0x80..=0x8a | 0xa8 | 0xa9 | 0xaf, ..] => 3,
        [0xe2, 0x81, 0x9f, ..] | [0xe3, 0x80, 0x80, ..] => 3,
        _ => 0,
    }
}

/// A `[ \t]`, a no-break space (`\xc2\xa0`) or a `#`: what may repeat after the
/// `#` that opens a comment (`# # KEY=`).
fn comment_marker(s: &[u8], i: usize) -> usize {
    match s.get(i..).unwrap_or(&[]) {
        [b' ' | b'\t' | b'#', ..] => 1,
        [0xc2, 0xa0, ..] => 2,
        _ => 0,
    }
}

/// The end of a key, `[A-Za-z_][A-Za-z0-9_.-]*`, at `i`.
fn key_end(s: &[u8], i: usize) -> Option<usize> {
    byte_is(s, i, is_key_start).then(|| skip(s, i + 1, is_key_byte))
}

/// `[ \t]*` then `sep`: the end of the separator.
fn separator_after(s: &[u8], i: usize, sep: u8) -> Option<usize> {
    let at = skip(s, i, is_blank);
    (s.get(at) == Some(&sep)).then_some(at + 1)
}

/// `export[ \t]+`: where the key starts.
fn export_blanks(s: &[u8], i: usize) -> Option<usize> {
    let blank = starts(s, i, b"export") && byte_is(s, i + 6, is_blank);
    blank.then(|| skip(s, i + 6, is_blank))
}

/// `export` and the whitespace after it (see `one_space`): where the key starts.
fn export_spaces(s: &[u8], i: usize) -> Option<usize> {
    let spaced = starts(s, i, b"export") && one_space(s, i + 6) > 0;
    spaced.then(|| run_of(s, i + 6, one_space))
}

/// An assignment, `[ \t]*(export[ \t]+)?KEY[ \t]*[=:]` with the key optionally
/// quoted, at `pos`: where the separator ends, the key, and whether it was quoted.
fn assignment_match(s: &[u8], pos: usize) -> Option<(usize, &[u8], bool)> {
    let indent = skip(s, pos, is_blank);
    let exported = export_blanks(s, indent).and_then(|key| key_and_separator(s, key));
    exported.or_else(|| key_and_separator(s, indent))
}

/// `(?:(KEY)|'(KEY)'|"(KEY)")[ \t]*[=:]` at `i`.
fn key_and_separator(s: &[u8], i: usize) -> Option<(usize, &[u8], bool)> {
    let (key, after, quoted) = match s.get(i) {
        Some(&quote @ (b'\'' | b'"')) => {
            let end = key_end(s, i + 1).filter(|&end| s.get(end) == Some(&quote))?;
            (&s[i + 1..end], end + 1, true)
        }
        _ => {
            let end = key_end(s, i)?;
            (&s[i..end], end, false)
        }
    };
    let at = skip(s, after, is_blank);
    matches!(s.get(at), Some(b'=' | b':')).then_some((at + 1, key, quoted))
}

#[derive(Debug, PartialEq)]
enum Comment<'a> {
    /// The keep directive.
    Keep,
    /// A commented-out assignment: where its separator ends, and its key.
    Assignment(usize, &'a [u8]),
    /// Any other comment.
    Other,
}

/// The comment at `pos`: the keep directive, a commented-out `# KEY=` or
/// `# UPPER_KEY:` (see `snake_case`), or anything else. Editors
/// toggling comments produce `# # KEY=`; macOS types a no-break space on Option+Space.
fn comment_match(s: &[u8], pos: usize) -> Comment<'_> {
    let hash = skip(s, pos, is_blank);
    if s.get(hash) != Some(&b'#') {
        return Comment::Other;
    }
    if keep_directive(s, hash) {
        return Comment::Keep;
    }
    // `#(?:(?:[ \t]|\xc2\xa0)*#)*(?:[ \t]|\xc2\xa0)*` takes the whole run: no
    // key starts with a space or a `#`.
    let i = run_of(s, hash + 1, comment_marker);
    let exported = export_blanks(s, i).and_then(|key| commented_key(s, key, b'='));
    if let Some((key, end)) = exported.or_else(|| commented_key(s, i, b'=')) {
        return Comment::Assignment(end, key);
    }
    match commented_key(s, i, b':') {
        Some((key, end)) if snake_case(key) => Comment::Assignment(end, key),
        _ => Comment::Other,
    }
}

/// `#+[ \t]*dotenv-stripout:[ \t]*keep[ \t]*\Z` at `i`.
fn keep_directive(s: &[u8], i: usize) -> bool {
    let i = skip(s, skip(s, i, |c| c == b'#'), is_blank);
    if !starts(s, i, b"dotenv-stripout:") {
        return false;
    }
    let i = skip(s, i + 16, is_blank);
    starts(s, i, b"keep") && skip(s, i + 4, is_blank) == s.len()
}

/// `(KEY)[ \t]*=` or, for `:`, `([A-Z][A-Z0-9_]*)[ \t]*:` at `i`: the key and
/// the separator's end.
fn commented_key(s: &[u8], i: usize, sep: u8) -> Option<(&[u8], usize)> {
    let key = if sep == b'=' {
        key_end(s, i)?
    } else {
        if !byte_is(s, i, |c| c.is_ascii_uppercase()) {
            return None;
        }
        skip(s, i + 1, |c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
    };
    let end = separator_after(s, key, sep)?;
    Some((&s[i..key], end))
}

/// The end of `[ \t]*(?:#[^\r\n]*)?` at `i`: blanks and an optional comment.
fn blank_or_comment_end(data: &[u8], i: usize) -> usize {
    let i = skip(data, i, is_blank);
    if data.get(i) == Some(&b'#') {
        return skip(data, i, |c| c != b'\r' && c != b'\n');
    }
    i
}

/// The `=` python-dotenv finds after the `:` at `i` that ended a key: the end
/// of the `=`.
///
/// python-dotenv's key runs on through the `:`: it takes the longest key
/// (`[^=# \t\n\r\f\v]*`) without backtracking, then whitespace, then `=`.
fn python_dotenv_equals(s: &[u8], i: usize) -> Option<usize> {
    let key = skip(s, i, |c| !b"=# \t\n\r\x0b\x0c".contains(&c));
    let at = run_of(s, key, one_space);
    (s.get(at) == Some(&b'=')).then_some(at + 1)
}

/// A quote after whitespace (see `run_space`) at `i`: the quote.
fn quote_after_space(s: &[u8], i: usize) -> Option<usize> {
    let at = run_of(s, i, run_space);
    is_quote(s, at).then_some(at)
}

/// A quote at the start of a line, after whitespace and an optional `export`: the quote.
fn line_start_quote_match(s: &[u8], pos: usize) -> Option<usize> {
    let at = run_of(s, pos, run_space);
    if is_quote(s, at) {
        return Some(at);
    }
    export_spaces(s, at).filter(|&quote| is_quote(s, quote))
}

/// Is there a `=` or `:` followed by a quote (see `quote_after_space`) from `start`?
fn quote_after_separator(s: &[u8], start: usize) -> bool {
    (start..s.len()).any(|i| b"=:".contains(&s[i]) && quote_after_space(s, i + 1).is_some())
}

/// The first byte from `start` that can open a value in a dropped line: a
/// separator, a quote, or `-----BEGIN `.
fn drop_trigger(s: &[u8], start: usize) -> Option<usize> {
    (start..s.len()).find(|&i| b"=:'\"`".contains(&s[i]) || starts(s, i, BEGIN))
}

/// What `walk_match` found.
#[derive(Debug, PartialEq)]
enum Walked {
    Plain,
    LineStartQuote,
    SeparatorQuote,
}

/// The next line start from `start` (and, when `scanning`, the next quote after
/// a separator): where it ends and what it was.
fn walk_match(s: &[u8], start: usize, scanning: bool) -> Option<(usize, Walked)> {
    for i in start..s.len() {
        let line_break = if s[i] == b'\n' { 1 } else { lone_break(s, i) };
        if line_break > 0 {
            return Some(line_start(s, i + line_break));
        }
        if scanning && b"=:".contains(&s[i]) {
            if let Some(quote) = quote_after_space(s, i + 1) {
                return Some((quote + 1, Walked::SeparatorQuote));
            }
        }
    }
    None
}

/// A line start after its line break: whitespace, an optional `export`, and an
/// optional quote.
fn line_start(s: &[u8], i: usize) -> (usize, Walked) {
    let i = run_of(s, i, one_space);
    let i = export_spaces(s, i).unwrap_or(i);
    if is_quote(s, i) {
        (i + 1, Walked::LineStartQuote)
    } else {
        (i, Walked::Plain)
    }
}

/// Skip, from `i`, the lines sh reads without a state change: comment lines,
/// and lines with nothing that can open a quote, continue a line or start a construct.
fn sh_quiet_lines(s: &[u8], mut i: usize) -> usize {
    while let Some(lf) = find_byte(s, b'\n', i) {
        let line = &s[i..lf];
        let comment = line.get(skip(line, 0, is_blank)) == Some(&b'#');
        if !comment && line.iter().any(|c| b"'\"`\\$<>(\x00".contains(c)) {
            break;
        }
        i = lf + 1;
    }
    i
}

/// The end of `${NAME}` (`\$\{[A-Za-z_][A-Za-z0-9_]*\}`) at `i`.
fn sh_plain_brace(data: &[u8], i: usize) -> Option<usize> {
    if !starts(data, i, b"${") || !byte_is(data, i + 2, is_key_start) {
        return None;
    }
    let end = skip(data, i + 3, |c| c.is_ascii_alphanumeric() || c == b'_');
    (data.get(end) == Some(&b'}')).then_some(end + 1)
}

/// What after `$`, `<`, `>` or `(` starts a construct the sh reader does not
/// follow; a backslash could join such a pair across a backslash-newline.
fn sh_give_up_after(c: u8) -> &'static [u8] {
    match c {
        b'$' => b"({'\"`\\",
        b'<' => b"<(\\",
        _ => b"(\\", // `>` and `(`
    }
}

// --- helpers on the whole input -----------------------------------------------------

/// Can a quote at the start of a line open a value?
///
/// npm dotenv reads it as the value of an empty `KEY=` above it, and
/// python-dotenv reads a `'` there as a quoted key. Bytes >= 0x80 stand in for
/// Unicode whitespace.
fn quote_can_open(data: &[u8], mut i: usize) -> bool {
    if data.get(i) == Some(&b'\'') {
        return true;
    }
    while i > 0 && (b" \t\n\r\x0b\x0c".contains(&data[i - 1]) || data[i - 1] >= 0x80) {
        i -= 1;
    }
    i > 0 && b"=:".contains(&data[i - 1])
}

/// The quote that opens a segment no rule recognised.
fn line_start_quote(data: &[u8], pos: usize, first: usize, seg_end: usize) -> Option<usize> {
    let quote = match data[first] {
        b'\'' | b'"' | b'`' => first,
        b'e' | 0x80..=0xff | 0x0b | 0x0c | 0x1c..=0x1f => {
            line_start_quote_match(upto(data, seg_end), pos)?
        }
        _ => return None,
    };
    quote_can_open(data, quote).then_some(quote)
}

/// Is the rest of the line after a closing quote blank or a comment?
///
/// If not, npm dotenv reads an unquoted one-line value instead.
fn clean_close(data: &[u8], i: usize) -> bool {
    let rest = blank_or_comment_end(data, i);
    data.get(rest).map_or(true, |&c| c == b'\r' || c == b'\n')
}

/// Does the line before `pos` end in `:`? npm dotenv reads this line as its value.
fn after_empty_colon(data: &[u8], pos: usize) -> bool {
    match upto(data, pos).strip_suffix(b"\n") {
        Some(line) => line.strip_suffix(b"\r").unwrap_or(line).ends_with(b":"),
        None => false,
    }
}

/// `key` holds a `_` or a digit, so that `# NOTE: x` stays prose.
fn snake_case(key: &[u8]) -> bool {
    key.iter().any(|&c| c == b'_' || c.is_ascii_digit())
}

fn odd_backslashes_before(data: &[u8], i: usize) -> bool {
    let run = upto(data, i).iter().rev().take_while(|&&c| c == b'\\').count();
    run % 2 == 1
}

/// Read from `start` in sh's normal state, is sh back in it at the next line?
fn sh_reads_line_alone(data: &[u8], start: usize, lf: usize) -> bool {
    let mut sh = Sh::new(data, start);
    sh.normal(lf + 1) && !sh.open
}

// --- the sh reader ------------------------------------------------------------------

/// Where a quote sh opened closes.
enum Close {
    At(usize),
    /// A syntax error at EOF: sh runs nothing after it.
    Unclosed,
    /// Inside a construct the reader does not follow.
    Unfollowed,
}

/// Follows POSIX sh (`set -a; . ./.env`) far enough to tell where comments are.
///
/// `normal(p)` says whether a `#` at line start `p` begins a comment. After a
/// construct the reader does not follow, no later line start is normal (fail
/// closed). Calls must come with increasing `p`: the file is read once.
struct Sh<'a> {
    data: &'a [u8],
    /// Read up to here, in the normal state; None once the reader stops (at a
    /// syntax error, or a construct it does not follow).
    pos: Option<usize>,
    /// Line starts in (lo, hi] are not normal; `hi` is `usize::MAX` once the
    /// reader has stopped inside a construct.
    lo: usize,
    hi: usize,
    /// sh's byte before a continued line.
    cont_end: Option<usize>,
    cont_prev: u8,
    /// Just after the latest byte escaped by a backslash.
    escaped: Option<usize>,
    /// A quote was never closed.
    open: bool,
}

impl<'a> Sh<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        let pos = Some(pos);
        Sh { data, pos, lo: 0, hi: 0, cont_end: None, cont_prev: b'\n', escaped: None, open: false }
    }

    fn normal(&mut self, p: usize) -> bool {
        let data = self.data;
        while let Some(mut i) = self.pos.filter(|&pos| pos < p) {
            let line_start = i == 0 || data.get(i - 1) == Some(&b'\n');
            if line_start && Some(i) != self.cont_end {
                i = sh_quiet_lines(upto(data, p), i);
                if i >= p {
                    self.pos = Some(i);
                    break;
                }
            }
            match find_any(data, SH_TOKENS, i) {
                Some(token) if token < p => self.pos = self.token(token),
                token => {
                    self.pos = Some(token.unwrap_or(data.len()));
                    break;
                }
            }
        }
        !(self.lo < p && p <= self.hi)
    }

    /// Mark the line starts up to `close` not normal; return where reading
    /// resumes, if it does.
    fn span(&mut self, start: usize, close: Close) -> Option<usize> {
        match close {
            Close::At(close) => {
                (self.lo, self.hi) = (start, close);
                Some(close + 1)
            }
            Close::Unclosed => {
                self.open = true;
                None
            }
            Close::Unfollowed => {
                (self.lo, self.hi) = (start, usize::MAX);
                None
            }
        }
    }

    fn byte_before(&self, i: usize) -> u8 {
        if Some(i) == self.cont_end {
            self.cont_prev
        } else if Some(i) == self.escaped {
            WORD
        } else if i == 0 {
            b'\n'
        } else {
            self.data[i - 1]
        }
    }

    /// Read the token at `i`: where reading resumes, if it does.
    fn token(&mut self, i: usize) -> Option<usize> {
        let data = self.data;
        match data[i] {
            b'\n' => Some(i + 1),
            b'#' if !SH_WORD_BREAK.contains(&self.byte_before(i)) => Some(i + 1),
            b'#' => Some(line_end(data, i)),
            b'\'' => {
                let close = find_byte(data, b'\'', i + 1).map_or(Close::Unclosed, Close::At);
                self.span(i, close)
            }
            b'"' => {
                let close = self.dquote(i + 1);
                self.span(i, close)
            }
            b'\\' => self.backslash(i),
            // dash drops a NUL, bash stops at it
            b'`' | 0 => self.span(i, Close::Unfollowed),
            _ => match self.construct(i) {
                Some(resume) => Some(resume),
                None => self.span(i, Close::Unfollowed),
            },
        }
    }

    fn backslash(&mut self, i: usize) -> Option<usize> {
        match self.data.get(i + 1) {
            Some(b'\n') => {
                self.cont_prev = self.byte_before(i);
                self.cont_end = Some(i + 2);
                (self.lo, self.hi) = (i, i + 2);
            }
            Some(0) => return self.span(i, Close::Unfollowed),
            _ => self.escaped = Some(i + 2),
        }
        Some(i + 2)
    }

    /// At a `$`, `<`, `>` or `(`: where reading resumes, or None if the
    /// construct is not followed.
    fn construct(&self, i: usize) -> Option<usize> {
        let data = self.data;
        let following = match data.get(i + 1) {
            Some(&c) if sh_give_up_after(data[i]).contains(&c) => c,
            _ => return Some(i + 1),
        };
        if following == b'{' {
            return sh_plain_brace(data, i);
        }
        None
    }

    /// The double quote that closes one opened before `j`.
    fn dquote(&self, mut j: usize) -> Close {
        let data = self.data;
        loop {
            let Some(k) = find_any(data, SH_IN_DQUOTE, j) else {
                return Close::Unclosed;
            };
            match data[k] {
                b'"' => return Close::At(k),
                b'\\' if data.get(k + 1) == Some(&0) => return Close::Unfollowed,
                b'\\' => j = k + 2,
                // `$"` and `$'` are a literal `$` inside double quotes
                b'$' if matches!(data.get(k + 1), Some(b'"' | b'\'')) => j = k + 1,
                b'$' => match self.construct(k) {
                    Some(resume) => j = resume,
                    None => return Close::Unfollowed,
                },
                _ => return Close::Unfollowed,
            }
        }
    }
}

// --- the stripper -------------------------------------------------------------------

/// A line segment `pos..end`, and where the next one starts. `lf` ends the
/// physical line, and `phys` is where it starts (before a BOM on line 1).
struct Segment {
    pos: usize,
    end: usize,
    next: usize,
    lf: usize,
    phys: usize,
    /// It starts its physical line.
    starts_line: bool,
    /// It is its whole physical line: it starts it, and no segment break ends it.
    whole_line: bool,
}

/// How `extent` reads a region; see there.
struct Reading {
    continues: bool,
    invisible: bool,
    comment: bool,
    scanning: bool,
}

/// A quote that may open a value. A soft one opens it only if it is closed.
#[derive(Clone, Copy)]
struct Opener {
    at: usize,
    soft: bool,
}

/// Where a quote closes; see `Stripper::quote_close`.
enum QuoteClose {
    At(usize),
    /// It never closes: the value runs to the end of the file.
    Never,
    /// A soft quote that never closes: it opened nothing.
    NotOpened,
}

/// What a removed value was.
fn value_kind(value: &[u8], commented: bool) -> Kind {
    if find(value, BEGIN, 0, value.len()).is_some() {
        Kind::PrivateKeyBlock
    } else if is_blank_only(value) {
        Kind::Whitespace
    } else if commented {
        Kind::CommentedValue
    } else {
        Kind::Value
    }
}

/// What is known about an assignment besides where it is.
struct Context {
    /// It is a commented-out `# KEY=`.
    commented: bool,
    quoted_key: bool,
    /// The line of the keep directive before it, or 0.
    keep: usize,
}

/// One removed span: the input bytes `removed`, which stood at output offset `at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cut {
    pub at: usize,
    pub removed: Range<usize>,
}

/// An assignment whose prefix was kept. `at` is the output offset right after
/// its separator; `cut` indexes the cut that removed its value, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Slot {
    pub key: String,
    pub commented: bool,
    pub at: usize,
    pub cut: Option<usize>,
}

/// `strip`'s result, plus where each removed span came from.
pub(crate) struct Traced {
    pub result: StripResult,
    pub cuts: Vec<Cut>,
    pub slots: Vec<Slot>,
}

/// Strip, and record every cut and every kept assignment.
pub(crate) fn trace(data: &[u8]) -> Traced {
    Stripper::new(data, true).run()
}

/// The input minus the ranges passed to `cut`, which come in order. When
/// tracing, it records each cut.
struct Output {
    bytes: Vec<u8>,
    kept_from: usize,
    tracing: bool,
    cuts: Vec<Cut>,
}

impl Output {
    fn cut(&mut self, data: &[u8], start: usize, stop: usize) {
        if start > self.kept_from {
            self.bytes.extend_from_slice(slice(data, self.kept_from, start));
        }
        // `stop` may be one past the end, after a last line with no LF.
        let (from, stop) = (start.max(self.kept_from), stop.min(data.len()));
        if self.tracing && stop > from {
            self.cuts.push(Cut { at: self.bytes.len(), removed: from..stop });
        }
        self.kept_from = self.kept_from.max(stop);
    }

    /// The output offset that input position `pos` will have, if kept.
    fn offset_of(&self, pos: usize) -> usize {
        self.bytes.len() + pos.saturating_sub(self.kept_from)
    }

    fn finish(mut self, data: &[u8]) -> Vec<u8> {
        self.bytes.extend_from_slice(slice(data, self.kept_from, data.len()));
        self.bytes
    }
}

/// Line numbers, counted forward: positions asked about never go back.
struct Lines {
    counted: usize,
    line: usize,
}

impl Lines {
    fn at(&mut self, data: &[u8], pos: usize) -> usize {
        self.line += slice(data, self.counted, pos).iter().filter(|&&c| c == b'\n').count();
        self.counted = pos;
        self.line
    }
}

/// The latest search for each closing quote, so that searches from inside one
/// already made are not repeated: the pass stays linear.
#[derive(Default)]
struct Closes {
    /// For `'`, `"` and `` ` ``: (searched from, found at).
    searches: [Option<(usize, Option<usize>)>; 3],
}

impl Closes {
    /// The first `quote` from `start` not after a backslash.
    fn find(&mut self, data: &[u8], quote: u8, start: usize) -> Option<usize> {
        let slot = &mut self.searches[match quote {
            b'\'' => 0,
            b'"' => 1,
            b'`' => 2,
            _ => unreachable!("only quotes open values"),
        }];
        if let Some((from, found)) = *slot {
            if from <= start && found.map_or(true, |found| start <= found) {
                return found;
            }
        }
        let mut close = find_byte(data, quote, start);
        while let Some(at) = close.filter(|&at| at > 0 && data[at - 1] == b'\\') {
            close = find_byte(data, quote, at + 1);
        }
        *slot = Some((start, close));
        close
    }
}

/// Whether docker and sh read the comments on a physical line as comments.
#[derive(Clone, Copy, PartialEq)]
enum Verdict {
    Comments,
    NotComments,
    /// Only if nothing before the comment lets sh run a command; the line has
    /// been checked for that up to `checked`.
    UnlessCommand {
        checked: usize,
    },
}

/// One pass over the input, one line segment at a time.
struct Stripper<'a> {
    data: &'a [u8],
    n: usize,
    out: Output,
    lines: Lines,
    findings: Vec<Finding>,
    notices: Vec<Notice>,
    slots: Vec<Slot>,
    /// Where a region that runs to EOF stops: before a final LF, as any value does.
    last: usize,
    /// The input has a segment break (a lone CR, U+2028 or U+2029).
    segmented: bool,
    bom: bool,
    sh: Sh<'a>,
    /// Where the latest dropped unit ended, and what it was.
    drop_next: Option<(usize, Kind)>,
    closes: Closes,
    /// The latest physical line judged, and its verdict.
    verdict: Option<(usize, Verdict)>,
    /// Something on the current physical line was kept, so its terminator stays.
    emitted: bool,
    /// The line of a keep directive waiting for the next line, or 0.
    keep_pending: usize,
}

impl<'a> Stripper<'a> {
    fn new(data: &'a [u8], tracing: bool) -> Self {
        let n = data.len();
        Stripper {
            data,
            n,
            out: Output { bytes: Vec::with_capacity(n), kept_from: 0, tracing, cuts: Vec::new() },
            lines: Lines { counted: 0, line: 1 },
            findings: Vec::new(),
            notices: Vec::new(),
            slots: Vec::new(),
            last: if data.ends_with(b"\n") { n - 1 } else { n },
            segmented: (0..n).any(|i| lone_break(data, i) > 0),
            bom: data.starts_with(BOM),
            sh: Sh::new(data, 0),
            drop_next: None,
            closes: Closes::default(),
            verdict: None,
            emitted: false,
            keep_pending: 0,
        }
    }

    fn cut(&mut self, start: usize, stop: usize) {
        self.out.cut(self.data, start, stop);
    }

    fn line_at(&mut self, pos: usize) -> usize {
        self.lines.at(self.data, pos)
    }

    fn notice(&mut self, line: usize, code: Code, key: Option<&str>) {
        let message = code.message();
        let message = match key {
            Some(key) => format!("{key}: {message}"),
            None => message.to_string(),
        };
        self.notices.push(Notice { line, code, message });
    }

    /// Bounds of the line terminator at `end` (an LF, or EOF).
    fn terminator(&self, end: usize, floor: usize) -> (usize, usize) {
        if end >= self.n {
            (self.n, self.n)
        } else if end > floor && self.data[end - 1] == b'\r' {
            (end - 1, end + 1)
        } else {
            (end, end + 1)
        }
    }

    /// Do docker and sh also read the comment segment at `pos` as a comment?
    fn comment_survives(&mut self, pos: usize, phys: usize, seg_end: usize) -> bool {
        if pos == phys {
            // a `#` that starts its line: only sh's state matters
            return self.sh.normal(phys);
        }
        let data = self.data;
        let verdict = match self.verdict {
            Some((line, verdict)) if line == phys => verdict,
            _ => self.judge(phys),
        };
        // sh reads a `#` after other text as a comment only if it starts a word,
        // or if the line holds nothing that lets a command assign anything.
        let verdict = match verdict {
            Verdict::UnlessCommand { checked } if checked < seg_end => {
                if find_any(upto(data, seg_end), SH_COMMAND_SPECIAL, checked).is_some() {
                    Verdict::NotComments
                } else {
                    Verdict::UnlessCommand { checked: seg_end }
                }
            }
            verdict => verdict,
        };
        self.verdict = Some((phys, verdict));
        verdict != Verdict::NotComments
    }

    /// The verdict on the physical line at `phys`, before looking past its start.
    fn judge(&mut self, phys: usize) -> Verdict {
        let data = self.data;
        // docker needs only whitespace before the line's first `#`.
        let docker_from = if self.bom && phys == 0 { 3 } else { phys };
        let docker_first = run_of(data, docker_from, docker_space);
        if data.get(docker_first) != Some(&b'#') || !self.sh.normal(phys) {
            Verdict::NotComments
        } else if data.get(skip(data, phys, is_blank)) == Some(&b'#') {
            Verdict::Comments
        } else {
            Verdict::UnlessCommand { checked: phys }
        }
    }

    /// Where a value or dropped region from `start` ends, and its notice codes.
    ///
    /// Returns the LF that ends its last line (`self.n` at EOF). `lf` ends
    /// the first line. `pending` are quotes that may open it. `continues`:
    /// backslash continuations apply.
    /// `invisible`: some parser does not see the quotes, so the lines inside
    /// them are still read. `comment`: the first line is a comment.
    /// `scanning`: the first segment is a line no rule recognised.
    ///
    /// The region grows while any parser's reading extends it. `walk` and
    /// `scan` only move forward, so the pass stays linear.
    fn extent(
        &mut self,
        start: usize,
        lf: usize,
        mut pending: Vec<Opener>,
        reading: Reading,
    ) -> (usize, Vec<Code>) {
        let Reading { continues, mut invisible, comment, mut scanning } = reading;
        let data = self.data;
        let (mut end, mut codes) = (lf, Vec::new());
        let (mut walk, mut scan) = (start, start);
        loop {
            // The dotenv reading: a quote holds the value until it closes.
            if let Some(opener) = pending.pop() {
                let quote = data[opener.at];
                let close = match self.quote_close(opener) {
                    QuoteClose::At(close) => close,
                    QuoteClose::Never => {
                        codes.push(Code::UnterminatedQuote);
                        return (self.last, codes);
                    }
                    QuoteClose::NotOpened => continue,
                };
                if close > end {
                    end = line_end(data, close);
                }
                if invisible || !clean_close(data, close + 1) {
                    // Some parser reads past this quote, and godotenv and sh may
                    // start another assignment right after it.
                    scanning = scanning || !comment;
                } else {
                    // An escaped quote inside is where python-dotenv (`\\"`), sh
                    // (`'...\'`) or npm dotenv's backtracking may close it instead.
                    let alt = find_byte(upto(data, close), quote, opener.at + 1);
                    walk = walk.max(alt.unwrap_or(close) + 1);
                    scanning = alt.is_some();
                }
                continue;
            }
            // Lines inside the region match no rule, so some parser does not see
            // them: a quote that starts one may open a value of its own, and so,
            // when `scanning`, may a quote after a separator.
            let found = if walk < end { walk_match(upto(data, end), walk, scanning) } else { None };
            if let Some((found_end, group)) = found {
                (walk, scanning, invisible) = (found_end, true, true);
                let at_line_start = group == Walked::LineStartQuote;
                if group == Walked::SeparatorQuote
                    || (at_line_start && quote_can_open(data, walk - 1))
                {
                    pending.push(Opener { at: walk - 1, soft: at_line_start });
                }
                continue;
            }
            // The PEM rule: a `-----BEGIN ` holds the region open to `-----END `.
            if let Some(begin) = find(data, BEGIN, scan, end) {
                let Some(stop) = find(data, END, begin + BEGIN.len(), self.n) else {
                    codes.push(Code::PemUnterminated);
                    return (self.last, codes);
                };
                scan = stop + END.len();
                if stop > end {
                    end = line_end(data, stop);
                }
            } else if continues && self.continued(start, lf, end) {
                // The sh reading: a backslash continues the line.
                if !codes.contains(&Code::Continuation) {
                    codes.push(Code::Continuation);
                }
                scan = end;
                end = line_end(data, end + 1);
            } else {
                return (end, codes);
            }
        }
    }

    /// The quotes that may open the value after `sep_end` (none soft), and
    /// whether some parser does not see them, so that it still reads the lines
    /// inside them.
    fn value_quotes(&self, seg: &Segment, sep_end: usize, cx: &Context) -> (Vec<Opener>, bool) {
        let data = self.data;
        let (pos, line) = (seg.pos, upto(data, seg.lf));
        let mut openers = Vec::new();
        if let Some(at) = quote_after_space(line, sep_end) {
            openers.push(Opener { at, soft: false });
        }
        let colon = data[sep_end - 1] == b':';
        if !cx.commented && colon {
            let equals = python_dotenv_equals(line, sep_end - 1);
            if let Some(at) = equals.and_then(|equals| quote_after_space(line, equals)) {
                openers.push(Opener { at, soft: false });
            }
        }
        // Quotes some parser does not see: in a comment, after `:` (python-dotenv),
        // a quoted key (npm dotenv), after a BOM (which a latin-1 reader sees as
        // three characters), after a segment break, whitespace
        // other than spaces and tabs (python-dotenv stops at a CR), a line ending
        // in `:` (npm dotenv), or a backtick (python-dotenv).
        let invisible = cx.commented
            || openers.first().is_some_and(|first| {
                colon
                    || cx.quoted_key
                    || !seg.starts_line
                    || (pos == 3 && self.bom)
                    || data[first.at] == b'`'
                    || !is_blank_only(slice(data, sep_end, first.at))
                    || after_empty_colon(data, pos)
            });
        (openers, invisible)
    }

    /// Where the quote at `opener` closes: what the npm dotenv, python-dotenv
    /// and godotenv regexes find, and never before sh's closing quote. A soft
    /// quote that never closes opened nothing.
    fn quote_close(&mut self, opener: Opener) -> QuoteClose {
        let data = self.data;
        let quote = data[opener.at];
        match self.closes.find(data, quote, opener.at + 1) {
            Some(close) => QuoteClose::At(close),
            None if !opener.soft => QuoteClose::Never,
            // Those regexes backtrack to the last matching quote, and
            // python-dotenv's quoted key and sh's '...' ignore backslashes.
            None => match data.iter().rposition(|&c| c == quote) {
                Some(close) if close > opener.at => QuoteClose::At(close),
                _ => QuoteClose::NotOpened,
            },
        }
    }

    /// Does the line ending at `end` continue onto the next with a backslash?
    /// sh does not continue a ` #` comment, and dotenv parsers never do.
    fn continued(&self, start: usize, lf: usize, end: usize) -> bool {
        let data = self.data;
        end + 1 < self.n
            && upto(data, end).ends_with(b"\\")
            && odd_backslashes_before(data, end)
            && !(end == lf && sh_reads_line_alone(data, start, lf))
    }

    /// Keep the line through its separator and drop the value.
    fn assignment(&mut self, seg: &Segment, sep_end: usize, key: &str, cx: Context) -> usize {
        let (data, pos, lf) = (self.data, seg.pos, seg.lf);
        if self.out.tracing {
            let at = self.out.offset_of(sep_end);
            self.slots.push(Slot { key: key.to_string(), commented: cx.commented, at, cut: None });
        }
        let line = upto(data, lf);
        let (openers, invisible) = self.value_quotes(seg, sep_end, &cx);
        // A `-----BEGIN ` in the key is not looked for: the key would stay but
        // its `-----END ` line would not, so a second pass would differ.
        let (end, codes) = if !openers.is_empty()
            || self.segmented
            || line.ends_with(b"\\")
            || find(data, BEGIN, sep_end, lf).is_some()
        {
            let reading = Reading {
                continues: !cx.commented,
                invisible,
                comment: cx.commented,
                scanning: false,
            };
            self.extent(sep_end, lf, openers, reading)
        } else {
            (lf, Vec::new())
        };
        if cx.keep > 0 {
            // Judged on the line alone: the kept bytes are the only value bytes
            // left, and a second pass must read them the same way.
            if end == lf && seg.whole_line && sh_reads_line_alone(data, pos, lf) {
                return (lf + 1).min(self.n);
            }
            self.notice(cx.keep, Code::KeepMultiline, Some(key));
        }
        let (term_start, term_end) = self.terminator(end, sep_end);
        if term_start == sep_end && codes.is_empty() {
            return term_end;
        }
        let line = self.line_at(pos);
        for code in codes {
            self.notice(line, code, Some(key));
        }
        if term_start > sep_end {
            let before = self.out.cuts.len();
            self.cut(sep_end, term_start);
            if self.out.tracing && self.out.cuts.len() > before {
                if let Some(slot) = self.slots.last_mut() {
                    slot.cut = Some(before);
                }
            }
            let kind = value_kind(slice(data, sep_end, term_start), cx.commented);
            self.findings.push(Finding { line, kind, key: Some(key.to_string()) });
        }
        term_end
    }

    /// Does a dropped segment open a region beyond itself? Then the quotes
    /// that may open it (soft). `first` is as for `drop`.
    fn region_openers(&self, seg: &Segment, first: Option<usize>) -> Option<Vec<Opener>> {
        let data = self.data;
        let bounded = upto(data, seg.end);
        let at = drop_trigger(bounded, seg.pos)?;
        let quote = first.and_then(|first| line_start_quote(data, seg.pos, first, seg.end));
        let openers: Vec<Opener> = quote.map(|at| Opener { at, soft: true }).into_iter().collect();
        // A segment that looks like `KEY=` to some parser (`@@@="..."`,
        // `1KEY: "..."`) keeps the rest of the physical line as its value for
        // parsers that do not break the line here.
        let sep = first.and(find_any(bounded, b"=:", at));
        let mid_line = seg.next <= seg.lf;
        let opens = !openers.is_empty()
            || find(bounded, BEGIN, at, seg.end).is_some()
            || sep.is_some_and(|sep| mid_line || quote_after_separator(bounded, sep));
        opens.then_some(openers)
    }

    /// Drop the segment and any region it opens.
    ///
    /// `first` is its first non-blank byte, or None for a comment line, where no
    /// parser reads quotes.
    fn drop(&mut self, seg: &Segment, first: Option<usize>, mut code: Code) -> usize {
        let data = self.data;
        let pos = seg.pos;
        let mut codes = Vec::new();
        let (mut term_start, mut term_end) = (seg.end, seg.next);
        let mut kind = Kind::DroppedLine;
        if let Some(openers) = self.region_openers(seg, first) {
            let reading = Reading {
                continues: false,
                invisible: true,
                comment: false,
                scanning: first.is_some(),
            };
            let (end, extra) = self.extent(pos, seg.lf, openers, reading);
            codes = extra;
            (term_start, term_end) = self.terminator(end, pos);
            if find(data, BEGIN, pos, term_start).is_some() {
                kind = Kind::PrivateKeyBlock;
                code = Code::PrivateKeyBlock;
            }
        }
        // After a kept segment the terminator stays, so the next line still
        // starts a line and a second pass reads the same.
        self.cut(pos, if self.emitted { term_start } else { term_end });
        // Back-to-back dropped units are one finding, with the first one's notice.
        if self.drop_next != Some((pos, kind)) {
            let line = self.line_at(pos);
            self.findings.push(Finding { line, kind, key: None });
            self.notice(line, code, None);
        }
        if !codes.is_empty() {
            let line = self.line_at(pos);
            for extra in codes {
                self.notice(line, extra, None);
            }
        }
        self.drop_next = Some((term_end, kind));
        term_end
    }

    fn run(mut self) -> Traced {
        let (data, n) = (self.data, self.n);
        let mut pos = if self.bom { 3 } else { 0 };
        if !self.bom && (data.starts_with(b"\xff\xfe") || data.starts_with(b"\xfe\xff")) {
            self.notice(1, Code::Utf16, None);
        }
        while pos < n {
            let lf = find_byte(data, b'\n', pos).unwrap_or(n);
            // sh and docker see the BOM as part of the first line, and a copied
            // BOM counts as kept content: no later segment may be glued onto it.
            let phys = if self.bom && pos == 3 { 0 } else { pos };
            self.emitted = phys != pos;
            let line_start = pos;
            loop {
                let seg = self.next_segment(pos, line_start, phys, lf);
                pos = self.segment(&seg);
                if pos > lf || pos >= n {
                    break;
                }
            }
        }
        if self.keep_pending > 0 {
            self.notice(self.keep_pending, Code::KeepUnused, None);
        }
        let cuts = std::mem::take(&mut self.out.cuts);
        let result = StripResult {
            output: self.out.finish(data),
            findings: self.findings,
            notices: self.notices,
        };
        Traced { result, cuts, slots: self.slots }
    }

    /// The segment at `pos`, on the physical line that starts at `line_start`
    /// (`phys` before a BOM) and ends at `lf`.
    fn next_segment(&self, pos: usize, line_start: usize, phys: usize, lf: usize) -> Segment {
        let data = self.data;
        let n = self.n;
        // The line's content ends before a CRLF's CR.
        let cend = if line_start < lf && lf < n && data[lf - 1] == b'\r' { lf - 1 } else { lf };
        let line = upto(data, cend);
        let brk =
            if self.segmented { (pos..cend).find(|&i| segment_break(line, i) > 0) } else { None };
        let (end, next) = match brk {
            Some(at) => (at, at + segment_break(line, at)),
            None => (cend, lf + 1),
        };
        let starts_line = pos == line_start;
        let whole_line = starts_line && brk.is_none();
        Segment { pos, end, next, lf, phys, starts_line, whole_line }
    }

    /// Strip one segment; return where reading continues.
    fn segment(&mut self, seg: &Segment) -> usize {
        let keep = std::mem::take(&mut self.keep_pending);
        let bounded = upto(self.data, seg.end);
        let first = skip(bounded, seg.pos, is_blank);
        if keep > 0 && assignment_match(bounded, seg.pos).is_none() {
            self.notice(keep, Code::KeepUnused, None);
        }
        if first == seg.end {
            self.emitted = true;
            return seg.next;
        }
        if self.data[first] == b'#' {
            return self.comment(seg);
        }
        let Some((sep_end, key, quoted_key)) = assignment_match(bounded, seg.pos) else {
            return self.drop(seg, Some(first), Code::DroppedLine);
        };
        let key = String::from_utf8_lossy(key);
        let cx = Context { commented: false, quoted_key, keep };
        self.assignment(seg, sep_end, &key, cx)
    }

    /// A segment that starts with `#`: a commented-out assignment, a comment to
    /// keep (or the keep directive), or a line that sh or docker would not read
    /// as a comment, which is dropped.
    fn comment(&mut self, seg: &Segment) -> usize {
        let bounded = upto(self.data, seg.end);
        let comment = comment_match(bounded, seg.pos);
        if let Comment::Assignment(sep_end, key) = comment {
            let key = String::from_utf8_lossy(key);
            let cx = Context { commented: true, quoted_key: false, keep: 0 };
            return self.assignment(seg, sep_end, &key, cx);
        }
        if find(bounded, BEGIN, seg.pos, seg.end).is_some() {
            return self.drop(seg, None, Code::DroppedLine);
        }
        if !self.comment_survives(seg.pos, seg.phys, seg.end) {
            return self.drop(seg, None, Code::NotAComment);
        }
        if comment == Comment::Keep && seg.whole_line {
            self.keep_pending = self.line_at(seg.pos);
        } else {
            self.emitted = true;
        }
        seg.next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn findings(data: &[u8]) -> Vec<(usize, &'static str, Option<String>)> {
        let result = strip(data);
        result.findings.into_iter().map(|f| (f.line, f.kind.name(), f.key)).collect()
    }

    fn codes(data: &[u8]) -> Vec<&'static str> {
        strip(data).notices.into_iter().map(|n| n.code.name()).collect()
    }

    fn is_subsequence(needle: &[u8], haystack: &[u8]) -> bool {
        let mut rest = haystack.iter();
        needle.iter().all(|byte| rest.any(|c| c == byte))
    }

    /// The contract every output keeps: unchanged exactly when nothing was
    /// found, idempotent, and a subsequence of the input.
    fn assert_contract(data: &[u8]) {
        let result = strip(data);
        assert_eq!(result.output == data, result.findings.is_empty(), "{data:?}");
        assert!(is_subsequence(&result.output, data), "{data:?}");
        assert_eq!(strip(&result.output).output, result.output, "{data:?}");
    }

    #[test]
    fn plain_assignment() {
        let expected = StripResult {
            output: b"A=\n".to_vec(),
            findings: vec![Finding { line: 1, kind: Kind::Value, key: Some("A".into()) }],
            notices: vec![],
        };
        assert_eq!(strip(b"A=1\n"), expected);
    }

    #[test]
    fn findings_have_lines_kinds_and_keys() {
        let key = |k: &str| Some(k.to_string());
        assert_eq!(findings(b"#A=1\n"), [(1, "commented_value", key("A"))]);
        assert_eq!(
            findings(b"A= \nB=\t\n"),
            [(1, "whitespace", key("A")), (2, "whitespace", key("B"))]
        );
        assert_eq!(
            findings(b"x\rA=1\ny\n\nB=2\n"),
            [
                (1, "dropped_line", None),
                (1, "value", key("A")),
                (2, "dropped_line", None),
                (4, "value", key("B"))
            ]
        );
        assert_eq!(
            findings(b"K=-----BEGIN X-----\nabc\n-----END X-----\nN=1\n"),
            [(1, "private_key_block", key("K")), (4, "value", key("N"))]
        );
    }

    #[test]
    fn notices() {
        assert_eq!(codes(b"# dotenv-stripout: keep\n\nA=1\n"), ["keep_unused"]);
        assert_eq!(codes(b"# dotenv-stripout: keep\nA='x\ny'\n"), ["keep_multiline"]);
        assert_eq!(codes(b"A=x\\\ny\n"), ["continuation"]);
        assert_eq!(codes(b"A=-----BEGIN x\n"), ["pem_unterminated"]);
        assert_eq!(codes(&[0xff, 0xfe, b'A', 0]), ["utf16", "dropped_line"]);
        assert_eq!(codes(b"A='x\n# c\n"), ["unterminated_quote"]);
        assert_eq!(codes(b"A=$(x\n# c\n"), ["not_a_comment"]);
    }

    #[test]
    fn keep_directive_keeps_its_line() {
        let data = b"# dotenv-stripout: keep\nA=1\nB=2\n";
        assert_eq!(strip(data).output, b"# dotenv-stripout: keep\nA=1\nB=\n");
    }

    #[test]
    fn sh_nul_after_backslash_in_double_quotes() {
        // A path that generated inputs rarely reach.
        assert_eq!(strip(b"A=\"\\\x00\"\n# c\n").output, b"A=\n");
    }

    /// A small xorshift generator: no dependencies.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    #[test]
    fn byte_soup_never_panics_and_keeps_the_contract() {
        #[rustfmt::skip]
        let tokens: [&[u8]; 34] = [
            b"A", b"KEY", b"1K", b"@@", b"export ", b"=", b":", b" ", b"\t", b"#", b"# ", b"'", b"\"",
            b"`", b"\\", b"\n", b"\r", b"\r\n", b"\x00", b"\xe2\x80\xa8", b"\xc2\xa0", b"\x0c",
            b"\xef\xbb\xbf", b"\xff\xfe", b"-----BEGIN ", b"-----END ", b"# dotenv-stripout: keep\n",
            b"$", b"{", b"}", b"(", b"<", b"x", b"\xe2\x80",
        ];
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..20_000 {
            let mut data = Vec::new();
            for _ in 0..rng.below(40) {
                data.extend_from_slice(tokens[rng.below(tokens.len())]);
            }
            assert_contract(&data);
        }
    }

    // --- the regex translations ---

    #[test]
    fn assignment_match_backtracks_out_of_export() {
        let key = |s: &'static [u8]| assignment_match(s, 0);
        assert_eq!(key(b"  A = 1"), Some((5, &b"A"[..], false)));
        assert_eq!(key(b"export A=1"), Some((9, &b"A"[..], false)));
        assert_eq!(key(b"export=1"), Some((7, &b"export"[..], false)));
        assert_eq!(key(b"export :1"), Some((8, &b"export"[..], false)));
        assert_eq!(key(b"export\t'A.b-c':"), Some((15, &b"A.b-c"[..], true)));
        assert_eq!(key(b"\"A\" =x"), Some((5, &b"A"[..], true)));
        assert_eq!(key(b"export A B=1"), None);
        assert_eq!(key(b"'A\"=1"), None);
        assert_eq!(key(b"1A=1"), None);
        assert_eq!(key(b"A"), None);
    }

    #[test]
    fn comment_match_alternatives() {
        assert_eq!(comment_match(b" ## dotenv-stripout:keep \t", 0), Comment::Keep);
        assert_eq!(comment_match(b"# dotenv-stripout: keep x", 0), Comment::Other);
        assert_eq!(comment_match(b"# A=1", 0), Comment::Assignment(4, b"A"));
        assert_eq!(
            comment_match(b"#\xc2\xa0# \xc2\xa0export K = 1", 0),
            Comment::Assignment(17, b"K")
        );
        assert_eq!(comment_match(b"# export=1", 0), Comment::Assignment(9, b"export"));
        assert_eq!(comment_match(b"#A_1 :x", 0), Comment::Assignment(6, b"A_1"));
        assert_eq!(comment_match(b"# NOTE: x", 0), Comment::Other);
        assert_eq!(comment_match(b"# A.B: x", 0), Comment::Other);
        assert_eq!(comment_match(b"\xc2\xa0# A=1", 0), Comment::Other);
    }

    #[test]
    fn space_classes() {
        let spaces: &[u8] = b" \t\x0b\x0c\x1c\x1f\x85\xa0\xc2\x85\xc2\xa0\xe1\x9a\x80\xe2\x80\x80\xe2\x80\x8a\xe2\x80\xaf\xe2\x81\x9f\xe3\x80\x80\xef\xbb\xbfx";
        assert_eq!(run_of(spaces, 0, one_space), spaces.len() - 1);
        assert_eq!(run_of(b"\r\xe2\x80\xa8 \xe2\x80\xa9'", 0, run_space), 8);
        assert_eq!(run_of(b"\xe2\x80\xa8", 0, one_space), 0);
        assert_eq!(run_of(b"\n\r\xe2\x80\xa8\xc2\xa0\x1c", 0, docker_space), 7);
        assert_eq!(lone_break(b"\r\n", 0), 0);
        assert_eq!(lone_break(b"\r", 0), 1);
        assert_eq!(segment_break(b"\r\n", 0), 1);
    }

    #[test]
    fn python_dotenv_equals_takes_the_longest_key() {
        assert_eq!(python_dotenv_equals(b":B=\"x", 0), Some(3));
        assert_eq!(python_dotenv_equals(b":B \xc2\xa0= ", 0), Some(6));
        assert_eq!(python_dotenv_equals(b":B\xc2\xa0=", 0), Some(5));
        assert_eq!(python_dotenv_equals(b": B=", 0), None);
        assert_eq!(python_dotenv_equals(b":B#=", 0), None);
    }

    #[test]
    fn quote_matches() {
        assert_eq!(quote_after_space(b" \r\"", 0), Some(2));
        assert_eq!(quote_after_space(b" x\"", 0), None);
        assert_eq!(line_start_quote_match(b" export\xc2\xa0'", 0), Some(9));
        assert_eq!(line_start_quote_match(b"export'", 0), None);
        assert!(quote_after_separator(b"a=b: `", 0));
        assert!(!quote_after_separator(b"a=b `", 0));
        assert_eq!(drop_trigger(b"ab-----BEGIN x", 0), Some(2));
        assert_eq!(drop_trigger(b"ab-----BEGIN", 0), None);
    }

    #[test]
    fn walk_match_groups() {
        assert_eq!(walk_match(b"x\n  '", 0, false), Some((5, Walked::LineStartQuote)));
        assert_eq!(walk_match(b"x\nexport y", 0, false), Some((9, Walked::Plain)));
        assert_eq!(walk_match(b"a= \"b", 0, false), None);
        assert_eq!(walk_match(b"a= \"b", 0, true), Some((4, Walked::SeparatorQuote)));
        // A CRLF breaks the line at its LF, but a CR at the end of the slice
        // is a lone CR: the slice's end is the end of input.
        assert_eq!(walk_match(b"x\r\n", 0, false), Some((3, Walked::Plain)));
        assert_eq!(walk_match(&b"x\r\n"[..2], 0, false), Some((2, Walked::Plain)));
    }

    #[test]
    fn sh_patterns() {
        assert_eq!(sh_quiet_lines(b"a b\n  # '\nc$\n", 0), 10);
        assert_eq!(sh_quiet_lines(b"a b", 0), 0);
        assert_eq!(sh_plain_brace(b"${A_1}x", 0), Some(6));
        assert_eq!(sh_plain_brace(b"${1}", 0), None);
        assert_eq!(blank_or_comment_end(b" # x\ry", 0), 4);
    }
}
