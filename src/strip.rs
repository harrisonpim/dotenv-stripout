//! Remove the values from a .env file.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub line: usize,
    pub kind: &'static str,
    pub key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub line: usize,
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StripResult {
    pub output: Vec<u8>,
    pub findings: Vec<Finding>,
    pub notices: Vec<Notice>,
}

pub fn strip(data: &[u8]) -> StripResult {
    // Placeholder until the port lands: drop everything (fails closed).
    let _ = data;
    StripResult::default()
}
