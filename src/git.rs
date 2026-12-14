//! Run git, find the repository, and find the attribute files git reads.

use std::collections::HashMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

use crate::Error;

pub const MIN_VERSION: [u32; 2] = [2, 34];
pub const DRIVER: &str = "dotenvstripout";
pub const SECTION: &str = "filter.dotenvstripout";
pub const PROBE_PATH: &str = "dotenv-stripout-probe.env";

pub const BLOCK_BEGIN: &str = "# >>> dotenv-stripout (managed) >>>";
pub const BLOCK_END: &str = "# <<< dotenv-stripout <<<";
pub const FILTER_PATTERNS: &[&str] = &["*.env", "*.env.*"];
// Templates, encrypted files and source code named like env files are
// committed on purpose. `.env.sh` stays filtered: it is usually a dotenv file.
const TEMPLATES: &[&str] = &["example", "sample", "template"];
const SOURCE_EXTENSIONS: &[&str] =
    &["ts", "js", "mjs", "cjs", "tsx", "mts", "cts", "py", "rb", "php", "go", "rs", "java", "kt"];

// Variables that point git at a particular repository or index.
const REPO_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

pub fn exempt_patterns() -> Vec<String> {
    let mut patterns = Vec::new();
    patterns.extend(TEMPLATES.iter().map(|word| format!("*.env.{word}")));
    patterns.extend(TEMPLATES.iter().map(|word| format!("*.env.*.{word}")));
    patterns.push("*.env.dist".to_string());
    patterns.push("*.env.defaults".to_string());
    patterns.extend(TEMPLATES.iter().map(|word| format!("{word}.env")));
    patterns.push("*.env.vault".to_string());
    patterns.push("*.enc.env".to_string());
    patterns.push("*.sops.env".to_string());
    patterns.extend(SOURCE_EXTENSIONS.iter().map(|ext| format!("*.env.{ext}")));
    patterns
}

pub fn block_lines() -> Vec<String> {
    // No comments inside the block: git rejects them on attribute lines.
    let mut lines = vec![BLOCK_BEGIN.to_string()];
    lines.extend(FILTER_PATTERNS.iter().map(|p| format!("{p} filter={DRIVER}")));
    lines.extend(exempt_patterns().iter().map(|p| format!("{p} -filter")));
    lines.push(BLOCK_END.to_string());
    lines
}

/// A work tree; `toplevel` is absolute.
#[derive(Debug, Clone)]
pub struct Repo {
    pub toplevel: PathBuf,
}

pub struct ConfigValue {
    pub scope: String,
    pub origin: String,
    pub value: String,
}

/// Where git runs: a directory, and optionally outside every repository.
#[derive(Clone, Copy)]
pub struct At<'a> {
    pub cwd: Option<&'a Path>,
    pub outside: Option<&'a Outside>,
}

impl<'a> At<'a> {
    pub fn here() -> At<'static> {
        At { cwd: None, outside: None }
    }

    pub fn dir(cwd: &'a Path) -> At<'a> {
        At { cwd: Some(cwd), outside: None }
    }

    pub fn maybe(cwd: Option<&'a Path>) -> At<'a> {
        At { cwd, outside: None }
    }
}

fn command<S: AsRef<OsStr>>(args: &[S], at: At) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(args);
    // LC_ALL=C keeps git's messages untranslated, so they can be matched.
    cmd.env("LC_ALL", "C");
    if let Some(cwd) = at.cwd {
        cmd.current_dir(cwd);
    }
    if let Some(outside) = at.outside {
        for name in REPO_ENV {
            cmd.env_remove(name);
        }
        cmd.env("GIT_CEILING_DIRECTORIES", &outside.tmp);
    }
    cmd
}

/// Run git; fail only if it cannot be started.
pub fn try_run<S: AsRef<OsStr>>(args: &[S], at: At, input: Option<&[u8]>) -> Result<Output, Error> {
    let mut cmd = command(args, at);
    // Without input, stdin is /dev/null so git never waits on a terminal.
    cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Error::env("git is not installed, or it is not on PATH")
        } else {
            Error::env(format!("could not run git: {}", strerror(&error)))
        }
    })?;
    if let Some(data) = input {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let data = data.to_vec();
        // Write from another thread so a large output cannot deadlock us.
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
        let output = child.wait_with_output();
        let _ = writer.join();
        return output.map_err(|e| Error::env(format!("could not run git: {}", strerror(&e))));
    }
    child.wait_with_output().map_err(|e| Error::env(format!("could not run git: {}", strerror(&e))))
}

/// Run git and fail unless it exits 0.
pub fn run<S: AsRef<OsStr>>(args: &[S], at: At, input: Option<&[u8]>) -> Result<Output, Error> {
    let output = try_run(args, at, input)?;
    if !output.status.success() {
        return Err(Error::env(describe_failure(args, &output)));
    }
    Ok(output)
}

fn subcommand<S: AsRef<OsStr>>(args: &[S]) -> Option<String> {
    let mut words = args.iter().map(|a| a.as_ref().to_string_lossy().into_owned());
    while let Some(word) = words.next() {
        if word == "-c" {
            words.next();
        } else if !word.starts_with('-') {
            return Some(word);
        }
    }
    None
}

pub fn describe_failure<S: AsRef<OsStr>>(args: &[S], output: &Output) -> String {
    let command = match subcommand(args) {
        Some(sub) => format!("git {sub}"),
        None => "git".to_string(),
    };
    let message = decode(&output.stderr);
    let message = message.trim();
    if !message.is_empty() {
        return format!("{command} failed: {message}");
    }
    format!("{command} failed with exit code {}", exit_code(output))
}

/// The exit code, or minus the signal that killed it (as Python reports it).
pub fn exit_code(output: &Output) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = output.status.signal() {
            return -signal;
        }
    }
    output.status.code().unwrap_or(-1)
}

pub fn decode(data: &[u8]) -> String {
    String::from_utf8_lossy(data).into_owned()
}

pub fn output<S: AsRef<OsStr>>(args: &[S], at: At) -> Result<String, Error> {
    let out = run(args, at, None)?;
    Ok(decode(&out.stdout).trim_end_matches('\n').to_string())
}

static VERSION: OnceLock<Vec<u32>> = OnceLock::new();

pub fn version() -> Result<Vec<u32>, Error> {
    if let Some(found) = VERSION.get() {
        return Ok(found.clone());
    }
    let found = parse_version(&output(&["--version"], At::here())?);
    Ok(VERSION.get_or_init(|| found).clone())
}

/// Parse `git version 2.39.3 (Apple Git-146)` or `2.43.0.windows.1`.
pub fn parse_version(text: &str) -> Vec<u32> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let word = words.get(2).copied().unwrap_or("");
    let mut numbers = Vec::new();
    for part in word.split('.').take(3) {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        match digits.parse() {
            Ok(n) => numbers.push(n),
            Err(_) => break,
        }
    }
    if numbers.is_empty() {
        numbers.push(0);
    }
    numbers
}

pub fn at_least(found: &[u32], wanted: &[u32]) -> bool {
    found >= wanted
}

fn dotted(numbers: &[u32]) -> String {
    numbers.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(".")
}

pub fn require_version() -> Result<Vec<u32>, Error> {
    let found = version()?;
    if !at_least(&found, &MIN_VERSION) {
        return Err(Error::env(format!(
            "git {} or later is required (found {})",
            dotted(&MIN_VERSION),
            dotted(&found)
        )));
    }
    Ok(found)
}

/// The work tree containing `cwd`, or None (no repository, a bare one, or
/// inside .git). Fails when git refuses the repository.
pub fn find_repo(cwd: Option<&Path>) -> Result<Option<Repo>, Error> {
    let at = At::maybe(cwd);
    let proc = try_run(&["rev-parse", "--show-toplevel"], at, None)?;
    if proc.status.success() {
        let toplevel = split_lines(&proc.stdout).first().copied().filter(|t| !t.is_empty());
        return Ok(toplevel.map(|t| Repo { toplevel: normpath(&os_path(t)) }));
    }
    if try_run(&["rev-parse", "--git-dir"], at, None)?.status.success() {
        return Ok(None); // a repository, but no work tree here
    }
    // No exit status tells "no repository" from "refused" (e.g. dubious ownership).
    if contains(&proc.stderr, b"not a git repository") {
        return Ok(None);
    }
    Err(Error::env(describe_failure(&["rev-parse"], &proc)))
}

pub fn require_repo() -> Result<Repo, Error> {
    find_repo(None)?.ok_or_else(|| Error::env("not inside a git work tree"))
}

/// Lines as Python's splitlines() would give them for git's output.
fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut lines: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
    if lines.last() == Some(&&b""[..]) {
        lines.pop();
    }
    lines.into_iter().map(|line| line.strip_suffix(b"\r").unwrap_or(line)).collect()
}

pub fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|w| w == needle)
}

/// An empty directory where only global and system git config applies.
/// Removed when dropped.
pub struct Outside {
    pub tmp: PathBuf,
    pub path: PathBuf,
}

impl Outside {
    pub fn new() -> Result<Outside, Error> {
        // Like Python's tempfile, fall back to other places if TMPDIR is unusable.
        let mut first_error = None;
        let mut made = None;
        for dir in temp_candidates() {
            match make_temp_dir(&dir, "dotenv-stripout-") {
                Ok(tmp) => {
                    made = Some(tmp);
                    break;
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        let tmp = match (made, first_error) {
            (Some(tmp), _) => tmp,
            (None, Some(error)) => return Err(error),
            (None, None) => return Err(Error::env("no temporary directory")),
        };
        let path = tmp.join("empty");
        fs::create_dir(&path).map_err(|e| os_error("create", &path, &e))?;
        Ok(Outside { tmp, path })
    }

    pub fn at(&self) -> At<'_> {
        At { cwd: Some(&self.path), outside: Some(self) }
    }

    pub fn at_dir<'a>(&'a self, cwd: &'a Path) -> At<'a> {
        At { cwd: Some(cwd), outside: Some(self) }
    }
}

impl Drop for Outside {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

fn temp_candidates() -> Vec<PathBuf> {
    let mut dirs = vec![env::temp_dir()];
    if cfg!(windows) {
        dirs.extend([r"c:\temp", r"c:\tmp", r"\temp", r"\tmp"].map(PathBuf::from));
    } else {
        dirs.extend(["/tmp", "/var/tmp", "/usr/tmp"].map(PathBuf::from));
    }
    dirs.extend(env::current_dir());
    dirs.iter().map(|dir| abspath(dir)).collect()
}

pub fn abspath(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return normpath(path);
    }
    match env::current_dir() {
        Ok(cwd) => normpath(&cwd.join(path)),
        Err(_) => path.to_path_buf(),
    }
}

fn make_temp_dir(parent: &Path, prefix: &str) -> Result<PathBuf, Error> {
    let mut last = None;
    for attempt in 0..100u32 {
        let path = parent.join(format!("{prefix}{}", unique_suffix(attempt)));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(os_error("create", &path, &e)),
        }
    }
    let error = last.unwrap_or_else(|| std::io::Error::from(std::io::ErrorKind::AlreadyExists));
    Err(os_error("create a temporary directory in", parent, &error))
}

pub fn unique_suffix(attempt: u32) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!("{}-{:x}-{}", std::process::id(), nanos, attempt)
}

/// $GIT_COMMON_DIR/info/attributes, which git reads in worktrees too.
pub fn local_attributes_path(repo: &Repo) -> Result<PathBuf, Error> {
    let args = ["rev-parse", "--path-format=absolute", "--git-path", "info/attributes"];
    let path = output(&args, At::dir(&repo.toplevel))?;
    Ok(normpath(&repo.toplevel.join(path)))
}

pub fn shared_attributes_path(repo: &Repo) -> PathBuf {
    repo.toplevel.join(".gitattributes")
}

pub fn xdg_attributes_path() -> PathBuf {
    let config = match env::var_os("XDG_CONFIG_HOME") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => home_dir().unwrap_or_else(|| PathBuf::from("~")).join(".config"),
    };
    config.join("git").join("attributes")
}

/// The per-user attributes file (never ~/.gitconfig). With `cwd` None, as seen
/// outside any repository; else with that repository's config applied.
pub fn global_attributes_path(cwd: Option<&Path>) -> Result<PathBuf, Error> {
    match cwd {
        None => {
            let outside = Outside::new()?;
            attributes_file(outside.at(), &["--global"])
        }
        Some(cwd) => attributes_file(At::dir(cwd), &[]),
    }
}

fn printed_path(proc: &Output, cwd: &Path) -> Option<PathBuf> {
    let text = os_path(&proc.stdout);
    let text = trim_newlines(&text);
    if proc.status.success() && !text.as_os_str().is_empty() {
        return Some(normpath(&cwd.join(expand_user(&text))));
    }
    None
}

fn trim_newlines(path: &Path) -> PathBuf {
    let mut bytes = path_bytes(path);
    while bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    os_path(&bytes)
}

fn attributes_file(at: At, scope: &[&str]) -> Result<PathBuf, Error> {
    let cwd = match at.cwd {
        Some(cwd) => cwd.to_path_buf(),
        None => env::current_dir().map_err(|e| Error::env(strerror(&e)))?,
    };
    if at_least(&version()?, &[2, 42]) {
        let proc = try_run(&["var", "GIT_ATTR_GLOBAL"], at, None)?;
        if let Some(path) = printed_path(&proc, &cwd) {
            return Ok(path);
        }
    }
    let mut args = vec!["config"];
    args.extend_from_slice(scope);
    args.extend_from_slice(&["--includes", "--path", "--get", "core.attributesFile"]);
    let proc = try_run(&args, at, None)?;
    if let Some(path) = printed_path(&proc, &cwd) {
        return Ok(path);
    }
    if !matches!(proc.status.code(), Some(0 | 1)) {
        return Err(Error::env(describe_failure(&args, &proc)));
    }
    Ok(xdg_attributes_path())
}

/// Split git's -z output into records of three fields.
fn records(data: &[u8]) -> Vec<[&[u8]; 3]> {
    let fields: Vec<&[u8]> = data.split(|&b| b == 0).collect();
    fields
        .chunks(3)
        .filter(|chunk| chunk.len() == 3)
        .map(|chunk| [chunk[0], chunk[1], chunk[2]])
        .collect()
}

/// Every value of `key` in effect, last one wins.
pub fn config_values(key: &str, at: At) -> Result<Vec<ConfigValue>, Error> {
    let args = ["config", "--show-scope", "--show-origin", "-z", "--get-all", key];
    let proc = try_run(&args, at, None)?;
    match proc.status.code() {
        Some(1) => return Ok(Vec::new()),
        Some(0) => {}
        _ => return Err(Error::env(describe_failure(&args, &proc))),
    }
    Ok(records(&proc.stdout)
        .into_iter()
        .map(|[scope, origin, value]| ConfigValue {
            scope: decode(scope),
            origin: os_path(origin).to_string_lossy().into_owned(),
            value: decode(value),
        })
        .collect())
}

pub fn config_get(key: &str, at: At) -> Result<Option<String>, Error> {
    Ok(config_values(key, at)?.pop().map(|v| v.value))
}

/// git's boolean syntax; None for unset or unparseable values.
pub fn parse_bool(value: Option<&str>) -> Option<bool> {
    let lowered = value?.trim().to_lowercase();
    match lowered.as_str() {
        "true" | "yes" | "on" | "1" | "" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// The `filter` attribute of each path (relative to the cwd): "unspecified",
/// "unset", "set" or the driver name.
pub fn check_attr(
    paths: &[Vec<u8>],
    at: At,
    extra: &[String],
) -> Result<HashMap<Vec<u8>, String>, Error> {
    if paths.is_empty() {
        return Ok(HashMap::new());
    }
    let mut args = vec!["check-attr".to_string()];
    args.extend_from_slice(extra);
    args.extend(["--stdin", "-z", "filter"].map(String::from));
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path);
        input.push(0);
    }
    let proc = run(&args, at, Some(&input))?;
    Ok(records(&proc.stdout)
        .into_iter()
        .map(|[path, _, value]| (path.to_vec(), decode(value)))
        .collect())
}

pub fn unique<T: Clone + Eq + std::hash::Hash>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut seen = std::collections::HashSet::new();
    items.into_iter().filter(|item| seen.insert(item.clone())).collect()
}

/// Blob contents from one `git cat-file --batch` (None if missing).
pub fn read_blobs(shas: &[String], cwd: &Path) -> Result<HashMap<String, Option<Vec<u8>>>, Error> {
    let unique = unique(shas.iter().cloned());
    let mut blobs = HashMap::new();
    if unique.is_empty() {
        return Ok(blobs);
    }
    let input: String = unique.iter().map(|sha| format!("{sha}\n")).collect();
    let proc = run(&["cat-file", "--batch"], At::dir(cwd), Some(input.as_bytes()))?;
    let data = &proc.stdout;
    let mut pos = 0;
    for sha in unique {
        let eol = match data[pos.min(data.len())..].iter().position(|&b| b == b'\n') {
            Some(offset) => pos + offset,
            None => return Err(Error::env("git cat-file returned a truncated batch")),
        };
        let header: Vec<&[u8]> =
            data[pos..eol].split(|&b| b == b' ').filter(|w| !w.is_empty()).collect();
        pos = eol + 1;
        if header.len() < 3 || header[1] == b"missing" {
            blobs.insert(sha, None);
            continue;
        }
        let size: usize = decode(header[2])
            .parse()
            .map_err(|_| Error::env("git cat-file returned a bad header"))?;
        let end = (pos + size).min(data.len());
        let blob = if header[1] == b"blob" { Some(data[pos..end].to_vec()) } else { None };
        blobs.insert(sha, blob);
        pos += size + 1;
    }
    Ok(blobs)
}

/// `git hash-object`, with the filters for `path`, or none if None.
pub fn hash_object(data: &[u8], at: At, path: Option<&str>) -> Result<Output, Error> {
    let option = match path {
        Some(path) => format!("--path={path}"),
        None => "--no-filters".to_string(),
    };
    try_run(&["hash-object", &option, "--stdin"], at, Some(data))
}

pub fn basename(path: &[u8]) -> String {
    let name = match path.iter().rposition(|&b| b == b'/') {
        Some(i) => &path[i + 1..],
        None => path,
    };
    String::from_utf8_lossy(name).into_owned()
}

/// fnmatch for the patterns this tool uses: `*` and literal characters.
pub fn glob_match(name: &str, pattern: &str) -> bool {
    let name: Vec<char> = name.chars().collect();
    let pattern: Vec<char> = pattern.chars().collect();
    let (mut n, mut p) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if p < pattern.len() && pattern[p] == name[n] {
            n += 1;
            p += 1;
        } else if let Some((sp, sn)) = star {
            p = sp + 1;
            n = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// Case-sensitive, as git matches attributes when core.ignorecase is false.
pub fn matches_exactly<S: AsRef<str>>(name: &str, patterns: &[S]) -> bool {
    patterns.iter().any(|p| glob_match(name, p.as_ref()))
}

/// Case-insensitive, so that it errs towards more candidates.
pub fn matches<S: AsRef<str>>(name: &str, patterns: &[S]) -> bool {
    let lowered = name.to_lowercase();
    patterns.iter().any(|p| glob_match(&lowered, &p.as_ref().to_lowercase()))
}

/// Would the managed block filter a file with this name?
pub fn is_candidate_name(name: &str) -> bool {
    matches(name, FILTER_PATTERNS) && !matches(name, &exempt_patterns())
}

// --- paths ------------------------------------------------------------------

pub fn os_path(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

pub fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}

/// Lexically normalise a path, as Python's os.path.normpath does.
pub fn normpath(path: &Path) -> PathBuf {
    let mut parts: Vec<Component> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => parts.push(component),
            },
            _ => parts.push(component),
        }
    }
    if parts.is_empty() {
        return PathBuf::from(".");
    }
    parts.iter().collect()
}

pub fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(profile) = env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(profile));
        }
        let drive = env::var_os("HOMEDRIVE")?;
        let path = env::var_os("HOMEPATH")?;
        let mut home = drive;
        home.push(path);
        Some(PathBuf::from(home))
    }
    #[cfg(not(windows))]
    {
        // HOME, else the password database, as os.path.expanduser does.
        #[allow(deprecated)]
        env::home_dir()
    }
}

/// Expand a leading `~` the way os.path.expanduser does for the current user.
pub fn expand_user(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let rest = if text == "~" {
        Some("")
    } else if let Some(rest) = text.strip_prefix("~/") {
        Some(rest)
    } else if cfg!(windows) {
        text.strip_prefix("~\\")
    } else {
        None
    };
    match (rest, home_dir()) {
        (Some(""), Some(home)) => home,
        (Some(rest), Some(home)) => home.join(rest),
        _ => path.to_path_buf(),
    }
}

/// An OS error's message without Rust's " (os error N)" suffix.
pub fn strerror(error: &std::io::Error) -> String {
    let text = error.to_string();
    match text.rfind(" (os error ") {
        Some(i) if text.ends_with(')') => text[..i].to_string(),
        _ => text,
    }
}

pub fn os_error(action: &str, path: &Path, error: &std::io::Error) -> Error {
    Error::env(format!("cannot {action} {}: {}", path.display(), strerror(error)))
}

pub fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn os_string(text: &str) -> OsString {
    OsString::from(text)
}

#[cfg(test)]
pub mod testing {
    use std::env;
    use std::fs;
    use std::ops::Deref;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const ROOT_VAR: &str = "DOTENV_STRIPOUT_TEST_SANDBOX";

    /// A fresh directory under the system temp dir, removed when dropped.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new() -> TempDir {
            TempDir(super::make_temp_dir(&env::temp_dir(), "dotenv-stripout-test-").unwrap())
        }
    }

    impl Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Where a sandboxed test's home, XDG config and global git config are.
    pub struct Sandbox {
        pub root: PathBuf,
        pub home: PathBuf,
        pub xdg: PathBuf,
        pub global_config: PathBuf,
    }

    impl Sandbox {
        fn new(root: &Path) -> Sandbox {
            Sandbox {
                root: root.to_path_buf(),
                home: root.join("home"),
                xdg: root.join("xdg"),
                global_config: root.join("gitconfig"),
            }
        }
    }

    /// Run `body` in a copy of this test binary that runs only `test` (the
    /// caller's own name), with HOME, XDG_CONFIG_HOME and GIT_CONFIG_GLOBAL in
    /// a fresh temp dir and no system git config. There the body may change
    /// the environment without racing other tests or reaching the real config.
    pub fn in_sandbox(test: &str, body: impl FnOnce(&Sandbox)) {
        if let Some(root) = env::var_os(ROOT_VAR) {
            body(&Sandbox::new(Path::new(&root)));
            return;
        }
        let root = TempDir::new();
        let sandbox = Sandbox::new(&root);
        for dir in [&sandbox.home, &sandbox.xdg] {
            fs::create_dir(dir).unwrap();
        }
        let output = Command::new(env::current_exe().unwrap())
            .args([test, "--exact"])
            .env(ROOT_VAR, &sandbox.root)
            .env("HOME", &sandbox.home)
            .env("USERPROFILE", &sandbox.home)
            .env("XDG_CONFIG_HOME", &sandbox.xdg)
            .env("GIT_CONFIG_GLOBAL", &sandbox.global_config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        // "1 passed" also proves that `test` named a test.
        assert!(
            output.status.success() && stdout.contains(" 1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use testing::{in_sandbox, Sandbox};

    #[test]
    fn parses_git_versions() {
        let cases: &[(&str, &[u32])] = &[
            ("git version 2.47.0", &[2, 47, 0]),
            ("git version 2.39.3 (Apple Git-146)", &[2, 39, 3]),
            ("git version 2.43.0.windows.1", &[2, 43, 0]),
            ("git version 2.34.1", &[2, 34, 1]),
            ("git version 3.0.0-rc1", &[3, 0, 0]),
            ("garbage", &[0]),
        ];
        for (text, version) in cases {
            assert_eq!(parse_version(text), *version, "{text}");
        }
        assert!(at_least(&[2, 34, 1], &MIN_VERSION) && !at_least(&[2, 30], &MIN_VERSION));
    }

    #[test]
    fn block_has_one_pattern_per_line() {
        let lines = block_lines();
        let last = lines.len() - 1;
        assert_eq!(lines[0], "# >>> dotenv-stripout (managed) >>>");
        assert_eq!(lines[last], "# <<< dotenv-stripout <<<");
        assert_eq!(lines[1..3], ["*.env filter=dotenvstripout", "*.env.* filter=dotenvstripout"]);
        for line in &lines[1..last] {
            let words: Vec<&str> = line.split(' ').collect();
            assert!(matches!(words[..], [_, "filter=dotenvstripout" | "-filter"]), "{line}");
            assert!(!line.contains('#'), "{line}");
        }
        assert!(!lines.iter().any(|line| line == "*.env.sh -filter"));
        // templates first, in this order
        let templates = [
            "*.env.example -filter",
            "*.env.sample -filter",
            "*.env.template -filter",
            "*.env.*.example -filter",
            "*.env.*.sample -filter",
            "*.env.*.template -filter",
            "*.env.dist -filter",
            "*.env.defaults -filter",
            "example.env -filter",
            "sample.env -filter",
            "template.env -filter",
        ];
        assert_eq!(lines[3..14], templates);
        for extension in [
            "ts", "js", "mjs", "cjs", "tsx", "mts", "cts", "py", "rb", "php", "go", "rs", "java",
            "kt",
        ] {
            assert!(lines.contains(&format!("*.env.{extension} -filter")), "{extension}");
        }
    }

    #[test]
    fn matches_candidate_names() {
        for name in [
            ".env",
            "prod.env",
            ".env.local",
            ".env.production.local",
            ".env.sh",
            "Prod.ENV",
            ".ENV",
            ".env.example.local",
            "my-example.env",
            "a.env.b",
        ] {
            assert!(is_candidate_name(name), "{name}");
        }
        for name in [
            ".env.example",
            ".env.sample",
            ".env.template",
            ".env.local.example",
            ".env.development.sample",
            ".env.production.template",
            ".env.dist",
            "app.env.dist",
            ".env.defaults",
            "example.env",
            "sample.env",
            "template.env",
            ".env.vault",
            "secrets.enc.env",
            "secrets.sops.env",
            "x.sops.env",
            "config.env.ts",
            ".env.ts",
            "settings.env.py",
            ".envrc",
            "env",
            ".environment",
        ] {
            assert!(!is_candidate_name(name), "{name}");
        }
        assert!(glob_match("a.env.b.c", "*.env.*") && !glob_match("a.env", "*.env.*"));
    }

    #[test]
    fn parses_booleans_as_git_does() {
        for value in ["true", "yes", "on", "1", "TRUE", ""] {
            assert_eq!(parse_bool(Some(value)), Some(true));
        }
        for value in ["false", "no", "off", "0"] {
            assert_eq!(parse_bool(Some(value)), Some(false));
        }
        assert_eq!(parse_bool(None), None);
        assert_eq!(parse_bool(Some("maybe")), None);
    }

    #[cfg(unix)]
    #[test]
    fn normalises_paths() {
        for (path, normal) in
            [("/a/./b/../c//d/", "/a/c/d"), ("/../a", "/a"), ("a/..", "."), ("../a", "../a")]
        {
            assert_eq!(normpath(Path::new(path)), PathBuf::from(normal), "{path}");
        }
    }

    #[test]
    fn xdg_attributes_path_follows_xdg_config_home() {
        in_sandbox("git::tests::xdg_attributes_path_follows_xdg_config_home", |sandbox| {
            assert_eq!(xdg_attributes_path(), sandbox.xdg.join("git").join("attributes"));
            env::set_var("XDG_CONFIG_HOME", "");
            let fallback = sandbox.home.join(".config").join("git").join("attributes");
            assert_eq!(xdg_attributes_path(), fallback);
        });
    }

    fn check_global_attributes_path(sandbox: &Sandbox) {
        let xdg_attributes = sandbox.xdg.join("git").join("attributes");
        assert_eq!(global_attributes_path(None).unwrap(), xdg_attributes);
        fs::write(&sandbox.global_config, "[core]\n\tattributesFile = ~/custom\n").unwrap();
        assert_eq!(global_attributes_path(None).unwrap(), sandbox.home.join("custom"));
    }

    #[test]
    fn global_attributes_path_is_never_gitconfig() {
        in_sandbox(
            "git::tests::global_attributes_path_is_never_gitconfig",
            check_global_attributes_path,
        );
    }

    #[test]
    fn global_attributes_path_without_git_var() {
        // git before 2.42 has no `git var GIT_ATTR_GLOBAL`
        in_sandbox("git::tests::global_attributes_path_without_git_var", |sandbox| {
            VERSION.set(vec![2, 34, 0]).unwrap();
            check_global_attributes_path(sandbox);
        });
    }
}
