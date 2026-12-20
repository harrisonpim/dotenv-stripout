//! Put someone's own values back into a stripped `.env` file.
//!
//! ```
//! use dotenv_stripout::restore::restore;
//!
//! // Bob saved `API_KEY=bob`; the committed file has since gained a key.
//! let restored = restore(b"API_KEY=\nNEW_VAR=\n", b"API_KEY=bob\n");
//! assert_eq!(restored.output, b"API_KEY=bob\nNEW_VAR=\n");
//! assert_eq!(restored.skipped, 0);
//! assert_eq!(restored.new_keys, ["NEW_VAR"]);
//! ```

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::strip::{trace, Slot, Traced};

/// The file to write, how many saved values could not be put back, and the
/// keys the blob has that the saved file never had, which are still empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    pub output: Vec<u8>,
    pub skipped: usize,
    pub new_keys: Vec<String>,
}

/// How many bytes a failed merge may strip while retrying one value at a
/// time: enough for any real file, and it keeps a hostile one linear.
const BUDGET: usize = 16 << 20;

/// Fill the values in `blob`, a stripped file, from `saved`, the same file as
/// it was last staged. Never fails, and the output always strips to what
/// `blob` strips to: git sees no change, and nothing new can reach a commit.
///
/// Values go back only into a fully stripped blob, and only into an empty
/// assignment with the same key, so a committed file cannot steer them.
/// Removed text with no key (a stray line, an unnamed key block) goes back
/// only when the blob is unchanged. The conflict markers of a merge are the
/// one thing a blob may hold besides: they go back where they were.
pub fn restore(blob: &[u8], saved: &[u8]) -> Restored {
    let traced = trace(saved);
    if traced.result.output == blob {
        return Restored { output: saved.to_vec(), skipped: 0, new_keys: Vec::new() };
    }
    let total = traced.cuts.len();
    let (body, markers) = set_aside_conflict_markers(blob);
    let target = trace(&body);
    if target.result.output != *body {
        return Restored { output: blob.to_vec(), skipped: total, new_keys: Vec::new() };
    }
    let new_keys = new_keys(&body, &traced.slots, &target.slots);
    let inserts = placements(&body, saved, &traced, &target.slots);
    let want = if markers.is_empty() {
        Cow::Borrowed(blob)
    } else {
        Cow::Owned(trace(blob).result.output)
    };
    let kept = verified(&Spliced { body: &body, markers: &markers, want: &want }, inserts);
    let skipped = total - kept.len();
    let output = splice(&body, &[markers, kept].concat());
    Restored { output, skipped, new_keys }
}

/// Live keys with an empty value in the blob that the saved file never had
/// live, each once, in blob order.
fn new_keys(blob: &[u8], saved: &[Slot], targets: &[Slot]) -> Vec<String> {
    let mut seen: HashSet<&str> =
        saved.iter().filter(|slot| !slot.commented).map(|slot| slot.key.as_str()).collect();
    targets
        .iter()
        .filter(|slot| !slot.commented && is_empty_value(blob, slot.at))
        .filter(|slot| seen.insert(&slot.key))
        .map(|slot| slot.key.clone())
        .collect()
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

/// Where each saved value goes in the blob, in saved order: the empty slot
/// with the same identity. Values with no such slot are left out.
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
    numbered(&traced.slots)
        .filter_map(|(id, slot)| {
            let cut = &traced.cuts[slot.cut?];
            Some(Insert { at: *empty.get(&id)?, bytes: &saved[cut.removed.clone()] })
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
    fn lines_without_keys_go_back_only_into_the_same_version() {
        let saved = b"A=1\njunk line\nB=2\n";
        assert_eq!(restore(&strip(saved).output, saved).output, saved);
        assert_eq!(restored(b"A=\nB=\nC=\n", saved), ("A=1\nB=2\nC=\n".into(), 1));
    }

    #[test]
    fn new_keys_are_the_empty_live_ones_the_saved_file_lacked() {
        let restored = restore(b"A=\nNEW=\n# OLD=\nNEW=\n", b"A=1\n");
        assert_eq!(restored.new_keys, ["NEW"]);
        assert!(restore(b"A=\n", b"A=1\n").new_keys.is_empty(), "same version");
        assert!(restore(b"A=\nEVIL=$(x)\nN=\n", b"A=1\n").new_keys.is_empty(), "unstripped");
    }

    #[test]
    fn nothing_goes_into_a_blob_that_was_not_stripped() {
        let blob = b"API_KEY=\nEVIL=$(curl x)\n";
        let restored = restore(blob, b"API_KEY=bob\n");
        assert_eq!((restored.output, restored.skipped), (blob.to_vec(), 1));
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
