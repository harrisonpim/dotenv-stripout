//! The contract every output keeps, on arbitrary bytes.
//!
//!   cargo +nightly fuzz run strip -- -max_total_time=60

#![no_main]

use dotenv_stripout::strip::strip;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let result = strip(data);
    assert_eq!(result.output == data, result.findings.is_empty());
    assert!(is_subsequence(&result.output, data));
    assert_eq!(strip(&result.output).output, result.output, "not idempotent");
});

fn is_subsequence(needle: &[u8], haystack: &[u8]) -> bool {
    let mut rest = haystack.iter();
    needle.iter().all(|byte| rest.any(|b| b == byte))
}
