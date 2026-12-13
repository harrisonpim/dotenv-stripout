//! `dotenv-stripout check`: fail if a staged or committed .env file holds
//! values. Messages name keys and line numbers, never values.

use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::git::{self, At};
use crate::strip::{strip, Code, Finding, Kind};
use crate::{emit_err, emit_out, Error};

pub const REGULAR_MODES: &[&str] = &["100644", "100755"];
pub const MAX_BLOB: usize = 64 * 1024 * 1024;
// Paths whose filter attribute --require-filter checks, as `status` does.
pub const PROBE_PATHS: &[&[u8]] = &[b".env", b".env.local"];
pub const ENV_PATHSPECS: &[&str] = &[":(icase)*.env", ":(icase)*.env.*"];

// Notices that only repeat a finding.
const REPEATED_NOTICES: &[Code] = &[Code::DroppedLine, Code::PrivateKeyBlock];

/// `path` is relative to the top of the work tree, as git stores it.
#[derive(Debug, Clone)]
pub struct Entry {
    pub path: Vec<u8>,
    pub mode: String,
    pub sha: String,
    pub stage: u32,
    pub skip_worktree: bool,
}

/// `messages` and `warnings` are ":line: text" (or ": text") to follow the
/// path; `kinds` says what the messages report. `unfilterable` blobs are ones
/// the filter itself refuses: missing or over 64 MiB.
pub struct Failure {
    pub entry: Entry,
    pub messages: Vec<String>,
    pub warnings: Vec<String>,
    pub kinds: Vec<Kind>,
    pub unfilterable: bool,
}

pub type Attributes = HashMap<Vec<u8>, String>;

fn records(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    data.split(|&b| b == 0).filter(|r| !r.is_empty())
}

fn partition(data: &[u8], separator: u8) -> (&[u8], &[u8]) {
    match data.iter().position(|&b| b == separator) {
        Some(i) => (&data[..i], &data[i + 1..]),
        None => (data, &[]),
    }
}

fn words(data: &[u8]) -> Vec<&[u8]> {
    data.split(|b| b.is_ascii_whitespace()).filter(|w| !w.is_empty()).collect()
}

/// Index entries (GIT_INDEX_FILE is honoured), from the top level.
pub fn list_index(cwd: &Path, pathspecs: &[String]) -> Result<Vec<Entry>, Error> {
    let mut args: Vec<String> = ["ls-files", "-z", "-s", "-t", "--"].map(String::from).to_vec();
    args.extend_from_slice(pathspecs);
    let proc = git::run(&args, At::dir(cwd), None)?;
    let mut entries = Vec::new();
    for record in records(&proc.stdout) {
        let (tag, rest) = partition(record, b' ');
        let (meta, path) = partition(rest, b'\t');
        if let [mode, sha, stage] = words(meta)[..] {
            entries.push(Entry {
                path: path.to_vec(),
                mode: git::decode(mode),
                sha: git::decode(sha),
                stage: git::decode(stage).parse().unwrap_or(0),
                skip_worktree: tag == b"S",
            });
        }
    }
    Ok(entries)
}

pub fn list_tree(cwd: &Path, rev: &str) -> Result<Vec<Entry>, Error> {
    let args = ["ls-tree", "-r", "-z", "--full-tree", rev, "--"];
    let proc = git::run(&args, At::dir(cwd), None)?;
    let mut entries = Vec::new();
    for record in records(&proc.stdout) {
        let (meta, path) = partition(record, b'\t');
        if let [mode, kind, sha] = words(meta)[..] {
            if kind == b"blob" {
                entries.push(Entry {
                    path: path.to_vec(),
                    mode: git::decode(mode),
                    sha: git::decode(sha),
                    stage: 0,
                    skip_worktree: false,
                });
            }
        }
    }
    Ok(entries)
}

fn is_regular(entry: &Entry) -> bool {
    REGULAR_MODES.contains(&entry.mode.as_str())
}

pub fn is_candidate(entry: &Entry, attribute: Option<&str>) -> bool {
    if !is_regular(entry) {
        return false; // symlinks and submodules are not files
    }
    match attribute {
        Some(git::DRIVER) => true,
        None | Some("unspecified") | Some("set") => {
            git::is_candidate_name(&git::basename(&entry.path))
        }
        _ => false, // another filter, or -filter
    }
}

pub fn finding_message(finding: &Finding) -> String {
    let key = finding.key.as_deref().unwrap_or("value");
    let text = match finding.kind {
        Kind::Value => format!("{key} has a value"),
        Kind::CommentedValue => format!("commented-out {key} has a value"),
        Kind::Whitespace => format!("{key} has trailing whitespace"),
        Kind::DroppedLine => "unrecognised line".to_string(),
        Kind::PrivateKeyBlock => "contains a private key block".to_string(),
    };
    format!(":{}: {text}", finding.line)
}

fn failure(
    entry: &Entry,
    messages: Vec<String>,
    warnings: Vec<String>,
    kinds: Vec<Kind>,
) -> Failure {
    Failure { entry: entry.clone(), messages, warnings, kinds, unfilterable: false }
}

fn unfilterable(entry: &Entry, message: &str) -> Failure {
    Failure { unfilterable: true, ..failure(entry, vec![message.to_string()], vec![], vec![]) }
}

/// The failure for one candidate, or None if its blob is already stripped.
pub fn examine(entry: &Entry, blob: Option<&[u8]>) -> Option<Failure> {
    let blob = match blob {
        None => {
            return Some(unfilterable(entry, ": could not read the blob (missing object)"));
        }
        Some(blob) => blob,
    };
    if blob.len() > MAX_BLOB {
        let message = ": larger than 64 MiB; the filter refuses to commit it";
        return Some(unfilterable(entry, message));
    }
    let result = strip(blob);
    let warnings: Vec<String> = result
        .notices
        .iter()
        .filter(|n| !REPEATED_NOTICES.contains(&n.code))
        .map(|n| format!(":{}: warning: {}", n.line, n.message))
        .collect();
    if result.output != blob {
        let messages = result.findings.iter().map(finding_message).collect();
        let kinds = result.findings.iter().map(|f| f.kind).collect();
        return Some(failure(entry, messages, warnings, kinds));
    }
    if !warnings.is_empty() {
        return Some(failure(entry, vec![], warnings, vec![]));
    }
    None
}

/// Check every candidate among `entries`, reading blobs in one batch.
pub fn scan(cwd: &Path, entries: &[Entry], attributes: &Attributes) -> Result<Vec<Failure>, Error> {
    let candidates: Vec<&Entry> = entries
        .iter()
        .filter(|e| is_candidate(e, attributes.get(&e.path).map(String::as_str)))
        .collect();
    let shas: Vec<String> = candidates.iter().map(|e| e.sha.clone()).collect();
    let blobs = git::read_blobs(&shas, cwd)?;
    Ok(candidates
        .into_iter()
        .filter_map(|e| examine(e, blobs.get(&e.sha).and_then(|b| b.as_deref())))
        .collect())
}

fn with_extra(entries: &[Entry], extra_paths: &[&[u8]]) -> Vec<Vec<u8>> {
    let paths = entries.iter().map(|e| e.path.clone());
    git::unique(paths.chain(extra_paths.iter().map(|p| p.to_vec())))
}

/// Check the index: (failures, filter attribute of each path and extra_paths).
pub fn staged(cwd: &Path, extra_paths: &[&[u8]]) -> Result<(Vec<Failure>, Attributes), Error> {
    let mut pathspecs = vec![format!(":(attr:filter={})", git::DRIVER)];
    pathspecs.extend(ENV_PATHSPECS.iter().map(|s| s.to_string()));
    let entries = list_index(cwd, &pathspecs)?;
    let paths = with_extra(&entries, extra_paths);
    let attributes = git::check_attr(&paths, At::dir(cwd), &["--cached".to_string()])?;
    Ok((scan(cwd, &entries, &attributes)?, attributes))
}

/// Check the tree of `rev` (attributes from that tree on git >= 2.40).
pub fn committed(
    cwd: &Path,
    rev: &str,
    extra_paths: &[&[u8]],
) -> Result<(Vec<Failure>, Attributes), Error> {
    let entries: Vec<Entry> = list_tree(cwd, rev)?.into_iter().filter(is_regular).collect();
    let paths = with_extra(&entries, extra_paths);
    let extra = if git::at_least(&git::version()?, &[2, 40]) {
        vec![format!("--source={rev}")]
    } else {
        vec![]
    };
    let attributes = git::check_attr(&paths, At::dir(cwd), &extra)?;
    Ok((scan(cwd, &entries, &attributes)?, attributes))
}

/// Decode UTF-8, writing each invalid byte as `\xNN` (Python's backslashreplace).
fn decode_backslashreplace(data: &[u8]) -> String {
    let mut text = String::new();
    let mut rest = data;
    loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                text.push_str(valid);
                return text;
            }
            Err(error) => {
                let (valid, after) = rest.split_at(error.valid_up_to());
                text.push_str(std::str::from_utf8(valid).unwrap_or_default());
                let bad = error.error_len().unwrap_or(after.len()).max(1);
                for byte in &after[..bad] {
                    text.push_str(&format!("\\x{byte:02x}"));
                }
                rest = &after[bad..];
            }
        }
    }
}

/// C-quoted if needed, so that one finding is always one line.
pub fn display_path(path: &[u8]) -> String {
    let text = decode_backslashreplace(path);
    let special = |c: char| (c as u32) < 0x20 || c == '"' || c == '\\' || c == '\x7f';
    if !text.chars().any(special) {
        return text;
    }
    // Python's unicode_escape, then escaped double quotes.
    let mut escaped = String::from("\"");
    for c in text.chars() {
        let code = c as u32;
        match c {
            '\\' => escaped.push_str("\\\\"),
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '"' => escaped.push_str("\\\""),
            _ if code < 0x20 || code == 0x7f => escaped.push_str(&format!("\\x{code:02x}")),
            _ if code < 0x7f => escaped.push(c),
            _ if code < 0x100 => escaped.push_str(&format!("\\x{code:02x}")),
            _ if code < 0x10000 => escaped.push_str(&format!("\\u{code:04x}")),
            _ => escaped.push_str(&format!("\\U{code:08x}")),
        }
    }
    escaped.push('"');
    escaped
}

pub fn shell_word(text: &str) -> String {
    let safe = |c: char| c.is_alphanumeric() || "@%+=:,./-_".contains(c);
    if !text.is_empty() && text.chars().all(safe) {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub fn shell_words(paths: &[Vec<u8>]) -> String {
    paths
        .iter()
        .map(|p| shell_word(&git::os_path(p).to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn require_index(toplevel: &Path) -> Result<(), Error> {
    // git reads a missing GIT_INDEX_FILE as an empty index, which would pass.
    // A relative one is resolved against the top of the work tree.
    let value = match env::var_os("GIT_INDEX_FILE") {
        Some(value) if !value.is_empty() => value,
        _ => return Ok(()),
    };
    let path = toplevel.join(value);
    if !path.exists() {
        return Err(Error::env(format!(
            "GIT_INDEX_FILE names {}, which does not exist; refusing to check an empty index",
            path.display()
        )));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Held {
    Values,
    Unrecognised,
    Whitespace,
}

fn summary(failures: &[&Failure]) -> Held {
    let kinds: Vec<Kind> = failures.iter().flat_map(|f| f.kinds.iter().copied()).collect();
    if !kinds.is_empty() && kinds.iter().all(|&k| k == Kind::Whitespace) {
        return Held::Whitespace;
    }
    if kinds.contains(&Kind::DroppedLine) {
        return Held::Unrecognised;
    }
    Held::Values
}

/// Paths that match the filter's patterns only when case is ignored, which
/// git does not do here: re-staging cannot strip them.
fn letter_case_only(cwd: &Path, paths: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, Error> {
    let variants: Vec<Vec<u8>> = paths
        .iter()
        .filter(|p| !git::matches_exactly(&git::basename(p), git::FILTER_PATTERNS))
        .cloned()
        .collect();
    if variants.is_empty() {
        return Ok(variants);
    }
    let ignorecase = git::config_get("core.ignorecase", At::dir(cwd))?;
    if git::parse_bool(ignorecase.as_deref()) == Some(true) {
        return Ok(Vec::new());
    }
    Ok(variants)
}

/// (cwd, failures, attributes) for `rev`, or for the index if None.
fn find_failures(
    rev: Option<&str>,
    extra: &[&[u8]],
) -> Result<(PathBuf, Vec<Failure>, Attributes), Error> {
    let repo = git::find_repo(None)?;
    if let Some(rev) = rev {
        let cwd = match repo {
            Some(repo) => repo.toplevel,
            None => env::current_dir().map_err(|e| Error::env(git::strerror(&e)))?,
        };
        let (failures, attributes) = committed(&cwd, rev, extra)?;
        return Ok((cwd, failures, attributes));
    }
    let repo = repo.ok_or_else(|| Error::env("not inside a git work tree"))?;
    require_index(&repo.toplevel)?;
    let (failures, attributes) = staged(&repo.toplevel, extra)?;
    Ok((repo.toplevel, failures, attributes))
}

/// Print each failure; return the paths that failed.
fn report(failures: &[Failure]) -> Vec<Vec<u8>> {
    let mut failed = Vec::new();
    for failure in failures {
        let name = display_path(&failure.entry.path);
        for message in &failure.messages {
            emit_out(&format!("{name}{message}"));
        }
        for warning in &failure.warnings {
            emit_err(&format!("{name}{warning}"));
        }
        if !failure.messages.is_empty() {
            failed.push(failure.entry.path.clone());
        }
    }
    git::unique(failed)
}

fn advise_restaging(cwd: &Path, failed: &[Vec<u8>], attributes: &Attributes) -> Result<(), Error> {
    let unassigned: Vec<Vec<u8>> = failed
        .iter()
        .filter(|p| attributes.get(*p).map(String::as_str) != Some(git::DRIVER))
        .cloned()
        .collect();
    let unmatched = letter_case_only(cwd, &unassigned)?;
    let restage: Vec<Vec<u8>> = failed.iter().filter(|p| !unmatched.contains(p)).cloned().collect();
    if !restage.is_empty() {
        emit_err(&format!(
            "  With the filter installed (dotenv-stripout install), re-stage them stripped:\n    git add --renormalize -- {}",
            shell_words(&restage)
        ));
    }
    if !unmatched.is_empty() {
        emit_err(
            "  git does not match these files to the filter (letter case?), so re-staging cannot strip them: rename them or add an attribute line for them:",
        );
        for path in &unmatched {
            emit_err(&format!("    {}", display_path(path)));
        }
    }
    Ok(())
}

pub fn run_check(rev: Option<&str>, require_filter: bool) -> Result<ExitCode, Error> {
    git::require_version()?;
    let extra: &[&[u8]] = if require_filter { PROBE_PATHS } else { &[] };
    let (cwd, failures, attributes) = find_failures(rev, extra)?;
    let failed = report(&failures);

    let mut problems = Vec::new();
    if require_filter {
        problems = crate::install::driver_problems(&cwd, &attributes)?;
        for problem in &problems {
            emit_err(&format!("dotenv-stripout: filter not installed: {problem}"));
        }
    }

    if !failed.is_empty() {
        let noun = if failed.len() == 1 { "file holds" } else { "files hold" };
        let holding: Vec<&Failure> = failures.iter().filter(|f| !f.messages.is_empty()).collect();
        let held = summary(&holding);
        match rev {
            None => {
                let what = match held {
                    Held::Values => "values (shown by key and line only).",
                    Held::Unrecognised => {
                        "values or unrecognised lines (shown by key and line only)."
                    }
                    Held::Whitespace => "only trailing whitespace (no values).",
                };
                emit_err(&format!("dotenv-stripout: {} staged {noun} {what}", failed.len()));
                advise_restaging(&cwd, &failed, &attributes)?;
            }
            Some(rev) => {
                let what = match held {
                    Held::Values => format!("values in {rev}. Those values are in git history: rotate them."),
                    Held::Unrecognised => format!(
                        "values or unrecognised lines in {rev}. If any of them is a secret, it is in git history: rotate it."
                    ),
                    Held::Whitespace => format!("only trailing whitespace in {rev} (no values)."),
                };
                emit_err(&format!("dotenv-stripout: {} {noun} {what}", failed.len()));
            }
        }
    }
    Ok(if failed.is_empty() && problems.is_empty() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_paths_on_one_line() {
        let cases: &[(&[u8], &str)] = &[
            (b".env", ".env"),
            (b"dir/caf\xc3\xa9.env", "dir/caf\u{e9}.env"),
            (b"a\nb.env", "\"a\\nb.env\""),
            (b"q\"uote.env", "\"q\\\"uote.env\""),
            (b"bad\xff.env", "\"bad\\\\xff.env\""),
            (b"t\tab\xe2\x80\xa8.env", "\"t\\tab\\u2028.env\""),
        ];
        for (path, shown) in cases {
            assert_eq!(display_path(path), *shown);
        }
    }

    #[test]
    fn quotes_shell_words_only_when_needed() {
        assert_eq!(shell_word("dir/.env.local"), "dir/.env.local");
        assert_eq!(shell_word("my file.env"), "'my file.env'");
        assert_eq!(shell_word("it's.env"), "'it'\\''s.env'");
        assert_eq!(shell_word(""), "''");
    }
}
