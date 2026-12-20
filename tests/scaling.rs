//! strip() and restore() run in linear time: one call on four times the input
//! takes about as long as four calls on the input, not four times as long.
//!
//! The check is a ratio, not a budget, so it holds in debug builds and on slow
//! machines alike.

use std::time::{Duration, Instant};

use dotenv_stripout::restore::restore;
use dotenv_stripout::strip::strip;

/// An input built to hit a rule's worst case: `head + unit * k + tail`.
struct Adversarial {
    name: &'static str,
    head: &'static [u8],
    unit: &'static [u8],
    tail: &'static [u8],
}

const fn unit(name: &'static str, bytes: &'static [u8]) -> Adversarial {
    framed(name, b"", bytes, b"")
}

const fn framed(
    name: &'static str,
    head: &'static [u8],
    unit: &'static [u8],
    tail: &'static [u8],
) -> Adversarial {
    Adversarial { name, head, unit, tail }
}

impl Adversarial {
    /// About `size` bytes of it.
    fn build(&self, size: usize) -> Vec<u8> {
        let room = size.saturating_sub(self.head.len() + self.tail.len());
        let count = (room / self.unit.len()).max(1);
        [self.head, &self.unit.repeat(count), self.tail].concat()
    }
}

// Long runs, many tiny units, unterminated constructs, and nesting that a
// naive scanner would rescan.
const ADVERSARIAL: &[Adversarial] = &[
    unit("quotes", b"\""),
    framed("escaped_quotes", b"A=\"", b"\\\"", b""),
    unit("lone_crs", b"\r"),
    unit("line_separators", b"\xe2\x80\xa8"),
    unit("hashes", b"#"),
    unit("hash_lines", b"#\n"),
    framed("backslash_run", b"A=", b"\\", b"\n"),
    unit("continuations", b"A=x\\\n"),
    unit("even_backslash_lines", b"A=\\\\\n"),
    unit("begins", b"-----BEGIN "),
    unit("begin_lines", b"A=-----BEGIN X\n"),
    unit("pem_blocks", b"-----BEGIN X-----\n-----END X-----\n"),
    unit("separators_and_quotes", b"@=\"x\""),
    unit("line_start_quotes", b"'\n"),
    unit("alternating_quotes", b"'\"`"),
    unit("cr_quote_lines", b"A=\r\"\n"),
    framed("escaped_quote_walk", b"K=\"\\\"\n", b"'x'\n", b"\"\n"),
    framed("long_key", b"", b"A", b"=1\n"),
    framed("long_commented_key", b"# ", b"A", b""),
    framed("spaces_after_separator", b"A=", b" ", b"x"),
    framed("nbsp_after_separator", b"A=", b"\xc2\xa0", b""),
    unit("equals", b"="),
    unit("equals_spaces", b"= "),
    framed("colon_equals", b"A:", b"B", b"="),
    unit("export_run", b"export "),
    unit("keep_directives", b"# dotenv-stripout: keep\n"),
    unit("assignments", b"KEY=value\n"),
    unit("segments", b"# c\rA=1\n"),
    unit("dropped_lines", b"junk\n"),
    // quotes that some parser does not see, whose lines are walked
    unit("nested_rule8_quotes", b"@=\"\n@='\n@=`\n"),
    unit("commented_quotes", b"# A='x\n@=\"y\n# B=`z\n"),
    unit("colon_quotes", b"A: \"x\nB='y\nC: `z\n"),
    unit("escaped_alternative_close", b"K='a\\'\n@=\"b\n'\n"),
    unit("line_start_quotes_after_keys", b"A=\n\"x\nB:\n'y\n"),
    // 2-byte dropped units: one finding each
    unit("cr_quote_units", b"\r\""),
    unit("quote_lines", b"\"\n"),
    unit("backtick_lines", b"`\n"),
    unit("junk_segments", b"x\r"),
    unit("bare_key_lines", b"A\n"),
    unit("separator_lines", b"=\n"),
    framed("quote_lines_after_key", b"K=\n", b"\"\n", b""),
    // comments that need the sh reader
    unit("mid_word_quote_comments", b"A=x'\n# c\n"),
    unit("dquote_comments", b"A=\"x\"\n# c\n"),
    unit("backtick_comments", b"A=`x`\n# c\n"),
    unit("ansi_c_comments", b"A=$'x'\n# c\n"),
    unit("expansion_comments", b"A=\"${X}$(d)\"\n# c\n"),
    unit("cr_comments_with_specials", b"\r# c;\n"),
    unit("quote_and_prose_lines", b"'\n#\n"),
    unit("continued_comments", b"\\\n#\n"),
    framed("colon_unicode_spaces", b"A:", b"\x1c", b""),
    framed("colon_space_then_unicode_spaces", b"A: ", b"\xc2\xa0", b""),
    unit("plain_brace_comments", b"A=${X}\n# c\n"),
    unit("escaped_space_comments", b"A=\\ #\n# c\n"),
    framed("doubled_comment_markers", b"", b"# ", b"K=v\n"),
    unit("doubled_marker_lines", b"# # K=v\n"),
    unit("comment_backslash_lines", b"A=x # c\\\n"),
    unit("dquote_dollar_comments", b"A=\"$\"\n# c\n"),
    // each keep directive reads the line alone with a fresh sh reader
    unit("kept_assignments", b"# dotenv-stripout: keep\nA=1\n\n"),
];

const SMALL: usize = 8 << 10;
const GROWTH: usize = 4;
/// Linear time gives a ratio near 1, quadratic near `GROWTH`.
const MAX_RATIO: f64 = 2.5;
const MIN_RUNS: usize = 3;
const MAX_RUNS: usize = 10;

/// Runs one call on an input of about the size it was made for.
type Call = Box<dyn Fn()>;

fn time(call: &Call, calls: usize) -> Duration {
    let start = Instant::now();
    for _ in 0..calls {
        call();
    }
    start.elapsed()
}

/// Whether one call on `GROWTH * SMALL` bytes takes well under the time of
/// `GROWTH` calls on `SMALL` bytes, comparing the fastest of several runs of
/// each.
///
/// Linear time makes the two take about as long, so preemption on a busy
/// machine slows both alike. A stall can spoil a few runs, so it runs again
/// before failing; a quadratic blowup fails every run.
fn scales_linearly(name: &str, make: impl Fn(usize) -> Call) -> Result<(), String> {
    let (small, large) = (make(SMALL), make(GROWTH * SMALL));
    let mut best = (Duration::MAX, Duration::MAX);
    for run in 1..=MAX_RUNS {
        best.0 = best.0.min(time(&small, GROWTH));
        best.1 = best.1.min(time(&large, 1));
        if run >= MIN_RUNS && best.1 < best.0.mul_f64(MAX_RATIO) {
            return Ok(());
        }
    }
    Err(format!("{name}: {:?} for {GROWTH} small calls, {:?} for one large", best.0, best.1))
}

fn strip_call(input: &'static Adversarial) -> impl Fn(usize) -> Call {
    move |size| {
        let data = input.build(size);
        Box::new(move || {
            std::hint::black_box(strip(std::hint::black_box(&data)));
        })
    }
}

/// Inputs built to hit restore's worst cases: the saved file repeats
/// `saved`, and the blob (already stripped) repeats `blob`.
const RESTORE: &[(&str, &[u8], &[u8])] = &[
    ("duplicate_keys", b"A=1\n", b"A=\n"),
    ("moved_keys", b"A=1\nB=2\n", b"B=\nA=\n"),
    ("missing_keys", b"A=1\n", b"B=\n"),
    ("repeated_anchors", b"A=1\njunk\n", b"A=\n"),
    ("mid_line_anchors", b"# c\rjunk=\"\n", b"# c\n"),
    ("unclosed_quotes", b"A=\"x\n", b"A=\nB=\n"),
    (
        "conflict_markers",
        b"A=1\n#\xe2\x80\xa8 x\n",
        b"<<<<<<< a\nA=\n=======\n#\xe2\x80\xa8\n>>>>>>> b\n",
    ),
];

fn restore_call(saved: &'static [u8], blob: &'static [u8]) -> impl Fn(usize) -> Call {
    move |size| {
        // A leading key keeps the blob from matching the saved file exactly.
        let saved = saved.repeat((size / saved.len()).max(1));
        let blob = [b"NEW=\n".as_slice(), &blob.repeat((size / blob.len()).max(1))].concat();
        Box::new(move || {
            std::hint::black_box(restore(std::hint::black_box(&blob), &saved));
        })
    }
}

// One test, run serially, so the inputs do not compete for the CPU.
#[test]
fn every_adversarial_input_scales_linearly() {
    let strips = ADVERSARIAL.iter().map(|input| scales_linearly(input.name, strip_call(input)));
    let restores =
        RESTORE.iter().map(|&(name, saved, blob)| scales_linearly(name, restore_call(saved, blob)));
    let failures: Vec<String> = strips.chain(restores).filter_map(Result::err).collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
