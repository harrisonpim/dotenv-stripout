//! Property tests for the stripper's invariants: strip() never panics; it is
//! idempotent; its output is a subsequence of its input; keys survive; and no
//! value byte survives. And for restore(): it gives back the same version
//! exactly, always strips back to the blob (conflict markers aside), and
//! values follow their keys.
//!
//! Each property runs 256 cases. Set `PROPTEST_CASES` for more: 5000 is a
//! thorough run.
//!
//! The generated .env documents draw every value byte that matters from
//! PAYLOAD, an alphabet that never appears in keys, comments, the keep
//! directive or any other text the stripper may keep. So "no payload byte in
//! the output" is a stronger check than the spec's "no value substring of 4
//! or more bytes survives".

use std::iter::once;

use dotenv_stripout::restore::restore;
use dotenv_stripout::strip::strip;
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;
use proptest::strategy::{Just, Union};

type Bytes = Vec<u8>;

/// The concatenation of what each strategy generates.
macro_rules! seq {
    ($($part:expr),+ $(,)?) => {
        vec![$($part.boxed()),+].prop_map(|parts: Vec<Bytes>| parts.concat())
    };
}

// --- alphabets -------------------------------------------------------------------

// Value bytes, with `ñ`, 0xff and 0xfe: disjoint from keys, prose, `export`,
// the BOM, NBSP, U+2028, U+2029, the keep directive, the PEM markers and the
// structural characters.
const PAYLOAD_ASCII: &[u8] = b"abcfgh!%&*+,/;<>?@^|";
const PAYLOAD_NON_ASCII: &[&[u8]] = &[b"\xc3\xb1", b"\xff", b"\xfe"];
/// Every run of payload gets a unique tag `~<code>~` of these letters.
const TAG_LETTERS: &[u8] = b"abcfgh";
// Prose comment words: letters in none of PAYLOAD, `export` or the directive.
const PROSE: &[u8] = b"jlmwyz";
const KEPT_VALUE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const KEY_START: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ_";
const KEY_BYTES: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_.-";
const SEGMENT_BREAKS: &[&[u8]] = &[b"\r", b"\xe2\x80\xa8", b"\xe2\x80\xa9"];
const QUOTES: &[&[u8]] = &[b"'", b"\"", b"`"];
const BOM: &[u8] = b"\xef\xbb\xbf";
const PEM_BEGIN: &[u8] = b"-----BEGIN RSA PRIVATE KEY-----";
const PEM_END: &[u8] = b"-----END RSA PRIVATE KEY-----";
const DIRECTIVES: &[&[u8]] =
    &[b"# dotenv-stripout: keep", b"#dotenv-stripout:keep", b"  ## dotenv-stripout: keep "];

fn is_payload(byte: u8) -> bool {
    PAYLOAD_ASCII.contains(&byte) || b"~\xc3\xb1\xff\xfe".contains(&byte)
}

/// The payload bytes present in `output`, in order.
fn leaked_payload(output: &[u8]) -> Bytes {
    output.iter().copied().filter(|&b| is_payload(b)).collect()
}

/// The length of the payload unit at the start of `data`, if one is there.
fn payload_unit(data: &[u8]) -> Option<usize> {
    match data {
        [b'\xc3', b'\xb1', ..] => Some(2),
        [b, ..] if PAYLOAD_ASCII.contains(b) || *b >= 0xfe => Some(1),
        _ => None,
    }
}

// --- byte helpers ----------------------------------------------------------------

fn cat(parts: &[&[u8]]) -> Bytes {
    parts.concat()
}

fn numbered(text: &[u8], index: usize) -> Bytes {
    cat(&[text, format!("_{index}").as_bytes()])
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack[from..].windows(needle.len()).position(|window| window == needle).map(|at| at + from)
}

/// True if `needle` is an ordered, not necessarily contiguous, subsequence.
fn is_subsequence(needle: &[u8], haystack: &[u8]) -> bool {
    let mut rest = haystack.iter();
    needle.iter().all(|byte| rest.any(|b| b == byte))
}

/// `number` in base `letters.len()`, least significant digit first.
fn code(mut number: usize, letters: &[u8]) -> Bytes {
    let mut digits = Vec::new();
    loop {
        digits.push(letters[number % letters.len()]);
        number /= letters.len();
        if number == 0 {
            return digits;
        }
    }
}

fn prose_tag(number: usize) -> Bytes {
    cat(&[b"q", &code(number, PROSE), b"q"])
}

/// Append a unique `~<code>~` to every payload run. The tags are payload
/// bytes only, so no rule reads the document differently.
fn tag_payload(data: &[u8]) -> Bytes {
    let (mut tagged, mut runs, mut i) = (Vec::new(), 0, 0);
    while i < data.len() {
        let start = i;
        while let Some(unit) = payload_unit(&data[i..]) {
            i += unit;
        }
        if i == start {
            tagged.push(data[i]);
            i += 1;
            continue;
        }
        tagged.extend_from_slice(&data[start..i]);
        tagged.extend(cat(&[b"~", &code(runs, TAG_LETTERS), b"~"]));
        runs += 1;
    }
    tagged
}

// --- strategies ------------------------------------------------------------------

fn lit(bytes: impl Into<Bytes>) -> Just<Bytes> {
    Just(bytes.into())
}

fn pick(options: &'static [&'static [u8]]) -> impl Strategy<Value = Bytes> {
    select(options).prop_map(<[u8]>::to_vec)
}

fn indent() -> impl Strategy<Value = Bytes> {
    pick(&[b"", b"", b"", b" ", b"  ", b"\t"])
}

fn spaces() -> impl Strategy<Value = Bytes> {
    pick(&[b"", b"", b" ", b"  ", b"\t"])
}

fn newline() -> impl Strategy<Value = Bytes> {
    pick(&[b"\n", b"\n", b"\n", b"\r\n"])
}

fn payload_word() -> impl Strategy<Value = Bytes> {
    // uniform over the payload units
    let unit = prop_oneof![
        PAYLOAD_ASCII.len() as u32 => select(PAYLOAD_ASCII).prop_map(|b| vec![b]),
        PAYLOAD_NON_ASCII.len() as u32 => pick(PAYLOAD_NON_ASCII),
    ];
    vec(unit, 1..=6).prop_map(|units| units.concat())
}

fn key_name(index: usize) -> impl Strategy<Value = Bytes> {
    (select(KEY_START), vec(select(KEY_BYTES), 0..=5))
        .prop_map(move |(first, rest)| numbered(&cat(&[&[first], &rest]), index))
}

/// A single-line unquoted value: starts with payload, never ends with `\`.
///
/// Quotes appear only straight after a payload character (mid-word, like
/// `Harrison's`), so no rule can read them as opening a quoted span. Without
/// `comments` it holds no ` #` (an inline comment).
fn unquoted_value(breaks: bool, comments: bool) -> impl Strategy<Value = Bytes> {
    let mut extras: Vec<&'static [u8]> = vec![b" ", b"\t", b"=", b":", b"$", b"{", b"}", b"\\"];
    if comments {
        extras.push(b" #");
    }
    if breaks {
        extras.extend_from_slice(SEGMENT_BREAKS);
    }
    let mid_word_quote = prop::option::of(seq!(pick(QUOTES), payload_word()));
    let part = (select(extras), payload_word(), mid_word_quote)
        .prop_map(|(extra, word, quote)| cat(&[extra, &word, &quote.unwrap_or_default()]));
    (payload_word(), vec(part, 0..=4)).prop_map(|(first, rest)| cat(&[&first, &rest.concat()]))
}

/// A quoted value, possibly over several lines, always closed.
fn quoted_value(comment_lines: bool) -> impl Strategy<Value = Bytes> {
    select(b"\"'`".as_slice()).prop_flat_map(move |quote| {
        let line_head: &[u8] = if comment_lines { b"# " } else { b"" };
        let new_line = seq!(
            pick(&[b"\n", b"\r\n", b"\r"]),
            lit(line_head),
            pick(&[b"", b"# ", b"KEYLIKE=", b"  ", b"#"]),
        );
        // an escaped quote or another quote character, after payload
        let quote_chars: Vec<Bytes> = once(vec![b'\\', quote])
            .chain(b"\"'`".iter().filter(|&&q| q != quote).map(|&q| vec![q]))
            .collect();
        let gap = prop_oneof![
            3 => lit(b""),
            1 => new_line,
            1 => pick(&[b" ", b"\t", b"#", b"=", b":", b" # "]),
            1 => seq!(payload_word(), select(quote_chars)),
        ];
        let after = prop_oneof![
            2 => lit(b""),
            1 => seq!(lit(b" # "), payload_word()),
            1 => seq!(lit(b" "), payload_word()),
        ];
        seq!(
            lit([quote]),
            prop_oneof![lit(b""), payload_word()],
            vec(seq!(gap, payload_word()), 0..=5).prop_map(|parts| parts.concat()),
            lit([quote]),
            after,
        )
    })
}

/// An unquoted value continued over lines with a trailing backslash.
///
/// The first line holds no inline comment: a trailing backslash inside one is
/// not a continuation, so the lines after it would not be part of the value.
fn continued_value() -> impl Strategy<Value = Bytes> {
    let line = seq!(pick(&[b"", b"# ", b"KEYLIKE=", b"  "]), payload_word());
    (unquoted_value(false, false), vec(line, 1..=3)).prop_map(|(first, rest)| {
        once(first).chain(rest).collect::<Vec<_>>().join(b"\\\n".as_slice())
    })
}

fn pem_value(comment: bool) -> impl Strategy<Value = Bytes> {
    let body = vec(vec(select(b"abcfgh+/".as_slice()), 1..=12), 1..=4);
    (body, any::<bool>(), newline(), any::<bool>()).prop_map(
        move |(mut body, padded, newline, quoted)| {
            if padded {
                body.last_mut().unwrap().extend_from_slice(b"==");
            }
            let hash: &[u8] = if comment { b"# " } else { b"" };
            let lines: Vec<Bytes> = once(PEM_BEGIN.to_vec())
                .chain(body.iter().map(|line| cat(&[hash, line])))
                .chain(once(cat(&[hash, PEM_END])))
                .collect();
            let text = lines.join(newline.as_slice());
            if quoted {
                cat(&[b"\"", &text, b"\""])
            } else {
                text
            }
        },
    )
}

fn json_value() -> impl Strategy<Value = Bytes> {
    // Field names avoid payload letters: an earlier unclosed quote can turn
    // them into quoted keys, which are kept.
    let field = (pick(&[b"type", b"token_uri", b"user"]), payload_word())
        .prop_map(|(name, value)| cat(&[b"  \"", &name, b"\": \"", &value, b"\""]));
    vec(field, 1..=3).prop_map(|fields| cat(&[b"'{\n", &fields.join(b",\n".as_slice()), b"\n}'"]))
}

/// One piece of a document: its text, and the text expected verbatim in the
/// output, if any.
#[derive(Clone, Debug)]
struct Chunk {
    data: Bytes,
    prefix: Option<Bytes>,
    /// False if the chunk may legitimately swallow later keys (fail closed).
    safe: bool,
}

impl Chunk {
    fn plain(data: Bytes) -> Self {
        Chunk { data, prefix: None, safe: true }
    }

    fn with_prefix(prefix: Bytes, value: &[u8]) -> Self {
        Chunk { data: cat(&[&prefix, value]), prefix: Some(prefix), safe: true }
    }
}

fn assignment(index: usize) -> impl Strategy<Value = Chunk> {
    let key = (key_name(index), 0..5).prop_map(|(key, style)| match style {
        3 => cat(&[b"'", &key, b"'"]),
        4 => cat(&[b"\"", &key, b"\""]),
        _ => key,
    });
    let prefix = seq!(
        indent(),
        pick(&[b"", b"", b"export ", b"export\t"]),
        key,
        spaces(),
        pick(&[b"=", b"=", b"=", b":"]),
    );
    let value = prop_oneof![
        pick(&[b"", b" ", b"\t"]),
        unquoted_value(true, true),
        seq!(spaces(), unquoted_value(true, true)),
        seq!(spaces(), quoted_value(false)),
        continued_value(),
        pem_value(false),
        json_value(),
    ];
    (prefix, value).prop_map(|(prefix, value)| Chunk::with_prefix(prefix, &value))
}

fn commented_assignment(index: usize) -> impl Strategy<Value = Chunk> {
    let hashes = || pick(&[b"#", b"# ", b"## ", b"#\t"]);
    let assigned = (
        seq!(indent(), hashes(), pick(&[b"", b"export "]), key_name(index), spaces(), lit(b"="),),
        prop_oneof![lit(b""), unquoted_value(true, true), quoted_value(true), pem_value(true),],
    );
    // `# UPPER_KEY: value`: the key needs a `_` or a digit, which the index gives
    let upper_key = vec(select(b"ABCXYZ".as_slice()), 0..=4)
        .prop_map(move |key| numbered(&cat(&[b"K", &key]), index));
    let colon = (
        seq!(indent(), hashes(), upper_key, spaces(), lit(b":")),
        prop_oneof![lit(b""), unquoted_value(true, true)],
    );
    prop_oneof![assigned, colon].prop_map(|(prefix, value)| Chunk::with_prefix(prefix, &value))
}

/// A comment of prose words, tagged with a unique `q<code>q`.
fn prose(number: usize) -> impl Strategy<Value = Bytes> {
    let words = vec(vec(select(PROSE), 1..=6), 0..=3).prop_map(move |words| {
        once(prose_tag(number)).chain(words).collect::<Vec<_>>().join(b" ".as_slice())
    });
    seq!(indent(), pick(&[b"#", b"# ", b"## "]), pick(&[b"", b"", b"NOTE: ", b"TODO: "]), words,)
}

/// Lines no rule recognises: all of them must vanish.
fn dropped() -> impl Strategy<Value = Chunk> {
    prop_oneof![
        // junk starting with a symbol
        seq!(pick(&[b"!", b"%", b"&", b"@@", b"*"]), payload_word()),
        // a bare key
        key_name(9999),
        // keys only python-dotenv or npm dotenv accept, with quotes
        seq!(pick(&[b"@@@=", b"1KEY=", b"1KEY: ", b"a b="]), quoted_value(false)),
        // npm dotenv reads a quoted value on a later line for `KEY=`
        seq!(
            key_name(7777),
            pick(&[b"=", b":"]),
            newline(),
            pick(&[b"", b"\n", b"\n  \n"]),
            indent(),
            quoted_value(false),
        ),
        // a bare private key block
        pem_value(false).prop_map(|pem| match pem.strip_prefix(b"\"") {
            Some(quoted) => quoted[..quoted.len() - 1].to_vec(),
            None => pem,
        }),
    ]
    .prop_map(Chunk::plain)
}

/// One segment of a line, ended by a lone CR, U+2028 or U+2029.
fn segment(number: usize) -> impl Strategy<Value = Bytes> {
    let text = prop_oneof![spaces(), prose(number), seq!(pick(&[b"!", b"@@"]), payload_word()),];
    seq!(text, pick(SEGMENT_BREAKS))
}

/// Segments, maybe ending in an assignment.
fn segmented_line(index: usize) -> impl Strategy<Value = Chunk> {
    let segments = (1..=3usize)
        .prop_flat_map(move |count| (0..count).map(|i| segment(index * 8 + i)).collect::<Vec<_>>())
        .prop_map(|segments| segments.concat());
    let assigned = |hash: &'static [u8]| {
        (seq!(lit(hash), key_name(index), lit(b"=")), unquoted_value(true, true))
            .prop_map(|(prefix, value)| (Some(prefix), value))
    };
    let tail = prop_oneof![
        assigned(b""),
        assigned(b"# "),
        prose(index * 8 + 7).prop_map(|text| (None, text)),
    ];
    (segments, tail).prop_map(|(segments, (prefix, rest))| Chunk {
        data: cat(&[&segments, prefix.as_deref().unwrap_or_default(), &rest]),
        prefix,
        safe: true,
    })
}

fn kept(index: usize) -> impl Strategy<Value = Chunk> {
    // unique, so that one kept line never matches another line's value
    let value = vec(select(KEPT_VALUE), 0..=8)
        .prop_map(move |value| cat(&[&value, format!("Z{index}").as_bytes()]));
    seq!(pick(DIRECTIVES), lit(b"\n"), key_name(index), lit(b"="), value)
        .prop_map(|text| Chunk::with_prefix(text, b""))
}

/// Constructs that may legitimately swallow later keys (fail closed).
fn risky() -> impl Strategy<Value = Chunk> {
    (key_name(8888), payload_word(), 0..7).prop_map(|(key, word, kind)| {
        let data = match kind {
            0 => cat(&[&key, b"=\"never closed ", &word]),
            // python-dotenv closes here; this rule does not
            1 => cat(&[&key, b"='", &word, b"\\\\'"]),
            2 => cat(&[&key, b"=", PEM_BEGIN, &word]),
            3 => cat(&[b"# ", &key, b"='open ", &word]),
            4 => cat(&[b"@@@=\"open ", &word]),
            // continues onto the next line
            5 => cat(&[&key, b"=", &word, b"\\"]),
            _ => cat(&[b"# mentions ", PEM_BEGIN]),
        };
        Chunk { data, prefix: None, safe: false }
    })
}

fn chunk(index: usize, allow_risky: bool) -> impl Strategy<Value = Chunk> {
    let mut kinds = vec![
        (1, spaces().prop_map(Chunk::plain).boxed()),
        (1, prose(index * 8).prop_map(Chunk::plain).boxed()),
        (2, assignment(index).boxed()),
        (1, commented_assignment(index).boxed()),
        (1, dropped().boxed()),
        (1, segmented_line(index).boxed()),
        (1, kept(index).boxed()),
    ];
    if allow_risky {
        kinds.push((1, risky().boxed()));
    }
    Union::new_weighted(kinds)
}

/// A .env document, the prefixes that must survive in its output (in order),
/// and whether no construct in it may swallow a later key.
#[derive(Clone, Debug)]
struct Doc {
    data: Bytes,
    prefixes: Vec<Bytes>,
    safe: bool,
}

fn env_document(allow_risky: bool) -> impl Strategy<Value = Doc> {
    (0..=8usize)
        .prop_flat_map(move |count| {
            let chunks: Vec<_> = (0..count).map(|i| chunk(i, allow_risky)).collect();
            (chunks, vec(newline(), count), any::<bool>(), prop::bool::weighted(0.1))
        })
        .prop_map(|(chunks, newlines, final_newline, bom)| {
            let mut data = Vec::new();
            for (i, (chunk, newline)) in chunks.iter().zip(&newlines).enumerate() {
                data.extend_from_slice(&chunk.data);
                if i + 1 < chunks.len() || final_newline {
                    data.extend_from_slice(newline);
                }
            }
            let data = tag_payload(&data);
            Doc {
                data: if bom { cat(&[BOM, &data]) } else { data },
                prefixes: chunks.iter().filter_map(|c| c.prefix.clone()).collect(),
                safe: chunks.iter().all(|c| c.safe),
            }
        })
}

// Fragments that exercise every rule; joined at random they make adversarial
// inputs that are far more likely to hit edge cases than uniform bytes.
#[rustfmt::skip]
const TOKENS: &[&[u8]] = &[
    b"A", b"KEY", b"k.e-y", b"1K", b"@@", b"export ", b"export", b"=", b":", b" ", b"\t",
    b"#", b"# ", b"'", b"\"", b"`", b"\\", b"\\\\", b"\n", b"\r", b"\r\n", b"\x00",
    b"\xe2\x80\xa8", b"\xe2\x80\xa9", b"\xc2\xa0", b"\x0c", b"\xef\xbb\xbf", b"\xff\xfe",
    b"-----BEGIN ", b"-----END ", b"-----BEGIN X-----\n", b"-----END X-----",
    b"# dotenv-stripout: keep\n", b"x", b"value", b"$", b"{", b"}", b"\xff",
];

fn any_input() -> impl Strategy<Value = Bytes> {
    prop_oneof![
        vec(any::<u8>(), 0..=300),
        vec(pick(TOKENS), 0..=60).prop_map(|tokens| tokens.concat()),
        env_document(true).prop_map(|doc| doc.data),
    ]
}

// Documents of keep chunks among lines with nothing sh or a dotenv parser
// could read as spanning lines.

fn plain_key() -> impl Strategy<Value = Bytes> {
    (
        select(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ".as_slice()),
        vec(select(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_".as_slice()), 0..=6),
    )
        .prop_map(|(first, rest)| cat(&[&[first], &rest]))
}

fn plain_value() -> impl Strategy<Value = Bytes> {
    vec(select(b"abcdefghijklmnopqrstuvwxyz0123456789./:@%+-".as_slice()), 0..=12)
}

/// A line, and whether it is a keep chunk.
fn keep_document_line(index: usize) -> impl Strategy<Value = (Bytes, bool)> {
    prop_oneof![
        seq!(pick(DIRECTIVES), lit(b"\n"), plain_key(), lit(format!("_{index}=")), plain_value())
            .prop_map(|line| (line, true)),
        seq!(plain_key(), lit(b"="), plain_value()).prop_map(|line| (line, false)),
        seq!(lit(b"# note "), plain_value()).prop_map(|line| (line, false)),
        lit(b"").prop_map(|line| (line, false)),
    ]
}

/// A document of keep chunks and plain lines, and its keep chunks.
fn keep_document() -> impl Strategy<Value = (Bytes, Vec<Bytes>)> {
    (1..=8usize)
        .prop_flat_map(|count| {
            let lines: Vec<_> = (0..count).map(keep_document_line).collect();
            (lines, pick(&[b"\n", b"\r\n"]), pick(&[b"", b"", BOM]))
        })
        .prop_map(|(lines, newline, bom)| {
            let with_newline = |line: &Bytes| {
                line.split(|&b| b == b'\n').collect::<Vec<_>>().join(newline.as_slice())
            };
            let mut data = bom;
            for (line, _) in &lines {
                data.extend(with_newline(line));
                data.extend_from_slice(&newline);
            }
            let kept = lines.iter().filter(|(_, kept)| *kept);
            (data, kept.map(|(line, _)| with_newline(line)).collect())
        })
}

/// A saved file of unique `KEY=value` lines; a template edited from it, with
/// keys reordered, removed and added; the template with the saved values put
/// back; and how many saved values have nowhere to go.
fn edited_template() -> impl Strategy<Value = (Bytes, Bytes, Bytes, usize, Vec<String>)> {
    (1..=8usize)
        .prop_flat_map(|count| {
            let pairs: Vec<_> = (0..count)
                .map(|i| (plain_key().prop_map(move |key| numbered(&key, i)), plain_value()))
                .collect();
            let order = Just((0..count).collect::<Vec<_>>()).prop_shuffle();
            (pairs, order, vec(any::<bool>(), count), 0..3usize, pick(&[b"\n", b"\r\n"]))
        })
        .prop_map(|(pairs, order, keep, added, newline)| {
            let line = |key: &[u8], value: &[u8]| cat(&[key, b"=", value, &newline]);
            let saved: Bytes = pairs.iter().flat_map(|(key, value)| line(key, value)).collect();
            let (mut template, mut expected, mut skipped) = (Vec::new(), Vec::new(), 0);
            let mut new_keys = Vec::new();
            for (n, &i) in order.iter().enumerate() {
                let (key, value) = &pairs[i];
                if keep[i] {
                    template.extend(line(key, b""));
                    expected.extend(line(key, value));
                } else if !value.is_empty() {
                    skipped += 1;
                }
                if n < added {
                    // Lowercase, so never one of the saved keys.
                    let new = format!("new_{n}");
                    template.extend(line(new.as_bytes(), b""));
                    expected.extend(line(new.as_bytes(), b""));
                    new_keys.push(new);
                }
            }
            (saved, template, expected, skipped, new_keys)
        })
}

// --- properties ------------------------------------------------------------------

fn assert_contract(data: &[u8]) {
    let result = strip(data);
    assert_eq!(result.output == data, result.findings.is_empty());
}

fn assert_idempotent(data: &[u8]) {
    let once = strip(data).output;
    assert_eq!(strip(&once).output, once, "input {}", data.escape_ascii());
}

/// Whether `chunks` occur in `output` in order; if not, which one is missing.
fn find_in_order<'a>(
    output: &[u8],
    chunks: impl IntoIterator<Item = &'a [u8]>,
) -> Result<(), String> {
    let mut position = 0;
    for chunk in chunks {
        let found = find(output, chunk, position)
            .ok_or_else(|| format!("{} not in {}", chunk.escape_ascii(), output.escape_ascii()))?;
        position = found + chunk.len();
    }
    Ok(())
}

/// The `KEY=` of a keep chunk's line.
fn keep_chunk_key(prefix: &[u8]) -> Option<Bytes> {
    find(prefix, b"dotenv-stripout", 0)?;
    let line = prefix.rsplit(|&b| b == b'\n').next()?;
    let key = line.split(|&b| b == b'=').next()?;
    Some(cat(&[key, b"="]))
}

#[test]
fn contract_holds_on_edge_cases() {
    for data in [&b""[..], b"\xff\xfe", b"\r", b"\""] {
        assert_contract(data);
    }
}

#[test]
fn idempotent_on_known_cases() {
    for data in [
        &b"# c\rjunk\n# dotenv-stripout: keep\nA=1\n"[..],
        b"# c\r@@@=\"x\ny\"\n# dotenv-stripout: keep\nA=1\n",
        b"# dotenv-stripout: keep\rjunk\nA=1\n",
    ] {
        assert_idempotent(data);
    }
}

proptest! {
    /// Output equals input exactly when there are no findings.
    #[test]
    fn never_panics_and_keeps_the_contract(data in any_input()) {
        assert_contract(&data);
    }

    #[test]
    fn idempotent(data in any_input()) {
        assert_idempotent(&data);
    }

    #[test]
    fn output_is_a_subsequence_of_the_input(data in any_input()) {
        prop_assert!(is_subsequence(&strip(&data).output, &data));
    }

    /// Every top-level assignment's prefix (live or commented) survives, in
    /// order. Documents without risky constructs never swallow a later key.
    ///
    /// A keep chunk (directive + `KEY=value`) survives whole or, when an
    /// earlier unquoted value holds a quote that sh reads as still open at the
    /// directive (so sh does not read the directive as a comment), as `KEY=`.
    /// keep_directive_keeps_its_line checks keep chunks on their own.
    #[test]
    fn keys_survive(doc in env_document(false)) {
        prop_assert!(doc.safe);
        let output = strip(&doc.data).output;
        let mut position = 0;
        for prefix in &doc.prefixes {
            let found = find(&output, prefix, position)
                .map(|at| at + prefix.len())
                .or_else(|| {
                    let key = keep_chunk_key(prefix)?;
                    find(&output, &key, position).map(|at| at + key.len())
                });
            let Some(end) = found else {
                return Err(TestCaseError::fail(format!(
                    "{} not in {}",
                    prefix.escape_ascii(),
                    output.escape_ascii()
                )));
            };
            position = end;
        }
    }

    /// With nothing that could span lines around it, every keep chunk
    /// survives verbatim.
    #[test]
    fn keep_directive_keeps_its_line((data, kept) in keep_document()) {
        let output = strip(&data).output;
        find_in_order(&output, kept.iter().map(Vec::as_slice)).map_err(TestCaseError::fail)?;
    }

    /// Values use an alphabet nothing else uses, so no byte of one may
    /// survive: multi-line quoted, continued, commented-out, PEM and
    /// CR-separated values, lines after a keep directive's line, and lines no
    /// rule recognises.
    ///
    /// Only safe documents: after an unterminated quote, every parser re-pairs
    /// the later quotes, so text meant as a value can really be a comment.
    #[test]
    fn no_value_byte_survives(doc in env_document(false)) {
        prop_assert!(doc.safe);
        let output = strip(&doc.data).output;
        prop_assert!(leaked_payload(&output).is_empty(), "{}", output.escape_ascii());
    }

    /// Checkout of the version that was staged gives the file back byte for byte.
    #[test]
    fn restore_gives_back_the_same_version(data in any_input()) {
        let restored = restore(&strip(&data).output, &data);
        prop_assert_eq!(restored.skipped, 0);
        prop_assert_eq!(restored.output, data);
    }

    /// Whatever the blob, git sees no change after a restore, so nothing
    /// restored can reach a commit or show as modified.
    #[test]
    fn restore_always_strips_back_to_the_blob(saved in any_input(), other in any_input()) {
        for source in [other.clone(), cat(&[&other, &saved]), cat(&[&saved, &other])] {
            let blob = strip(&source).output;
            let restored = restore(&blob, &saved);
            prop_assert_eq!(strip(&restored.output).output, blob);
        }
    }

    /// A merge conflict's markers stay, and the rest strips back as it was.
    #[test]
    fn restore_keeps_conflict_markers(saved in any_input(), other in any_input(), at in any::<usize>()) {
        let ours = strip(&other).output;
        let theirs = strip(&saved).output;
        let split = ours.split_inclusive(|&c| c == b'\n').count();
        let split = if split == 0 { 0 } else { at % split };
        let lines: Vec<&[u8]> = ours.split_inclusive(|&c| c == b'\n').collect();
        let head = lines[..split].concat();
        let tail = lines[split..].concat();
        let blob = [
            &head[..], b"<<<<<<< HEAD\n", &tail[..], b"\n=======\n", &theirs[..], b"\n>>>>>>> main\n",
        ].concat();
        let restored = restore(&blob, &saved);
        prop_assert_eq!(strip(&restored.output).output, strip(&blob).output);
        for marker in ["<<<<<<< HEAD\n", "\n=======\n", "\n>>>>>>> main\n"] {
            prop_assert!(restored.output.windows(marker.len()).any(|w| w == marker.as_bytes()));
        }
    }

    /// A blob committed without the filter is written as it is.
    #[test]
    fn restore_never_fills_an_unstripped_blob(saved in any_input(), blob in any_input()) {
        prop_assume!(strip(&blob).output != blob);
        prop_assume!(!blob.split(|&c| c == b'\n').any(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            line == b"=======" || [b"<<<<<<<", b">>>>>>>", b"|||||||"].iter().any(|m| line.starts_with(*m))
        }));
        prop_assert_eq!(restore(&blob, &saved).output, blob);
    }

    /// Reordered, removed and added keys: each value goes back to its own key.
    #[test]
    fn values_follow_their_keys((saved, template, expected, skipped, new_keys) in edited_template()) {
        let restored = restore(&template, &saved);
        prop_assert_eq!(restored.output.escape_ascii().to_string(), expected.escape_ascii().to_string());
        prop_assert_eq!(restored.skipped, skipped);
        prop_assert_eq!(restored.new_keys, new_keys);
    }
}
