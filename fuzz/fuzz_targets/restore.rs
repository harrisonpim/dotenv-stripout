//! restore() on arbitrary bytes, split into a saved file and the source of a
//! blob: the staged version comes back exactly, and every output strips back
//! to its blob.
//!
//!   cargo +nightly fuzz run restore -- -max_total_time=60

#![no_main]

use dotenv_stripout::restore::restore;
use dotenv_stripout::strip::strip;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&split, rest)) = data.split_first() else { return };
    let (saved, other) = rest.split_at(split as usize * rest.len() / 256);

    let restored = restore(&strip(saved).output, saved);
    assert_eq!(restored.output, saved, "same version not restored exactly");
    assert_eq!(restored.skipped, 0);

    for source in [other.to_vec(), [other, saved].concat(), [saved, other].concat()] {
        let blob = strip(&source).output;
        assert_eq!(strip(&restore(&blob, saved).output).output, blob, "does not strip back");
    }
});
