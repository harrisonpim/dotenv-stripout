//! The stripping corpus, the tricky inputs, the golden snapshot, and the
//! contract every result keeps.
//!
//! Each tests/corpus/<name>.env must strip to exactly <name>.expected. To add
//! a case, write both files by hand, never by running strip(). If it raises
//! notices or pins down findings, add it to NOTICES or FINDINGS below.
//! tests/corpus/.gitattributes turns off filters and line-ending conversion
//! there, so the files stay byte-exact.
//!
//! Names: audit_* come from the 0.1.3 audit, r1_*/r2_* from the red-team
//! rounds, review_* from the review of realistic files.

use std::collections::HashSet;
use std::path::Path;

use dotenv_stripout::strip::{strip, Code, Notice, StripResult};

type Findings = &'static [(usize, &'static str, Option<&'static str>)];

// Notice codes each case must produce, in order. Cases not listed produce none.
const NOTICES: &[(&str, &[&str])] = &[
    ("audit_c3_multiline_values", &["dropped_line", "continuation"]),
    ("audit_h10_source_file", &["dropped_line"]),
    ("audit_h2_colon_and_bare_lines", &["dropped_line"]),
    ("bom_then_junk", &["dropped_line"]),
    ("continuation_after_quote", &["continuation"]),
    ("continuation_line_opens_quote", &["continuation"]),
    ("continuation_multi", &["continuation"]),
    ("continuation_swallows_comment", &["continuation"]),
    ("export_variants", &["dropped_line"]),
    ("keep_lone_cr_in_kept_line", &["keep_multiline"]),
    ("keep_multiline", &["keep_multiline", "keep_multiline", "continuation"]),
    ("keep_unused", &["keep_unused", "keep_unused", "keep_unused"]),
    ("lone_cr_junk_segments", &["dropped_line", "dropped_line"]),
    ("lone_quote_line", &["dropped_line"]),
    ("line_separator_after_dropped_key", &["dropped_line"]),
    ("lone_cr_after_dropped_key", &["dropped_line"]),
    ("colon_quote_invisible_to_python_dotenv", &["dropped_line"]),
    ("dropped_key_quote_invisible_to_npm_dotenv", &["dropped_line"]),
    ("npm_dotenv_unclosed_next_line_quote", &["dropped_line"]),
    ("npm_dotenv_value_on_next_line", &["dropped_line", "dropped_line"]),
    ("nul_bytes", &["dropped_line"]),
    ("pem_bare_block", &["private_key_block"]),
    ("pem_commented_multiline", &["private_key_block"]),
    ("pem_mention_in_comment", &["private_key_block", "pem_unterminated"]),
    ("pem_unterminated", &["pem_unterminated"]),
    ("ported_strip_line_cases", &["dropped_line"]),
    ("quoted_key_spanning_lines", &["dropped_line"]),
    ("table_backslash_continuation", &["continuation"]),
    ("table_bare_key", &["dropped_line"]),
    ("table_junk_line", &["dropped_line"]),
    ("table_unterminated_quote", &["unterminated_quote"]),
    ("unterminated_at_eof", &["unterminated_quote"]),
    ("unterminated_in_dropped_line", &["dropped_line", "unterminated_quote"]),
    // consecutive dropped units make one finding and one notice
    ("unusual_keys", &["dropped_line", "dropped_line"]),
    ("utf16_be", &["utf16", "dropped_line"]),
    ("utf16_le", &["utf16", "dropped_line"]),
    // hardening round 1
    ("r1_assignment_after_line_separator", &["dropped_line"]),
    ("r1_bom_comment_continues", &["not_a_comment"]),
    ("r1_bom_comment_opens_quote", &["not_a_comment"]),
    ("r1_bom_comment_with_command", &["not_a_comment"]),
    ("r1_bom_dropped_line_keeps_terminator", &["dropped_line"]),
    ("r1_docker_comment_after_dropped_segment", &["dropped_line"]),
    ("r1_dropped_line_every_separator_quote", &["dropped_line"]),
    ("r1_escaped_quote_in_dropped_span", &["dropped_line"]),
    ("r1_export_quoted_key", &["dropped_line"]),
    ("r1_export_quoted_key_spanning", &["dropped_line", "unterminated_quote"]),
    ("r1_keep_unused_before_pem", &["keep_unused", "private_key_block", "pem_unterminated"]),
    (
        "r1_keep_unused_in_order",
        &["keep_unused", "dropped_line", "keep_unused", "unterminated_quote"],
    ),
    ("r1_npm_next_line_escaped_close", &["dropped_line"]),
    ("r1_pem_begin_in_key", &["dropped_line"]),
    ("r1_npm_next_line_escaped_close_colon", &["dropped_line"]),
    ("r1_quoted_key_after_continuation", &["continuation"]),
    ("r1_quoted_key_escaped_close", &["dropped_line"]),
    ("r1_quoted_key_escaped_close_multiline", &["dropped_line"]),
    ("r1_second_assignment_after_keep", &["keep_multiline"]),
    ("r1_segment_break_before_comment", &["not_a_comment"; 4]),
    ("r1_sh_continuation_then_quote", &["continuation", "not_a_comment"]),
    ("r1_sh_continued_rule8_lines", &["dropped_line"]),
    ("r1_sh_keep_inside_quote", &["not_a_comment"; 2]),
    ("r1_sh_mid_word_quotes", &["not_a_comment"; 4]),
    ("r1_sh_nested_expansion_quote", &["not_a_comment"; 2]),
    ("r1_sh_nul_bytes", &["not_a_comment"; 2]),
    ("r1_sh_second_assignment", &["not_a_comment"; 4]),
    ("r1_sh_simple_expansions", &["not_a_comment"]),
    // hardening round 2 (the narrowed sh reader)
    ("r2_docker_control_byte_before_comment", &["dropped_line"]),
    ("r2_keep_after_unterminated_sh_quote", &["keep_multiline"]),
    ("r2_line_start_quote_after_non_ascii_value", &["dropped_line"]),
    ("r2_sh_command_substitution_gives_up", &["not_a_comment"; 2]),
    ("r2_sh_dollar_split_by_continuation", &["continuation", "not_a_comment"]),
    ("r2_sh_dquote_dollar_split_by_continuation", &["not_a_comment"]),
    ("r2_sh_escaped_space_before_hash", &["not_a_comment"]),
    ("r2_sh_heredoc_split_by_continuation", &["dropped_line"]),
    // independent review fixes
    ("review_backslash_in_inline_comment", &["continuation"]),
];

// Exact findings (line, kind, key) for cases that pin down kinds and lines.
const FINDINGS: &[(&str, Findings)] = &[
    ("table_simple", &[(1, "value", Some("A"))]),
    ("table_commented_assignment", &[(1, "commented_value", Some("A"))]),
    ("table_bare_key", &[(1, "dropped_line", None)]),
    ("whitespace_only_values", &[(1, "whitespace", Some("A")), (2, "whitespace", Some("B"))]),
    ("commented_empty_and_whitespace", &[(2, "whitespace", Some("B"))]),
    (
        "pem_commented_multiline",
        &[
            (1, "private_key_block", Some("PRIVATE_KEY")),
            (4, "private_key_block", None),
            (7, "private_key_block", Some("OLD_KEY")),
            (10, "value", Some("NEXT")),
        ],
    ),
    ("pem_bare_block", &[(1, "private_key_block", None), (5, "value", Some("NEXT"))]),
    (
        "audit_c3_multiline_values",
        &[
            (1, "private_key_block", Some("PRIVATE_KEY")),
            (5, "value", Some("GOOGLE_CREDENTIALS")),
            (6, "value", Some("type")),
            (7, "value", Some("private_key_id")),
            (8, "value", Some("client_email")),
            (9, "dropped_line", None),
            (10, "value", Some("SINGLE")),
            (12, "value", Some("CONT")),
        ],
    ),
    (
        "lone_cr_junk_segments",
        &[
            (1, "dropped_line", None),
            (1, "value", Some("A")),
            (2, "dropped_line", None),
            (3, "value", Some("B")),
        ],
    ),
    ("keep_directive", &[(3, "value", Some("SECRET")), (10, "value", Some("OTHER"))]),
    ("keep_at_eof_line", &[]),
    ("ported_test_data_env", &[]),
    ("empty_file", &[]),
    ("utf16_le", &[(1, "dropped_line", None)]),
    // a `-----BEGIN ` in a key does not start a block
    (
        "r1_pem_begin_in_key",
        &[
            (1, "value", Some("KEY-----BEGIN")),
            (3, "dropped_line", None),
            (4, "value", Some("N")),
            (5, "commented_value", Some("K-----BEGIN")),
            (8, "value", Some("M")),
        ],
    ),
    (
        "r1_export_quoted_key",
        &[(1, "dropped_line", None), (9, "value", Some("A")), (11, "value", Some("N"))],
    ),
    (
        "r1_sh_second_assignment",
        &[
            (1, "value", Some("A")),
            (2, "dropped_line", None),
            (4, "value", Some("KEY")),
            (5, "dropped_line", None),
            (6, "value", Some("X")),
            (7, "dropped_line", None),
            (8, "value", Some("A")),
            (9, "dropped_line", None),
            (11, "value", Some("N")),
        ],
    ),
    (
        "r1_docker_comment_after_dropped_segment",
        &[(1, "dropped_line", None), (4, "value", Some("N"))],
    ),
];

const CODES: [Code; 9] = [
    Code::Utf16,
    Code::DroppedLine,
    Code::NotAComment,
    Code::PrivateKeyBlock,
    Code::UnterminatedQuote,
    Code::PemUnterminated,
    Code::Continuation,
    Code::KeepMultiline,
    Code::KeepUnused,
];

struct CorpusCase {
    name: String,
    data: Vec<u8>,
    expected: Vec<u8>,
}

fn corpus() -> Vec<CorpusCase> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let mut cases = Vec::new();
    for entry in std::fs::read_dir(dir).expect("tests/corpus") {
        let path = entry.expect("corpus entry").path();
        if path.extension().is_some_and(|ext| ext == "env") {
            let name = path.file_stem().expect("name").to_string_lossy().into_owned();
            let expected = std::fs::read(path.with_extension("expected")).expect(".expected");
            cases.push(CorpusCase { name, data: std::fs::read(&path).expect(".env"), expected });
        }
    }
    cases.sort_by(|a, b| a.name.cmp(&b.name));
    cases
}

fn corpus_case(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus").join(name);
    std::fs::read(path.with_extension("env")).expect(name)
}

fn is_subsequence(needle: &[u8], haystack: &[u8]) -> bool {
    let mut rest = haystack.iter();
    needle.iter().all(|byte| rest.any(|c| c == byte))
}

/// `[A-Za-z_][A-Za-z0-9_.-]*`, the shape of every key.
fn is_key(text: &str) -> bool {
    let mut bytes = text.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// Every key-shaped word in `data`, as a regex scan for `is_key` would find them.
fn key_words(data: &[u8]) -> HashSet<String> {
    let mut words = HashSet::new();
    let mut i = 0;
    while i < data.len() {
        if data[i].is_ascii_alphabetic() || data[i] == b'_' {
            let start = i;
            i += 1;
            while i < data.len() && (data[i].is_ascii_alphanumeric() || b"_.-".contains(&data[i])) {
                i += 1;
            }
            words.insert(String::from_utf8_lossy(&data[start..i]).into_owned());
        } else {
            i += 1;
        }
    }
    words
}

fn is_sorted(lines: &[usize]) -> bool {
    lines.windows(2).all(|pair| pair[0] <= pair[1])
}

// --- the corpus ------------------------------------------------------------------

#[test]
fn corpus_is_complete() {
    let names: HashSet<String> = corpus().into_iter().map(|case| case.name).collect();
    assert!(names.len() >= 130);
    for name in NOTICES.iter().map(|n| n.0).chain(FINDINGS.iter().map(|f| f.0)) {
        assert!(names.contains(name), "{name} is not in tests/corpus");
    }
}

#[test]
fn corpus_output() {
    for case in corpus() {
        assert_eq!(strip(&case.data).output, case.expected, "{}", case.name);
    }
}

#[test]
fn corpus_notices() {
    for case in corpus() {
        let codes: Vec<_> = strip(&case.data).notices.iter().map(|n| n.code.name()).collect();
        let expected = NOTICES.iter().find(|n| n.0 == case.name).map_or(&[][..], |n| n.1);
        assert_eq!(codes, expected, "{}", case.name);
    }
}

#[test]
fn corpus_findings() {
    for (name, expected) in FINDINGS {
        let result = strip(&corpus_case(name));
        let findings: Vec<_> =
            result.findings.iter().map(|f| (f.line, f.kind.name(), f.key.as_deref())).collect();
        assert_eq!(findings, *expected, "{name}");
    }
}

/// Invariants that hold for every corpus file.
#[test]
fn corpus_contract() {
    for CorpusCase { name, data, .. } in corpus() {
        let result = strip(&data);
        assert_eq!(result.output == data, result.findings.is_empty(), "{name}");
        assert!(is_subsequence(&result.output, &data), "{name}");
        assert_eq!(strip(&result.output).output, result.output, "{name}");
        let lines = data.iter().filter(|&&b| b == b'\n').count() + 1;
        for finding in &result.findings {
            assert!((1..=lines).contains(&finding.line), "{name}: {finding:?}");
            assert!(finding.key.as_deref().map_or(true, is_key), "{name}: {finding:?}");
        }
        for notice in &result.notices {
            assert!((1..=lines).contains(&notice.line), "{name}: {notice:?}");
        }
        let finding_lines: Vec<_> = result.findings.iter().map(|f| f.line).collect();
        let notice_lines: Vec<_> = result.notices.iter().map(|n| n.line).collect();
        assert!(is_sorted(&finding_lines), "{name}: findings out of order");
        assert!(is_sorted(&notice_lines), "{name}: notices out of order");
    }
}

/// A message is a fixed text, optionally prefixed by `KEY: `.
#[test]
fn notice_messages_hold_no_input_bytes() {
    let fixed: HashSet<&str> = CODES.iter().map(|code| code.message()).collect();
    for CorpusCase { name, data, .. } in corpus() {
        let result = strip(&data);
        let mut keys = key_words(&data);
        keys.extend(result.findings.iter().filter_map(|f| f.key.clone()));
        for Notice { message, .. } in &result.notices {
            if !fixed.contains(message.as_str()) {
                let (key, rest) = message.split_once(": ").unwrap_or(("", message));
                assert!(fixed.contains(rest) && keys.contains(key), "{name}: {message}");
            }
            assert!(message.is_ascii(), "{name}: {message}");
        }
    }
}

// --- notices ---------------------------------------------------------------------

#[test]
fn utf16_message() {
    let utf16 = b"\xff\xfeA\x00=\x001\x00\n\x00";
    let notices = strip(utf16).notices;
    let notice = notices.iter().find(|n| n.code == Code::Utf16).expect("a utf16 notice");
    assert_eq!(notice.message, "file looks like UTF-16; save it as UTF-8");
}

#[test]
fn notice_names_the_key() {
    let message = "API_TOKEN: quote is never closed; removed everything to the end of the file";
    assert_eq!(
        strip(b"API_TOKEN=\"never closed\nB=2\n").notices,
        [Notice { line: 1, code: Code::UnterminatedQuote, message: message.into() }]
    );
}

#[test]
fn notice_never_contains_the_value() {
    let secret = "sk_live_0123456789abcdef";
    let inputs = [
        format!("A={secret}\\\nmore\n"),
        format!("A=\"{secret}\n"),
        format!("A=-----BEGIN {secret}\n"),
        format!("{secret}\n"),
        format!("# dotenv-stripout: keep\nA='{secret}\nb'\n"),
        format!("# dotenv-stripout: keep\n{secret}\n"),
    ];
    for data in inputs {
        let notices = strip(data.as_bytes()).notices;
        assert!(!notices.is_empty(), "{data:?}");
        for notice in notices {
            assert!(!notice.message.contains("sk_live"), "{data:?}: {}", notice.message);
        }
    }
}

// --- tricky inputs ---------------------------------------------------------------

// Short inputs whose output is easy to get wrong: (input, output, why).
#[rustfmt::skip]
const TRICKY: &[(&[u8], &[u8], &str)] = &[
    (b"A=1\n", b"A=\n", "plain assignment"),
    (b"  A = 1 \n", b"  A =\n", "indent and spaces before the separator are kept; the value and trailing spaces go"),
    (b"A=1\r\nB=2\r\n", b"A=\r\nB=\r\n", "CRLF is kept"),
    (b"A=1", b"A=", "no newline is added"),
    (b"A=1\n\n# c\n", b"A=\n\n# c\n", "blank lines and prose comments are kept"),
    (b"A=x # note\n", b"A=\n", "an inline comment is part of the value"),
    (b"A: secret\n", b"A:\n", "KEY: value (Ruby dotenv, godotenv, compose)"),
    (b"URL:http://h=1\n", b"URL:\n", "the first separator wins"),
    (b"K=\"l1\nl2=x\nl3\"\nB=2\n", b"K=\nB=\n", "a quoted value spans lines"),
    (b"K='it\\'s\nC=c'\nD=4\n", b"K=\nD=\n", "\\' does not close the quote"),
    (b"K=\"open\nB=2\n", b"K=\n", "unclosed quote: removed to EOF, notice unterminated_quote"),
    (b"A=abc\\\nhunter2\n", b"A=\n", "sh continuation, notice continuation"),
    (b"A=don't\nB=2\nC=it's\nD=4\n", b"A=\nB=\nC=\nD=\n", "mid-word quotes do not extend a value; lines inside sh's quote keep their keys"),
    (b"NAME=Harrison's\n# secret'\nN=1\n", b"NAME=\nN=\n", "sh reads line 2 inside a quote, so it is no comment: notice not_a_comment"),
    (b"NAME=Joe's\n# c\n", b"NAME=\n# c\n", "a quote that never closes is a syntax error: sh runs nothing after it"),
    (b"A=x # it's\n# c\n", b"A=\n# c\n", "after  # sh reads a comment, so the apostrophe opens nothing"),
    (b"K='a\\'b'\nB=s'\nC=3\n", b"K=\nB=\nC=\n", "sh would re-open the quote on line 2; dotenv parsers do not"),
    (b"KEY=\\\n\"line1\n# secret\n\"\nN=1\n", b"KEY=\nN=\n", "sh continues line 1 into line 2, where a quote opens"),
    (b"KEY=\"${X:-\"}\n# s\n\"}\"\nN=1\n# c\n", b"KEY=\nN=\n", "sh nests quotes in ${...}; not followed, so every later comment goes"),
    (b"# A=old\n", b"# A=\n", "commented-out value"),
    (b"KEY\n", b"", "a bare key is dropped"),
    (b"\xef\xbb\xbfA=1\n", b"\xef\xbb\xbfA=\n", "a UTF-8 BOM is copied"),
    (b"\xef\xbb\xbf# Settings\nN=1\n", b"\xef\xbb\xbf# Settings\nN=\n", "sh reads <BOM># as a command, which here can do nothing"),
    (b"\xef\xbb\xbf# x;B=s\nN=1\n", b"\xef\xbb\xbf\nN=\n", "but ; would run B=s: notice not_a_comment"),
    (b"A=\xff\xfe\n", b"A=\n", "bytes are never decoded"),
    (b"junk line\n", b"", "unrecognised lines are dropped"),
    (b"A=1\rB=2\n", b"A=\n", "a lone CR inside a value: the value runs to the LF"),
    (b"# note\rSECRET=x\n", b"# note\rSECRET=\n", "a lone CR inside a comment starts a new segment"),
    (b"# note\xe2\x80\xa8KEY=secret\n", b"# note\xe2\x80\xa8KEY=\n", "so does U+2028 (npm dotenv)"),
    (b"x\r#y!=secret\nN=1\n", b"N=\n", "docker reads x\\r#y! as a key: the # does not start the line"),
    (b"KEY=-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjE=\nAAAA\n-----END OPENSSH PRIVATE KEY-----\nNEXT=1\n", b"KEY=\nNEXT=\n", "a PEM value runs through its -----END  line"),
    (b"-----BEGIN CERTIFICATE-----\nMIIB\nabcd=\n-----END CERTIFICATE-----\nNEXT=1\n", b"NEXT=\n", "a bare private key block is dropped"),
    (b"KEY-----BEGIN =x\n-----END X\nN=1\n", b"KEY-----BEGIN =\nN=\n", "a -----BEGIN  in a key starts no block"),
    (b"KEY=\n\"abc\n# secret\"\nB=1\nC:\n  'x\n# s'\nD=1\n", b"KEY=\nB=\nC:\nD=\n", "npm dotenv reads a quoted value on a later line for an empty KEY="),
    (b"KEY=\n\"abc\n# secret\\\"\nN=1\n", b"KEY=\nN=\n", "npm dotenv's regex backtracks to an escaped closing quote"),
    (b"B:\nKEY=\"x\nI=\"\n# s\n\"\nN=1\n", b"B:\nKEY=\nN=\n", "npm dotenv reads line 2 as B's value, so it never sees KEY's quote"),
    (b"A=x\rB=\"multi\n# secret\"\nC=3\n", b"A=\nC=\n", "after a lone CR, B=\"... opens a value for python-dotenv and npm dotenv"),
    (b"A=x\r'E'=\"l1\n# s\n\"\nC=1\n", b"A=\nC=\n", "after a lone CR, python-dotenv reads the quoted key 'E', then a value"),
    (b"A=\"x\" B=\"l1\n# s\n\"\nC=1\n", b"A=\nC=\n", "godotenv and sh start another assignment after a closing quote"),
    (b"A=abc\\\nB=\"multi\n# secret\"\nC=3\n", b"A=\nC=\n", "a continued line is still a line for dotenv parsers"),
    (b"K='abc\\\\'\nB=\"multi\n'\n# secret\"\nC=1\n", b"K=\nC=\n", "python-dotenv closes at \\\\'; the rest of its reading is covered too"),
    (b"KEY: \"abc\nB=\"multi\n# secret\"\n\"\nC=1\n", b"KEY:\nC=\n", "python-dotenv sees no quote after :, so line 2 opens B's value"),
    (b"A: \xc2\xa0=\"s\n# t\"\nN=1\n", b"A:\nN=\n", "python-dotenv reads key A:, Unicode whitespace, = and a quote"),
    (b"# OLD='open\n@@@='\n# secret'\nB=1\n", b"# OLD=\nB=\n", "a quote in a comment does not hide line 2 from parsers"),
    (b"export '\n# x'=secret\nN=1\n", b"N=\n", "python-dotenv reads a quoted key after export, over two lines"),
    (b"'K\n# x\\'=secret\nN=1\n", b"N=\n", "python-dotenv's quoted key ignores the backslash and closes there"),
    (b"# dotenv-stripout: keep\nURL=https://x.org\nTOKEN=abc\n", b"# dotenv-stripout: keep\nURL=https://x.org\nTOKEN=\n", "# dotenv-stripout: keep keeps the next line as it is"),
    (b"# dotenv-stripout: keep\nCERT=\"line1\nline2\"\nA=1\n# dotenv-stripout: keep\nB=abc\\\ndef\n", b"# dotenv-stripout: keep\nCERT=\nA=\n# dotenv-stripout: keep\nB=\n", "but not a multi-line value (notice keep_multiline)"),
    (b"# dotenv-stripout: keep\nURL=\"a\" B=\"s\n# t\"\n", b"# dotenv-stripout: keep\nURL=\n", "nor a line whose second assignment spans lines"),
    (b"#A=1\n## B = 2\n# export C=3\n# D_E: 4\n# Note: 5\n", b"#A=\n## B =\n# export C=\n# D_E:\n# Note: 5\n", "commented-out forms; # Note: and # TODO: stay prose"),
    (b"# K=\"-----BEGIN X-----\n# MIIE\n# -----END X-----\"\nN=1\n", b"# K=\nN=\n", "a commented-out private key"),
    (b"1KEY=\"a\n# b\"\n@@@='c\n# d'\nN=1\n", b"N=\n", "keys only some parsers accept: their quoted values are consumed"),
    (b"\xff\xfeA\x00=\x001\x00\n\x00", b"", "UTF-16: notice utf16, lines dropped"),
    (b"# paste it with the -----BEGIN line\nA=1\nB=2\n", b"", "fail closed: a -----BEGIN  with no -----END  removes the rest"),
];

#[test]
fn tricky_inputs() {
    for (data, expected, why) in TRICKY {
        let output = strip(data).output;
        assert_eq!(output, *expected, "{why}: got {:?}", String::from_utf8_lossy(&output));
    }
}

#[test]
fn output_equals_input_iff_no_findings() {
    for data in [&b""[..], b"A=\n", b"# c\n", b"\n\n", b"A=1\n", b" \n", b"x\n"] {
        let result = strip(data);
        assert_eq!(result.output == data, result.findings.is_empty(), "{data:?}");
    }
}

// --- the golden snapshot ---------------------------------------------------------

/// tests/golden/generated.txt holds the 0.9 Python stripper's results on about
/// a thousand generated inputs; this stripper must reproduce each exactly.
#[test]
fn golden_snapshot() {
    let text = include_str!("golden/generated.txt");
    let body = text.lines().filter(|line| !line.starts_with('#'));
    let mut cases = 0;
    for block in body.collect::<Vec<_>>().split(|line| line.is_empty()) {
        let [case, input, expected @ ..] = block else { continue };
        let input = unhex(input.strip_prefix("input").expect("an input line"));
        assert_eq!(
            record(&strip(&input)),
            expected,
            "{case}, input {:?}",
            String::from_utf8_lossy(&input)
        );
        cases += 1;
    }
    assert!(cases >= 1000, "only {cases} golden cases");
}

/// A result as generated.txt records it.
fn record(result: &StripResult) -> Vec<String> {
    let mut lines = vec![format!("output {}", hex(&result.output)).trim_end().to_string()];
    for finding in &result.findings {
        let key = finding.key.as_deref().unwrap_or("-");
        lines.push(format!("finding {} {} {key}", finding.line, finding.kind.name()));
    }
    for notice in &result.notices {
        lines.push(format!("notice {} {} {}", notice.line, notice.code.name(), notice.message));
    }
    lines
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    let text = text.trim().as_bytes();
    let digit = |c: u8| (c as char).to_digit(16).expect("a hex digit") as u8;
    text.chunks(2).map(|pair| digit(pair[0]) << 4 | digit(pair[1])).collect()
}
