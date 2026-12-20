//! Put someone's own values back into a stripped `.env` file.
//!
//! ```
//! use dotenv_stripout::restore::restore;
//!
//! // Bob saved `API_KEY=bob`; the committed file has since gained a key.
//! let restored = restore(b"API_KEY=\nNEW_VAR=\n", b"API_KEY=bob\n");
//! assert_eq!(restored.output, b"API_KEY=bob\nNEW_VAR=\n");
//! assert_eq!(restored.skipped, 0);
//! ```

use std::borrow::Cow;
use std::collections::HashMap;

use crate::strip::{trace, Slot, Traced};

/// The file to write, and how many saved values could not be put back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    pub output: Vec<u8>,
    pub skipped: usize,
}

/// How many bytes a failed merge may strip while retrying one value at a
/// time, and how many the search for anchors may compare: enough for any
/// real file, and it keeps a hostile one linear.
const BUDGET: usize = 16 << 20;

/// Fill the values in `blob`, a stripped file, from `saved`, the same file as
/// it was last staged. Never fails, and the output always strips to what
/// `blob` strips to: git sees no change, and nothing new can reach a commit.
///
/// Values go back only into a fully stripped blob, and only into an empty
/// assignment with the same key, so a committed file cannot steer them. The
/// conflict markers of a merge are the one thing a blob may hold besides:
/// they go back where they were.
pub fn restore(blob: &[u8], saved: &[u8]) -> Restored {
    let traced = trace(saved);
    if traced.result.output == blob {
        return Restored { output: saved.to_vec(), skipped: 0 };
    }
    let total = traced.cuts.len();
    let (body, markers) = set_aside_conflict_markers(blob);
    let target = trace(&body);
    if total == 0 || target.result.output != *body {
        return Restored { output: blob.to_vec(), skipped: total };
    }
    let inserts = placements(&body, saved, &traced, &target.slots);
    let want = if markers.is_empty() {
        Cow::Borrowed(blob)
    } else {
        Cow::Owned(trace(blob).result.output)
    };
    let kept = verified(&Spliced { body: &body, markers: &markers, want: &want }, inserts);
    let skipped = total - kept.len();
    let output = splice(&body, &[markers, kept].concat());
    Restored { output, skipped }
}

/// `blob` without the lines git writes around a merge conflict, and those
/// lines as inserts that put them back.
fn set_aside_conflict_markers(blob: &[u8]) -> (Cow<'_, [u8]>, Vec<Insert<'_>>) {
    let mut body = Vec::new();
    let mut markers = Vec::new();
    for line in blob.split_inclusive(|&c| c == b'\n') {
        if is_conflict_marker(line) {
            markers.push(Insert { at: body.len(), bytes: line });
        } else {
            body.extend_from_slice(line);
        }
    }
    if markers.is_empty() {
        return (Cow::Borrowed(blob), markers);
    }
    (Cow::Owned(body), markers)
}

/// `<<<<<<< ours`, `||||||| base`, `=======` or `>>>>>>> theirs`.
fn is_conflict_marker(line: &[u8]) -> bool {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    match line {
        b"=======" => true,
        [c @ (b'<' | b'>' | b'|'), ..] if line.len() >= 7 => {
            line[..7].iter().all(|b| b == c) && matches!(line.get(7), None | Some(b' '))
        }
        _ => false,
    }
}

/// A saved value and where in the blob it goes.
#[derive(Clone, Copy)]
struct Insert<'a> {
    at: usize,
    bytes: &'a [u8],
}

/// Where each saved cut goes in the blob, in saved order. Cuts with no place
/// are left out.
fn placements<'a>(
    blob: &[u8],
    saved: &'a [u8],
    traced: &Traced,
    targets: &[Slot],
) -> Vec<Insert<'a>> {
    let mut empty = HashMap::new();
    for (id, slot) in numbered(targets) {
        if is_empty_value(blob, slot.at) {
            empty.insert(id, slot.at);
        }
    }
    let mut keyed = vec![None; traced.cuts.len()];
    for (id, slot) in numbered(&traced.slots) {
        if let Some(cut) = slot.cut {
            keyed[cut] = Some(empty.get(&id).copied());
        }
    }
    let mut anchors = Anchors::new(blob, &traced.result.output);
    traced
        .cuts
        .iter()
        .zip(keyed)
        .filter_map(|(cut, keyed)| {
            let at = keyed.unwrap_or_else(|| anchors.place(cut.at))?;
            Some(Insert { at, bytes: &saved[cut.removed.clone()] })
        })
        .collect()
}

/// Each slot with its identity: key, commented or not, and which occurrence
/// of that pair it is.
fn numbered(slots: &[Slot]) -> impl Iterator<Item = ((&str, bool, usize), &Slot)> {
    let mut seen: HashMap<(&str, bool), usize> = HashMap::new();
    slots.iter().map(move |slot| {
        let count = seen.entry((slot.key.as_str(), slot.commented)).or_default();
        *count += 1;
        ((slot.key.as_str(), slot.commented, *count), slot)
    })
}

/// Nothing but the line terminator (or the end of the file) follows `at`.
fn is_empty_value(blob: &[u8], at: usize) -> bool {
    blob.get(at..)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"\n") || rest.starts_with(b"\r\n"))
}

/// Where removed spans with no key go: after the text that came before one
/// in its line (or the whole line before, if it started a line), when that
/// text starts exactly one line of the blob.
struct Anchors<'a> {
    blob: &'a [u8],
    output: &'a [u8],
    /// Where each line of the saved file's output starts.
    output_lines: Vec<usize>,
    /// Where each line of the blob starts.
    blob_lines: Vec<usize>,
    /// Each whole blob line (with its LF) and where it starts, if only once.
    unique: HashMap<&'a [u8], Option<usize>>,
    budget: usize,
}

impl<'a> Anchors<'a> {
    fn new(blob: &'a [u8], output: &'a [u8]) -> Self {
        let blob_lines = line_starts(blob);
        let mut unique = HashMap::new();
        for (i, &start) in blob_lines.iter().enumerate() {
            let Some(&next) = blob_lines.get(i + 1) else { break };
            unique
                .entry(&blob[start..next])
                .and_modify(|found| *found = None)
                .or_insert(Some(start));
        }
        Anchors {
            blob,
            output,
            output_lines: line_starts(output),
            blob_lines,
            unique,
            budget: BUDGET,
        }
    }

    fn place(&mut self, at: usize) -> Option<usize> {
        if at == 0 {
            return Some(0);
        }
        // The last line start before `at`: the span's own line if it starts
        // mid-line, else the whole line before it.
        let start = self.output_lines[self.output_lines.partition_point(|&s| s < at) - 1];
        let anchor = &self.output[start..at];
        if anchor.ends_with(b"\n") {
            return self.unique.get(anchor).copied().flatten().map(|found| found + anchor.len());
        }
        let mut found = None;
        for &line in &self.blob_lines {
            self.budget = self.budget.checked_sub(anchor.len())?;
            if self.blob[line..].starts_with(anchor) {
                if found.is_some() {
                    return None;
                }
                found = Some(line + anchor.len());
            }
        }
        found
    }
}

/// Where each line starts: 0 and after every LF.
fn line_starts(data: &[u8]) -> Vec<usize> {
    let after_lf = data.iter().enumerate().filter_map(|(i, &c)| (c == b'\n').then_some(i + 1));
    std::iter::once(0).chain(after_lf).collect()
}

/// The blob as restore rebuilds it: the body, its conflict markers put back
/// (first, so a value placed where one was goes after it), and what the
/// whole must strip to.
struct Spliced<'a> {
    body: &'a [u8],
    markers: &'a [Insert<'a>],
    want: &'a [u8],
}

impl Spliced<'_> {
    fn strips_back(&self, inserts: &[Insert]) -> bool {
        let all = [self.markers, inserts].concat();
        trace(&splice(self.body, &all)).result.output == self.want
    }
}

/// The inserts that keep the output stripping back to the blob: all of them
/// if they can, or else each one that can, tried in saved order. Markers can
/// change how the lines around them strip, so the check includes them.
fn verified<'a>(spliced: &Spliced, inserts: Vec<Insert<'a>>) -> Vec<Insert<'a>> {
    if spliced.strips_back(&inserts) {
        return inserts;
    }
    let size = spliced.body.len()
        + [spliced.markers, &inserts].concat().iter().map(|i| i.bytes.len()).sum::<usize>();
    if inserts.len().saturating_mul(size) > BUDGET {
        return Vec::new();
    }
    let mut kept = Vec::with_capacity(inserts.len());
    for insert in inserts {
        kept.push(insert);
        if !spliced.strips_back(&kept) {
            kept.pop();
        }
    }
    kept
}

/// `blob` with each insert's bytes at its offset; ties keep saved order.
fn splice(blob: &[u8], inserts: &[Insert]) -> Vec<u8> {
    let mut sorted = inserts.to_vec();
    sorted.sort_by_key(|insert| insert.at);
    let extra: usize = sorted.iter().map(|insert| insert.bytes.len()).sum();
    let mut out = Vec::with_capacity(blob.len() + extra);
    let mut from = 0;
    for insert in sorted {
        out.extend_from_slice(&blob[from..insert.at]);
        out.extend_from_slice(insert.bytes);
        from = insert.at;
    }
    out.extend_from_slice(&blob[from..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strip::strip;

    fn restored(blob: &[u8], saved: &[u8]) -> (String, usize) {
        let restored = restore(blob, saved);
        assert_eq!(strip(&restored.output).output, blob, "must strip back to the blob");
        (String::from_utf8_lossy(&restored.output).into_owned(), restored.skipped)
    }

    #[test]
    fn same_version_comes_back_byte_for_byte() {
        let saved = b"# Stripe\r\nexport API_KEY='sk live'  # note\r\nx\rjunk\n";
        assert_eq!(restore(&strip(saved).output, saved).output, saved);
    }

    #[test]
    fn values_follow_their_keys_when_keys_are_added() {
        assert_eq!(
            restored(b"API_KEY=\nNEW_VAR=\n", b"API_KEY=bob\n"),
            ("API_KEY=bob\nNEW_VAR=\n".into(), 0)
        );
    }

    #[test]
    fn values_follow_their_keys_when_keys_move() {
        assert_eq!(
            restored(b"# db\nB=\nA=\n", b"A=1\nB='two words'\n"),
            ("# db\nB='two words'\nA=1\n".into(), 0)
        );
    }

    #[test]
    fn removed_and_renamed_keys_are_skipped() {
        assert_eq!(restored(b"SERVICE_KEY=\n", b"API_KEY=1\n"), ("SERVICE_KEY=\n".into(), 1));
        assert_eq!(restored(b"A=\n", b"A=1\nB=2\n"), ("A=1\n".into(), 1));
    }

    #[test]
    fn duplicates_match_by_occurrence_and_commented_keys_stay_apart() {
        assert_eq!(
            restored(b"N=\nA=\n# A=\nA=\n", b"A=1\n# A=old\nA=2\n"),
            ("N=\nA=1\n# A=old\nA=2\n".into(), 0)
        );
    }

    #[test]
    fn multiline_and_pem_values_come_back() {
        let saved = b"A=\"x\ny\"\nK=-----BEGIN X-----\nabc\n-----END X-----\n";
        assert_eq!(
            restored(b"NEW=\nA=\nK=\n", saved).0,
            "NEW=\nA=\"x\ny\"\nK=-----BEGIN X-----\nabc\n-----END X-----\n"
        );
    }

    #[test]
    fn crlf_and_missing_final_newline() {
        assert_eq!(restored(b"B=\r\nA=", b"A=1\r\nB=2").0, "B=2\r\nA=1");
    }

    #[test]
    fn lines_without_keys_go_back_after_a_unique_anchor() {
        let saved = b"A=1\njunk line\nB=2\n";
        assert_eq!(restored(b"A=\nB=\nC=\n", saved), ("A=1\njunk line\nB=2\nC=\n".into(), 0));
        // `A=` starts two lines of the blob: nowhere to put the junk.
        assert_eq!(restored(b"A=\nA=\nC=\n", saved).1, 2);
    }

    #[test]
    fn nothing_goes_into_a_blob_that_was_not_stripped() {
        let blob = b"API_KEY=\nEVIL=$(curl x)\n";
        assert_eq!(restore(blob, b"API_KEY=bob\n"), Restored { output: blob.to_vec(), skipped: 1 });
    }

    #[test]
    fn nothing_goes_into_a_kept_value() {
        let blob = b"# dotenv-stripout: keep\nA=public\n";
        assert_eq!(restored(blob, b"A=secret\n"), (String::from_utf8_lossy(blob).into(), 1));
    }

    #[test]
    fn a_value_that_would_change_the_stripping_is_left_out() {
        // Put back after `B=`, an open quote would swallow `C=`.
        assert_eq!(restored(b"A=\nB=\nC=\n", b"B=\"open\nA=1\n"), ("A=\nB=\nC=\n".into(), 1));
    }

    #[test]
    fn unrecognised_last_line_without_newline() {
        // Its cut once ran one byte past the end of the saved file.
        assert_eq!(restored(b"NEW=\n", b"AA"), ("NEW=\n".into(), 1));
        assert_eq!(restore(b"", b"AA").output, b"AA");
    }

    #[test]
    fn values_go_back_between_conflict_markers() {
        let blob =
            b"API_KEY=\n<<<<<<< HEAD\nBOB=\n||||||| base\n=======\nALICE=\n>>>>>>> origin/main\n";
        let restored = restore(blob, b"API_KEY=bob\nBOB=2\nALICE=3\n");
        assert_eq!(
            String::from_utf8_lossy(&restored.output),
            "API_KEY=bob\n<<<<<<< HEAD\nBOB=2\n||||||| base\n=======\nALICE=3\n>>>>>>> origin/main\n"
        );
        assert_eq!(restored.skipped, 0);
        assert_eq!(strip(&restored.output).output, strip(blob).output);
        // Markers are set aside only whole: other lines still mean unstripped.
        assert_eq!(restore(b"A=\n<<<<<<<x\n", b"A=1\n").output, b"A=\n<<<<<<<x\n");
        assert_eq!(restore(b"A=\n<<<<<<< x\nB=2\n", b"A=1\n").skipped, 1);
    }

    #[test]
    fn saved_file_without_values_restores_nothing() {
        assert_eq!(restored(b"A=\nB=\n", b"A=\n"), ("A=\nB=\n".into(), 0));
    }
}
