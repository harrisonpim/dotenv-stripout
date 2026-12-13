//! Dev-only: print `strip`'s result for each file named (or stdin), for
//! tests/test_rust_strip.py to compare with the Python stripper.
//!
//! Per input: `output <hex>`, then one `finding <line> <kind> <key>` line per
//! finding (the key as Python's repr: `None` or `'KEY'`), one
//! `notice <line> <code> <message>` line per notice, and `end`.

use std::io::{self, Read, Write};

use dotenv_stripout::strip::strip;

fn main() -> io::Result<()> {
    let paths: Vec<String> = std::env::args().skip(1).collect();
    let mut out = io::BufWriter::new(io::stdout().lock());
    if paths.is_empty() {
        let mut data = Vec::new();
        io::stdin().read_to_end(&mut data)?;
        dump(&mut out, &data)?;
    }
    for path in paths {
        dump(&mut out, &std::fs::read(path)?)?;
    }
    out.flush()
}

fn dump(out: &mut impl Write, data: &[u8]) -> io::Result<()> {
    let result = strip(data);
    let hex: String = result.output.iter().map(|b| format!("{b:02x}")).collect();
    writeln!(out, "output {hex}")?;
    for finding in &result.findings {
        let key = match &finding.key {
            Some(key) => format!("'{key}'"),
            None => "None".to_string(),
        };
        writeln!(out, "finding {} {} {key}", finding.line, finding.kind.name())?;
    }
    for notice in &result.notices {
        writeln!(out, "notice {} {} {}", notice.line, notice.code.name(), notice.message)?;
    }
    writeln!(out, "end")
}
