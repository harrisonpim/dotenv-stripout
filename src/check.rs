//! `dotenv-stripout check`: fail if a staged or committed .env file holds
//! values. Messages name keys and line numbers, never values.
//!
//! It checks the index, the tree of one commit, or every blob that the commits
//! in a range added or changed.

use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::git::{self, At};
use crate::strip::{strip, Code, Finding, Kind};
use crate::{emit_err, emit_out, Error};

pub const REGULAR_MODES: &[&str] = &["100644", "100755"];
pub const MAX_BLOB: usize = 64 * 1024 * 1024;
// Paths whose filter attribute the setup check reads.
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

/// What `check` reads.
pub enum Target {
    Staged,
    Rev(String),
    /// Every blob the commits in a range (`A..B`, as git log takes it) added
    /// or changed.
    Range(String),
}

/// How `check` prints what it finds.
#[derive(Clone, Copy, PartialEq)]
pub enum Format {
    /// `PATH:LINE: TEXT`
    Text,
    /// GitHub Actions workflow commands, which annotate the files.
    Github,
}

impl Format {
    /// Annotations on GitHub Actions, else text.
    fn detect() -> Format {
        if env::var_os("GITHUB_ACTIONS").is_some_and(|v| v == "true") {
            Format::Github
        } else {
            Format::Text
        }
    }
}

/// How to set the filter up: a pre-commit hook runs this binary from its own
/// environment, so `dotenv-stripout` may not be a command here.
fn how_to_install() -> &'static str {
    if crate::install::which(crate::install::BARE_COMMAND).is_some() {
        "run `dotenv-stripout install`"
    } else {
        "install dotenv-stripout (https://github.com/harrisonpim/dotenv-stripout#install), then run `dotenv-stripout install`"
    }
}

/// One thing to report about a file, at a line or about the whole file.
pub struct Message {
    pub line: Option<usize>,
    pub text: String,
}

/// `kinds` says what the messages report. `unfilterable` blobs are ones the
/// filter itself refuses: missing or over 64 MiB. `commit` is the abbreviated
/// commit that added the blob, when checking a range.
pub struct Failure {
    pub entry: Entry,
    pub messages: Vec<Message>,
    pub warnings: Vec<Message>,
    pub kinds: Vec<Kind>,
    pub unfilterable: bool,
    pub commit: Option<String>,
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
    data.split(u8::is_ascii_whitespace).filter(|w| !w.is_empty()).collect()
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
        None | Some("unspecified" | "set") => git::is_candidate_name(&git::basename(&entry.path)),
        _ => false, // another filter, or -filter
    }
}

pub fn finding_message(finding: &Finding) -> Message {
    let key = finding.key.as_deref().unwrap_or("value");
    let text = match finding.kind {
        Kind::Value => format!("{key} has a value"),
        Kind::CommentedValue => format!("commented-out {key} has a value"),
        Kind::Whitespace => format!("{key} has trailing whitespace"),
        Kind::DroppedLine => "unrecognised line".to_string(),
        Kind::PrivateKeyBlock => "contains a private key block".to_string(),
    };
    Message { line: Some(finding.line), text }
}

fn failure(
    entry: &Entry,
    messages: Vec<Message>,
    warnings: Vec<Message>,
    kinds: Vec<Kind>,
) -> Failure {
    Failure { entry: entry.clone(), messages, warnings, kinds, unfilterable: false, commit: None }
}

fn unfilterable(entry: &Entry, text: &str) -> Failure {
    let message = Message { line: None, text: text.to_string() };
    Failure { unfilterable: true, ..failure(entry, vec![message], vec![], vec![]) }
}

/// The failure for one candidate, or None if its blob is already stripped.
pub fn examine(entry: &Entry, blob: Option<&[u8]>) -> Option<Failure> {
    let blob = match blob {
        None => {
            return Some(unfilterable(entry, "could not read the blob (missing object)"));
        }
        Some(blob) => blob,
    };
    if blob.len() > MAX_BLOB {
        return Some(unfilterable(entry, "larger than 64 MiB; the filter refuses to commit it"));
    }
    let result = strip(blob);
    let warnings: Vec<Message> = result
        .notices
        .iter()
        .filter(|n| !REPEATED_NOTICES.contains(&n.code))
        .map(|n| Message { line: Some(n.line), text: n.message.clone() })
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

/// A blob that a commit added or changed, at its path.
struct Change {
    commit: String,
    entry: Entry,
}

/// The regular files each commit in `range` added or changed, oldest first, and
/// whether any commit changed a `.gitattributes` file. A merge counts what it
/// changed from its first parent.
fn list_changes(cwd: &Path, range: &str) -> Result<(Vec<Change>, bool), Error> {
    let args = [
        "log",
        "--reverse",
        "--root",
        "--diff-merges=first-parent",
        "--raw",
        "-z",
        "--diff-filter=AMTD",
        "--no-renames",
        "--no-relative",
        "--no-abbrev",
        "--no-color",
        "--no-show-signature",
        "--format=%x00%H",
        "--end-of-options",
        range,
        "--",
    ];
    let proc = git::run(&args, At::dir(cwd), None)?;
    // Commit IDs, each followed by `:MODE MODE SHA SHA STATUS` and path pairs.
    let mut changes = Vec::new();
    let mut attributes_changed = false;
    let mut commit = String::new();
    let mut tokens = proc.stdout.split(|&b| b == 0);
    while let Some(token) = tokens.next() {
        let token = token.strip_prefix(b"\n").unwrap_or(token);
        let Some(header) = token.strip_prefix(b":") else {
            if !token.is_empty() {
                commit = git::decode(token);
            }
            continue;
        };
        let path = tokens.next().unwrap_or_default();
        attributes_changed |= git::basename(path) == ".gitattributes";
        if let [_, mode, _, sha, _] = words(header)[..] {
            let entry = Entry {
                path: path.to_vec(),
                mode: git::decode(mode),
                sha: git::decode(sha),
                stage: 0,
                skip_worktree: false,
            };
            // A deleted file's new mode is 000000, which is not regular.
            if is_regular(&entry) {
                changes.push(Change { commit: commit.clone(), entry });
            }
        }
    }
    Ok((changes, attributes_changed))
}

/// Each change's filter attribute: from its own commit's tree on git >= 2.40,
/// else from the work tree, as for `committed`. When no commit in the range
/// changed a `.gitattributes` file, the newest commit's tree stands for all.
fn change_attributes(
    cwd: &Path,
    changes: &[Change],
    attributes_changed: bool,
) -> Result<Vec<Option<String>>, Error> {
    let paths = |changes: &[Change]| git::unique(changes.iter().map(|c| c.entry.path.clone()));
    let all_at = |source: &[String]| -> Result<Vec<Option<String>>, Error> {
        let attributes = git::check_attr(&paths(changes), At::dir(cwd), source)?;
        Ok(changes.iter().map(|c| attributes.get(&c.entry.path).cloned()).collect())
    };
    if !git::at_least(&git::version()?, &[2, 40]) {
        return all_at(&[]);
    }
    if !attributes_changed {
        return match changes.last() {
            Some(newest) => all_at(&[format!("--source={}", newest.commit)]),
            None => Ok(Vec::new()),
        };
    }
    let mut found = Vec::with_capacity(changes.len());
    let mut rest = changes;
    while let Some(first) = rest.first() {
        let (group, after) =
            rest.split_at(rest.iter().take_while(|c| c.commit == first.commit).count());
        let source = vec![format!("--source={}", first.commit)];
        let attributes = git::check_attr(&paths(group), At::dir(cwd), &source)?;
        found.extend(group.iter().map(|c| attributes.get(&c.entry.path).cloned()));
        rest = after;
    }
    Ok(found)
}

/// Check every candidate blob the commits in `range` added or changed, each
/// blob once, at the first commit that added it. Attributes for `extra_paths`
/// come from the work tree.
pub fn ranged(
    cwd: &Path,
    range: &str,
    extra_paths: &[&[u8]],
) -> Result<(Vec<Failure>, Attributes), Error> {
    let (changes, attributes_changed) = list_changes(cwd, range)?;
    let attributes = change_attributes(cwd, &changes, attributes_changed)?;
    let mut seen = std::collections::HashSet::new();
    let candidates: Vec<&Change> = changes
        .iter()
        .zip(&attributes)
        .filter(|(c, attribute)| is_candidate(&c.entry, attribute.as_deref()))
        .map(|(c, _)| c)
        .filter(|c| seen.insert(&c.entry.sha))
        .collect();
    let shas: Vec<String> = candidates.iter().map(|c| c.entry.sha.clone()).collect();
    let blobs = git::read_blobs(&shas, cwd)?;
    let mut failures: Vec<(&Change, Failure)> = candidates
        .into_iter()
        .filter_map(|c| {
            let blob = blobs.get(&c.entry.sha).and_then(|b| b.as_deref());
            examine(&c.entry, blob).map(|failure| (c, failure))
        })
        .collect();
    let commits = git::unique(failures.iter().map(|(c, _)| c.commit.clone()));
    let short = abbreviate(cwd, &commits)?;
    for (change, failure) in &mut failures {
        failure.commit = short.get(&change.commit).cloned();
    }
    let extra: Vec<Vec<u8>> = extra_paths.iter().map(|p| p.to_vec()).collect();
    let extra_attributes = git::check_attr(&extra, At::dir(cwd), &[])?;
    Ok((failures.into_iter().map(|(_, f)| f).collect(), extra_attributes))
}

/// Abbreviated commit IDs, as git shows them.
fn abbreviate(cwd: &Path, commits: &[String]) -> Result<HashMap<String, String>, Error> {
    if commits.is_empty() {
        return Ok(HashMap::new());
    }
    let mut args = vec!["rev-parse".to_string(), "--short".to_string()];
    args.extend_from_slice(commits);
    let proc = git::run(&args, At::dir(cwd), None)?;
    let short = git::decode(&proc.stdout);
    Ok(commits.iter().cloned().zip(short.lines().map(str::to_string)).collect())
}

/// Decode UTF-8, writing each invalid byte as `\xNN`.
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
    // Control characters as escapes (`\t`, `\xNN`), and `\` and `"` escaped.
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

/// (cwd, failures, attributes) for `target`.
fn find_failures(
    target: &Target,
    extra: &[&[u8]],
) -> Result<(PathBuf, Vec<Failure>, Attributes), Error> {
    let repo = git::find_repo(None)?;
    if let Target::Rev(rev) | Target::Range(rev) = target {
        // A bare repository has no work tree, so run from where we are.
        let cwd = match repo {
            Some(repo) => repo.toplevel,
            None => env::current_dir().map_err(|e| Error::env(git::strerror(&e)))?,
        };
        let (failures, attributes) = match target {
            Target::Range(range) => ranged(&cwd, range, extra)?,
            _ => committed(&cwd, rev, extra)?,
        };
        return Ok((cwd, failures, attributes));
    }
    let repo = repo.ok_or_else(|| Error::env("not inside a git work tree"))?;
    require_index(&repo.toplevel)?;
    let (failures, attributes) = staged(&repo.toplevel, extra)?;
    Ok((repo.toplevel, failures, attributes))
}

/// `name:line: text`, or `name: text` for the whole file.
fn text_line(name: &str, message: &Message, prefix: &str) -> String {
    match message.line {
        Some(line) => format!("{name}:{line}: {prefix}{}", message.text),
        None => format!("{name}: {prefix}{}", message.text),
    }
}

/// A GitHub Actions workflow command that annotates `path`.
fn annotation(level: &str, path: &str, message: &Message, commit: Option<&str>) -> String {
    let mut properties = vec![format!("file={}", escape_property(path))];
    if let Some(line) = message.line {
        properties.push(format!("line={line}"));
    }
    if let Some(commit) = commit {
        properties.push(format!("title={}", escape_property(&format!("in commit {commit}"))));
    }
    format!("::{level} {}::{}", properties.join(","), escape_data(&message.text))
}

fn escape_data(text: &str) -> String {
    text.replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A")
}

fn escape_property(text: &str) -> String {
    escape_data(text).replace(':', "%3A").replace(',', "%2C")
}

/// Print each failure; return the paths that failed.
fn report(failures: &[Failure], format: Format) -> Vec<Vec<u8>> {
    let mut failed = Vec::new();
    for failure in failures {
        let commit = failure.commit.as_deref();
        if format == Format::Github {
            let path = git::decode(&failure.entry.path);
            for message in &failure.messages {
                emit_out(&annotation("error", &path, message, commit));
            }
            for warning in &failure.warnings {
                emit_out(&annotation("warning", &path, warning, commit));
            }
        } else {
            let path = display_path(&failure.entry.path);
            let name = commit.map_or(path.clone(), |commit| format!("{commit}:{path}"));
            for message in &failure.messages {
                emit_out(&text_line(&name, message, ""));
            }
            for warning in &failure.warnings {
                emit_err(&text_line(&name, warning, "warning: "));
            }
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
            "  To strip them, {}, then re-stage them:\n    git add --renormalize -- {}",
            how_to_install(),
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

/// `format` None: detect it. Checking the index also says if the filter
/// isn't set up here, and fails for that too with `require_filter`.
pub fn run_check(
    target: &Target,
    format: Option<Format>,
    require_filter: bool,
) -> Result<ExitCode, Error> {
    git::require_version()?;
    let format = format.unwrap_or_else(Format::detect);
    let staged = matches!(target, Target::Staged);
    let extra: &[&[u8]] = if require_filter && !staged { PROBE_PATHS } else { &[] };
    let (cwd, failures, attributes) = find_failures(target, extra)?;
    let failed = report(&failures, format);

    if !failed.is_empty() {
        let noun = if failed.len() == 1 { "file holds" } else { "files hold" };
        let holding: Vec<&Failure> = failures.iter().filter(|f| !f.messages.is_empty()).collect();
        let held = summary(&holding);
        match target {
            Target::Staged => {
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
            Target::Rev(rev) | Target::Range(rev) => {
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

    let problems = if staged {
        crate::setup::problems_here(&cwd)?
    } else if require_filter {
        crate::setup::driver_problems(&cwd, &attributes)?
    } else {
        Vec::new()
    };
    if let Some(first) = problems.first() {
        emit_err(&format!(
            "dotenv-stripout: the filter isn't set up here ({first}): {}",
            how_to_install()
        ));
    }
    let set_up = problems.is_empty() || !require_filter;
    Ok(if failed.is_empty() && set_up { ExitCode::SUCCESS } else { ExitCode::FAILURE })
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
    fn escapes_github_annotations() {
        let message = Message { line: None, text: "50% of\r\nit".to_string() };
        assert_eq!(
            annotation("warning", "a:b,c.env", &message, Some("abc1234")),
            "::warning file=a%3Ab%2Cc.env,title=in commit abc1234::50%25 of%0D%0Ait"
        );
    }

    #[test]
    fn quotes_shell_words_only_when_needed() {
        assert_eq!(shell_word("dir/.env.local"), "dir/.env.local");
        assert_eq!(shell_word("my file.env"), "'my file.env'");
        assert_eq!(shell_word("it's.env"), "'it'\\''s.env'");
        assert_eq!(shell_word(""), "''");
    }
}
