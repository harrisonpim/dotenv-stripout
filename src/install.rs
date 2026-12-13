//! install, uninstall and status: wire the filter into git safely.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::check::{self, display_path, Attributes};
use crate::git::{self, At, Outside, Repo};
use crate::{emit_err, emit_out, Error};

pub const BARE_COMMAND: &str = "dotenv-stripout";
const DRIVER_KEYS: &[&str] = &["clean", "smudge", "required"];
// git runs a filter command through sh if it holds any of these
// (run-command.c); otherwise it execs it directly.
const GIT_SHELL_META: &str = "|&;<>()$`\\\"' \t\n*?[#~=%";
const DOTENVX_MARKER: &[u8] = b"DOTENV_PUBLIC_KEY";
const NOT_A_REPO: &str = "not inside a git work tree (run this in a repository, or use --global)";

type Section = HashMap<String, Vec<String>>;

pub struct Diagnosis {
    pub protected: bool,
    pub lines: Vec<String>,
    pub warnings: Vec<String>,
    pub problems: Vec<String>,
}

struct FileWrite {
    path: PathBuf,
    old: Option<Vec<u8>>,
    new: Vec<u8>,
}

fn warn(text: &str, paths: &[Vec<u8>]) {
    emit_err(&format!("warning: {text}"));
    for path in paths {
        emit_err(&format!("    {}", display_path(path)));
    }
}

// --- which command gets recorded ---------------------------------------------

pub fn needs_quoting(text: &str) -> bool {
    text.chars().any(|c| GIT_SHELL_META.contains(c))
}

/// Quote for sh the way git's sq_quote_buf does.
pub fn sq_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''").replace('!', "'\\!'"))
}

fn quote_if_needed(text: &str) -> String {
    if needs_quoting(text) {
        sq_quote(text)
    } else {
        text.to_string()
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        meta.is_file() && can_execute(path)
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// access(2) with X_OK, which (unlike the mode bits) knows who we are.
#[cfg(unix)]
fn can_execute(path: &Path) -> bool {
    use std::os::raw::{c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn access(path: *const c_char, mode: c_int) -> c_int;
    }
    const X_OK: c_int = 1;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: path is a valid NUL-terminated string that outlives the call.
    unsafe { access(path.as_ptr(), X_OK) == 0 }
}

/// Where PATH finds `name`, as shutil.which does.
pub fn which(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        let mut list: Vec<String> =
            pathext.split(';').filter(|e| !e.is_empty()).map(String::from).collect();
        if list.iter().any(|e| name.to_lowercase().ends_with(&e.to_lowercase())) {
            list.insert(0, String::new());
        }
        list
    } else {
        vec![String::new()]
    };
    for dir in env::split_paths(&path) {
        for extension in &extensions {
            let candidate = dir.join(format!("{name}{extension}"));
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// The clean command to record: CMD as given, the bare name, or the absolute
/// path of the executable on PATH (else this one).
pub fn choose_command(command: Option<&str>, portable: bool) -> Result<String, Error> {
    if let Some(command) = command {
        // Python's str.strip also strips the separators \x1c to \x1f.
        if command
            .trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
            .is_empty()
        {
            return Err(Error::refused("--command must not be empty"));
        }
        return Ok(command.to_string());
    }
    if portable {
        return Ok(BARE_COMMAND.to_string());
    }
    let path = which(BARE_COMMAND).or_else(|| env::current_exe().ok());
    match path {
        Some(path) => Ok(quote_if_needed(&git::path_string(&git::abspath(&path)))),
        None => Err(Error::env(
            "cannot find the `dotenv-stripout` executable to record as the filter command; pass --command CMD with a command that runs it",
        )),
    }
}

// --- attribute files ---------------------------------------------------------

fn block() -> Vec<Vec<u8>> {
    git::block_lines().into_iter().map(String::into_bytes).collect()
}

fn trim(line: &[u8]) -> &[u8] {
    let space = |b: &u8| b" \t\n\r\x0b\x0c".contains(b);
    let start = line.iter().position(|b| !space(b)).unwrap_or(line.len());
    let end = line.iter().rposition(|b| !space(b)).map_or(start, |i| i + 1);
    &line[start..end]
}

/// Lines split at LF only (as git reads them), each keeping its LF.
fn split_lines(content: &[u8]) -> Vec<Vec<u8>> {
    let mut lines: Vec<Vec<u8>> =
        content.split_inclusive(|&b| b == b'\n').map(<[u8]>::to_vec).collect();
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

fn is_blank(line: &[u8]) -> bool {
    trim(line).is_empty()
}

fn block_end(texts: &[&[u8]], start: usize, block: &[Vec<u8>]) -> usize {
    let last = block.last().map(Vec::as_slice).unwrap_or_default();
    if let Some(offset) = texts[start + 1..].iter().position(|t| *t == last) {
        return start + 1 + offset + 1;
    }
    let mut end = start + 1; // no end marker: take the lines that belong to a block
    while end < texts.len() && block.iter().any(|b| b == texts[end]) {
        end += 1;
    }
    end
}

/// The lines left without the managed block, and where the block stood (None
/// if absent). `drop_separator` also drops the blank line install puts
/// before the block.
fn strip_block(content: &[u8], drop_separator: bool) -> (Vec<Vec<u8>>, Option<usize>) {
    let block = block();
    let lines = split_lines(content);
    let texts: Vec<&[u8]> = lines.iter().map(|l| trim(l)).collect();
    let mut kept: Vec<Vec<u8>> = Vec::new();
    let mut at: Option<usize> = None;
    let mut i = 0;
    while i < lines.len() {
        if texts[i] != block[0].as_slice() {
            kept.push(lines[i].clone());
            i += 1;
            continue;
        }
        i = block_end(&texts, i, &block);
        if drop_separator && kept.last().is_some_and(|l| is_blank(l)) {
            kept.pop();
        }
        at = Some(at.map_or(kept.len(), |a| a.min(kept.len())));
    }
    (kept, at)
}

pub fn has_block(content: Option<&[u8]>) -> bool {
    matches!(content, Some(c) if !c.is_empty() && strip_block(c, false).1.is_some())
}

/// `content` with the current block, in place of an existing block, else
/// appended after a blank line.
pub fn with_block(content: Option<&[u8]>) -> Vec<u8> {
    let content = content.unwrap_or_default();
    let (kept, at) = strip_block(content, false);
    let newline: &[u8] = if git::contains(content, b"\r\n") { b"\r\n" } else { b"\n" };
    let at = at.unwrap_or(kept.len());
    let (before, after) = kept.split_at(at);
    let mut before = before.to_vec();
    if let Some(last) = before.last_mut() {
        if !last.ends_with(b"\n") {
            last.extend_from_slice(newline);
        }
    }
    let mut result: Vec<u8> = before.concat();
    if before.last().is_some_and(|l| !is_blank(l)) {
        result.extend_from_slice(newline);
    }
    for line in block() {
        result.extend_from_slice(&line);
        result.extend_from_slice(newline);
    }
    result.extend(after.concat());
    result
}

pub fn without_block(content: &[u8]) -> Vec<u8> {
    strip_block(content, true).0.concat()
}

pub fn has_current_block(content: Option<&[u8]>) -> bool {
    matches!(content, Some(c) if with_block(Some(c)) == c)
}

pub fn read_file(path: &Path) -> Result<Option<Vec<u8>>, Error> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || is_not_a_directory(&e) => Ok(None),
        Err(e) => Err(git::os_error("read", path, &e)),
    }
}

fn is_not_a_directory(error: &std::io::Error) -> bool {
    cfg!(unix) && error.raw_os_error() == Some(20) // ENOTDIR on Linux and macOS
}

/// Resolve symlinks as os.path.realpath does, also for paths that do not exist.
pub fn realpath(path: &Path) -> PathBuf {
    realpath_within(&git::abspath(path), 40)
}

fn realpath_within(path: &Path, depth: u32) -> PathBuf {
    if let Ok(real) = fs::canonicalize(path) {
        return simplify_verbatim(real);
    }
    if depth == 0 {
        return path.to_path_buf();
    }
    let parent = match path.parent() {
        Some(parent) if parent != path => parent,
        _ => return path.to_path_buf(),
    };
    if let Ok(target) = fs::read_link(path) {
        // A relative target is relative to where the link really is.
        let parent = realpath_within(parent, depth - 1);
        return realpath_within(&git::normpath(&parent.join(target)), depth - 1);
    }
    match path.file_name() {
        Some(name) => realpath_within(parent, depth - 1).join(name),
        None => path.to_path_buf(),
    }
}

fn simplify_verbatim(path: PathBuf) -> PathBuf {
    // canonicalize gives \\?\C:\... on Windows; Python's realpath does not.
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path,
    }
}

/// Replace the file through a fsynced temp file, following symlinks so that a
/// symlinked dotfile stays a symlink.
pub fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let target = realpath(path);
    let folder = target.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    fs::create_dir_all(&folder)?;
    let existing = fs::metadata(&target).ok().map(|m| m.permissions());
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (temp, mut file) = create_temp(&folder, &name)?;
    let written = (|| {
        file.write_all(data)?;
        sync(&file)?;
        drop(file);
        if let Some(permissions) = existing {
            fs::set_permissions(&temp, permissions)?;
        }
        fs::rename(&temp, &target)
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(&folder) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn sync(file: &fs::File) -> std::io::Result<()> {
    match file.sync_all() {
        // Some network and FUSE filesystems cannot sync; the data is written.
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported || is_unsupported(&e) => Ok(()),
        result => result,
    }
}

fn is_unsupported(error: &std::io::Error) -> bool {
    // ENOTSUP on macOS, EOPNOTSUPP on Linux, and EINVAL
    cfg!(unix) && matches!(error.raw_os_error(), Some(45) | Some(95) | Some(22))
}

fn create_temp(folder: &Path, name: &str) -> std::io::Result<(PathBuf, fs::File)> {
    let mut attempt = 0;
    loop {
        let temp = folder.join(format!(".{name}.{}.tmp", git::unique_suffix(attempt)));
        match fs::OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1
            }
            Err(e) => return Err(e),
        }
    }
}

// --- driver config -----------------------------------------------------------

/// Where the attribute block goes. A shared install keeps the driver in the
/// repository's own config: git never reads filter commands from the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Local,
    Global,
    Shared,
}

impl Scope {
    fn option(self) -> &'static str {
        match self {
            Scope::Local => "--local",
            Scope::Global => "--global",
            Scope::Shared => "--shared",
        }
    }

    /// The `git config` flag for the file that holds the driver.
    fn config_flag(self) -> &'static str {
        if self == Scope::Global {
            "--global"
        } else {
            "--local"
        }
    }

    /// `driver_only`: no scope flag, and the committed .gitattributes has the block.
    fn describe(self, driver_only: bool) -> &'static str {
        match self {
            _ if driver_only => {
                "for this repository (the filter driver only: the attributes come from the committed .gitattributes)"
            }
            Scope::Global => "for all your repositories (--global)",
            Scope::Shared => "for this repository and your team (--shared, via .gitattributes)",
            Scope::Local => "for this repository (--local)",
        }
    }
}

fn config_name(flag: &str) -> &'static str {
    if flag == "--global" {
        "global"
    } else {
        "repository's"
    }
}

/// All keys of [filter "dotenvstripout"] in one config file.
fn read_section(flag: &str, cwd: Option<&Path>) -> Result<Section, Error> {
    let args = ["config", flag, "-z", "--get-regexp", r"^filter\.dotenvstripout\."];
    let proc = git::try_run(&args, At::maybe(cwd), None)?;
    match proc.status.code() {
        Some(1) => return Ok(Section::new()),
        Some(0) => {}
        _ => return Err(Error::env(git::describe_failure(&args, &proc))),
    }
    let mut section = Section::new();
    for record in proc.stdout.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let (key, value) = match record.iter().position(|&b| b == b'\n') {
            Some(i) => (&record[..i], &record[i + 1..]),
            None => (record, &b""[..]),
        };
        let key = git::decode(key);
        let name = key.rsplit('.').next().unwrap_or_default().to_lowercase();
        section.entry(name).or_default().push(git::decode(value));
    }
    Ok(section)
}

fn values<'a>(section: &'a Section, key: &str) -> &'a [String] {
    section.get(key).map(Vec::as_slice).unwrap_or_default()
}

/// Put the driver keys back as they were. Returns why that failed, or None.
fn restore_section(
    flag: &str,
    cwd: Option<&Path>,
    previous: &Section,
) -> Result<Option<String>, Error> {
    let at = At::maybe(cwd);
    for key in DRIVER_KEYS {
        let name = format!("{}.{key}", git::SECTION);
        git::try_run(&["config", flag, "--unset-all", &name], at, None)?;
        for value in values(previous, key) {
            git::try_run(&["config", flag, "--add", &name, value], at, None)?;
        }
    }
    if previous.is_empty() {
        git::try_run(&["config", flag, "--remove-section", git::SECTION], at, None)?;
    }
    // Judge the result by reading the config back, not by exit codes.
    let now = match read_section(flag, cwd) {
        Ok(now) => now,
        Err(error) => return Ok(Some(error.to_string())),
    };
    if DRIVER_KEYS.iter().any(|key| values(&now, key) != values(previous, key)) {
        return Ok(Some(format!(
            "the [filter \"{}\"] section of the {} git config was not restored",
            git::DRIVER,
            config_name(flag)
        )));
    }
    Ok(None)
}

// --- the probe ---------------------------------------------------------------

/// None if git strips `K=v` from the probe file here, else what went wrong.
fn probe(at: At) -> Result<Option<String>, Error> {
    let expected = git::hash_object(b"K=\n", at, None)?;
    let raw = git::hash_object(b"K=v\n", at, None)?;
    let filtered = git::hash_object(b"K=v\n", at, Some(git::PROBE_PATH))?;
    for proc in [&expected, &raw] {
        if !proc.status.success() {
            return Ok(Some(git::describe_failure(&["hash-object"], proc)));
        }
    }
    if !filtered.status.success() {
        let message = git::decode(&filtered.stderr).trim().to_string();
        let message = if message.is_empty() {
            format!("exit {}", git::exit_code(&filtered))
        } else {
            message
        };
        return Ok(Some(format!("git could not run the filter ({message})")));
    }
    if trim(&filtered.stdout) == trim(&expected.stdout) {
        return Ok(None);
    }
    if trim(&filtered.stdout) == trim(&raw.stdout) {
        return Ok(Some(
            "git committed the probe file unchanged: the filter is not applied".into(),
        ));
    }
    Ok(Some("the filter's output was not the stripped probe".into()))
}

fn probe_outside() -> Result<Option<String>, Error> {
    let outside = Outside::new()?;
    probe(outside.at())
}

// --- install -----------------------------------------------------------------

/// Is the current block in .gitattributes, committed and in the work tree?
/// Then a plain `install` defines only the driver, keeping team exemptions.
fn follows_shared(repo: &Repo) -> Result<bool, Error> {
    if !has_current_block(read_file(&git::shared_attributes_path(repo))?.as_deref()) {
        return Ok(false);
    }
    let proc =
        git::try_run(&["cat-file", "blob", "HEAD:.gitattributes"], At::dir(&repo.toplevel), None)?;
    Ok(proc.status.success() && has_current_block(Some(&proc.stdout)))
}

/// Whether an install with no scope flag should define only the driver,
/// saying so if it does.
fn driver_only(repo: Option<&Repo>, local_path: Option<&Path>) -> Result<bool, Error> {
    let follows = match repo {
        Some(repo) => follows_shared(repo)?,
        None => false,
    };
    if !follows {
        return Ok(false);
    }
    emit_out(
        "note: this repository's committed .gitattributes has the current dotenv-stripout block, so install only defines the filter driver here (no block in .git/info/attributes; pass --local to write one anyway)",
    );
    if let Some(local_path) = local_path {
        if has_block(read_file(local_path)?.as_deref()) {
            emit_out(&format!(
                "note: {} still has a dotenv-stripout block from an earlier install, which overrides exemptions in .gitattributes; remove it with `dotenv-stripout uninstall --local`",
                local_path.display()
            ));
        }
    }
    Ok(true)
}

/// The repository (None outside one, for --global), or Ok(Err(())) when
/// --if-repo finds nothing to install into.
fn find_repo_for_install(
    scope: Option<Scope>,
    if_repo: bool,
) -> Result<Result<Option<Repo>, ()>, Error> {
    if let Err(error) = git::require_version() {
        if !if_repo {
            return Err(error);
        }
        emit_out(&format!("dotenv-stripout: {error}; not installing (--if-repo)"));
        return Ok(Err(()));
    }
    let repo = match git::find_repo(None) {
        Ok(repo) => repo,
        Err(error) if if_repo => {
            // e.g. git refuses a repository it calls dubiously owned
            let first = error.message().lines().next().unwrap_or_default().to_string();
            warn(
                &format!(
                    "could not detect a git repository here ({first}); not installing (--if-repo)"
                ),
                &[],
            );
            return Ok(Err(()));
        }
        Err(error) => return Err(error),
    };
    if repo.is_none() && if_repo {
        emit_out("dotenv-stripout: not inside a git work tree; nothing to install (--if-repo)");
        return Ok(Err(()));
    }
    if repo.is_none() && scope != Some(Scope::Global) {
        return Err(Error::env(NOT_A_REPO));
    }
    Ok(Ok(repo))
}

fn attributes_path(scope: Scope, repo: Option<&Repo>) -> Result<PathBuf, Error> {
    match (scope, repo) {
        (Scope::Global, _) => git::global_attributes_path(None),
        (Scope::Shared, Some(repo)) => Ok(git::shared_attributes_path(repo)),
        (Scope::Local, Some(repo)) => git::local_attributes_path(repo),
        (_, None) => Err(Error::env(NOT_A_REPO)),
    }
}

/// `scope` is None for no scope flag: local, unless the committed
/// .gitattributes already has the block.
pub struct InstallOptions {
    pub scope: Option<Scope>,
    pub portable: bool,
    pub command: Option<String>,
    pub if_repo: bool,
    pub dry_run: bool,
}

pub fn install(options: &InstallOptions) -> Result<(), Error> {
    if options.dry_run {
        emit_out("dry run: nothing will be changed");
    }
    let repo = match find_repo_for_install(options.scope, options.if_repo)? {
        Ok(repo) => repo,
        Err(()) => return Ok(()),
    };
    let repo = repo.as_ref();

    let recorded = choose_command(options.command.as_deref(), options.portable)?;
    let local_path = match repo {
        Some(repo) => Some(git::local_attributes_path(repo)?),
        None => None,
    };
    let (scope, driver_only) = match options.scope {
        Some(scope) => (scope, false),
        None if driver_only(repo, local_path.as_deref())? => (Scope::Shared, true),
        None => (Scope::Local, false),
    };
    let target = attributes_path(scope, repo)?;
    let write =
        planned_write(&target, local_path.as_deref(), options.if_repo && scope == Scope::Shared)?;

    let flag = scope.config_flag();
    let cwd = repo.map(|r| r.toplevel.as_path());
    let before = read_section(flag, cwd)?;
    let desired = [("clean", recorded.as_str()), ("smudge", "cat"), ("required", "true")];
    let config_changes: Vec<(&str, &str)> =
        desired.into_iter().filter(|(k, v)| values(&before, k) != [v.to_string()]).collect();
    let change = write.filter(|w| w.old.as_deref() != Some(w.new.as_slice()));

    if options.dry_run {
        preview(repo, scope, driver_only, &config_changes, change.as_ref())?;
        return Ok(());
    }

    apply(flag, cwd, &before, &config_changes, change.as_ref())?;
    let problem = match repo {
        Some(repo) if scope != Scope::Global => probe(At::dir(&repo.toplevel))?,
        _ => probe_outside()?,
    };
    if let Some(problem) = problem {
        let leftover = rollback(flag, cwd, &before, change.as_ref())?;
        let note = match rollback_note(&leftover) {
            note if note.is_empty() => "\n  Everything was rolled back.".to_string(),
            note => note,
        };
        return Err(Error::env(format!(
            "self-test failed: {problem}.{note} Check that `{recorded}` runs, or pass --command CMD."
        )));
    }

    if !config_changes.is_empty() || change.is_some() {
        emit_out(&format!("installed dotenv-stripout {}", scope.describe(driver_only)));
        if let Some(change) = &change {
            emit_out(&format!("  attributes: {}", change.path.display()));
        }
    } else {
        emit_out(&format!("dotenv-stripout is already installed {}", scope.describe(driver_only)));
    }
    emit_out(&format!("  filter command: {recorded}"));
    emit_out("  self-test passed: K=v is committed as K=");

    if scope == Scope::Global {
        global_notes(repo, &recorded, options.command.is_none() && !options.portable)?;
    }
    if let Some(repo) = repo {
        report_attributes(repo)?;
        report_index(repo, false)?;
    }
    Ok(())
}

fn preview(
    repo: Option<&Repo>,
    scope: Scope,
    driver_only: bool,
    config_changes: &[(&str, &str)],
    change: Option<&FileWrite>,
) -> Result<(), Error> {
    let place = if scope == Scope::Global { "global" } else { "local" };
    for (key, value) in config_changes {
        emit_out(&format!("would set {}.{key} = {value} ({place} config)", git::SECTION));
    }
    if let Some(change) = change {
        let verb = if change.old.is_some() { "update" } else { "create" };
        emit_out(&format!("would {verb} {} with the dotenv-stripout block", change.path.display()));
    }
    if config_changes.is_empty() && change.is_none() {
        emit_out(&format!("already installed {}: nothing to change", scope.describe(driver_only)));
    }
    if let Some(repo) = repo {
        report_index(repo, true)?;
    }
    Ok(())
}

/// The attribute file to write, if any. `verify_only`: --if-repo never
/// rewrites .gitattributes.
fn planned_write(
    target: &Path,
    local_path: Option<&Path>,
    verify_only: bool,
) -> Result<Option<FileWrite>, Error> {
    let current = read_file(target)?;
    if !verify_only {
        let new = with_block(current.as_deref());
        return Ok(Some(FileWrite { path: target.to_path_buf(), old: current, new }));
    }
    if has_current_block(current.as_deref()) {
        emit_out(".gitattributes has the current dotenv-stripout block (verified; --if-repo never rewrites it)");
        return Ok(None);
    }
    warn(
        ".gitattributes lacks the current dotenv-stripout block, and --if-repo never rewrites it: run `dotenv-stripout install --shared` and commit .gitattributes. Until then the block is installed locally (.git/info/attributes).",
        &[],
    );
    let local_path = local_path.ok_or_else(|| Error::env(NOT_A_REPO))?;
    let local = read_file(local_path)?;
    let new = with_block(local.as_deref());
    Ok(Some(FileWrite { path: local_path.to_path_buf(), old: local, new }))
}

/// Write the config, then the attributes; roll back if either fails.
fn apply(
    flag: &str,
    cwd: Option<&Path>,
    before: &Section,
    config_changes: &[(&str, &str)],
    change: Option<&FileWrite>,
) -> Result<(), Error> {
    let written = (|| -> Result<(), Error> {
        for (key, value) in config_changes {
            let name = format!("{}.{key}", git::SECTION);
            git::run(&["config", flag, "--replace-all", &name, value], At::maybe(cwd), None)?;
        }
        if let Some(change) = change {
            atomic_write(&change.path, &change.new)
                .map_err(|e| git::os_error("write", &change.path, &e))?;
        }
        Ok(())
    })();
    if let Err(error) = written {
        // The attribute file is written last, so only the config needs undoing.
        let leftover = rollback(flag, cwd, before, None)?;
        return Err(Error::env(format!("{error}{}", rollback_note(&leftover))));
    }
    Ok(())
}

/// Undo the config and attribute file changes; what could not be undone.
fn rollback(
    flag: &str,
    cwd: Option<&Path>,
    before: &Section,
    change: Option<&FileWrite>,
) -> Result<Vec<String>, Error> {
    let mut leftover = Vec::new();
    if let Some(change) = change {
        let restored = match &change.old {
            None => fs::remove_file(realpath(&change.path)),
            Some(old) => atomic_write(&change.path, old),
        };
        match restored {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                leftover.push(format!(
                    "cannot restore {}: {}",
                    change.path.display(),
                    git::strerror(&e)
                ));
            }
            _ => {}
        }
    }
    if let Some(problem) = restore_section(flag, cwd, before)? {
        leftover.push(problem);
    }
    Ok(leftover)
}

fn rollback_note(leftover: &[String]) -> String {
    if leftover.is_empty() {
        return String::new();
    }
    format!("\n  The rollback was incomplete: {}.", leftover.join("; "))
}

fn is_unmatched(value: Option<&str>) -> bool {
    matches!(value, None | Some("unspecified") | Some("set"))
}

/// Name the .env files that git does not give this filter here.
fn report_attributes(repo: &Repo) -> Result<(), Error> {
    let top = &repo.toplevel;
    let pathspecs: Vec<String> = check::ENV_PATHSPECS.iter().map(|s| s.to_string()).collect();
    let tracked = check::list_index(top, &pathspecs)?
        .into_iter()
        .filter(|e| check::REGULAR_MODES.contains(&e.mode.as_str()))
        .map(|e| e.path);
    let mut args: Vec<String> =
        ["ls-files", "-z", "--others", "--exclude-standard", "--"].map(String::from).to_vec();
    args.extend(pathspecs);
    let untracked = git::run(&args, At::dir(top), None)?.stdout;
    let untracked = untracked.split(|&b| b == 0).map(<[u8]>::to_vec);
    let paths: Vec<Vec<u8>> = git::unique(tracked.chain(untracked))
        .into_iter()
        .filter(|p| !p.is_empty() && git::is_candidate_name(&git::basename(p)))
        .collect();
    let found = git::check_attr(&paths, At::dir(top), &[])?;
    let value = |p: &Vec<u8>| found.get(p).map(String::as_str);
    let unmatched: Vec<Vec<u8>> =
        paths.iter().filter(|p| is_unmatched(value(p))).cloned().collect();
    let own: Vec<&Vec<u8>> =
        paths.iter().filter(|p| !unmatched.contains(p) && value(p) != Some(git::DRIVER)).collect();
    if !own.is_empty() {
        emit_out("These files keep their own filter attribute and are not stripped:");
        for path in own {
            emit_out(&format!(
                "    {}: {}",
                display_path(path),
                shown(value(path).unwrap_or_default())
            ));
        }
    }
    if !unmatched.is_empty() {
        warn(
            "these files look like .env files but git does not match them to the filter here (letter case?); rename them or add an attribute line:",
            &unmatched,
        );
    }
    Ok(())
}

/// Staged paths that hold values and that `git add --renormalize` can strip.
/// It cannot re-stage unmerged or skip-worktree entries, the filter refuses
/// unreadable and oversized ones, and stripping a dotenvx file would delete
/// its ciphertext.
fn stale_paths(repo: &Repo) -> Result<Vec<Vec<u8>>, Error> {
    let (failures, _) = check::staged(&repo.toplevel, &[])?;
    let entries: Vec<check::Entry> = failures
        .into_iter()
        .filter(|f| {
            !f.messages.is_empty()
                && f.entry.stage == 0
                && !f.entry.skip_worktree
                && !f.unfilterable
        })
        .map(|f| f.entry)
        .collect();
    let shas: Vec<String> = entries.iter().map(|e| e.sha.clone()).collect();
    let blobs = git::read_blobs(&shas, &repo.toplevel)?;
    Ok(entries
        .into_iter()
        .filter(|e| {
            let blob = blobs.get(&e.sha).and_then(|b| b.as_deref()).unwrap_or_default();
            !git::contains(blob, DOTENVX_MARKER)
        })
        .map(|e| e.path)
        .collect())
}

fn report_index(repo: &Repo, dry_run: bool) -> Result<(), Error> {
    let paths = stale_paths(repo)?;
    if !paths.is_empty() {
        warn(
            "these files are staged or committed with values, and the index still holds them:",
            &paths,
        );
        let lead = if dry_run {
            "After installing, re-stage them stripped with"
        } else {
            "Re-stage them stripped"
        };
        emit_err(&format!(
            "  {lead} (your working-tree files are not changed):\n    git add --renormalize -- {}",
            check::shell_words(&paths)
        ));
    }
    let args = ["rev-parse", "--verify", "-q", "HEAD^{tree}"];
    if !git::try_run(&args, At::dir(&repo.toplevel), None)?.status.success() {
        return Ok(()); // no commits yet
    }
    let (failures, _) = check::committed(&repo.toplevel, "HEAD", &[])?;
    let held: Vec<Vec<u8>> =
        failures.into_iter().filter(|f| !f.messages.is_empty()).map(|f| f.entry.path).collect();
    if !held.is_empty() {
        warn(
            "HEAD already contains values in these files. Removing them from the next commit does not remove them from history: rotate those secrets now.",
            &held,
        );
    }
    Ok(())
}

fn global_notes(repo: Option<&Repo>, command: &str, by_default: bool) -> Result<(), Error> {
    if let Some(repo) = repo {
        let local = read_section("--local", Some(&repo.toplevel))?;
        if let Some(last) = values(&local, "clean").last() {
            if last != command {
                warn(
                    &format!(
                        "this repository's own filter command overrides the global one here: {last}\n  Run `dotenv-stripout install` in it, or remove it with `git config --local --remove-section {}`.",
                        git::SECTION
                    ),
                    &[],
                );
            }
        }
    }
    if by_default {
        emit_out(
            "note: VS Code Dev Containers copy ~/.gitconfig into containers, where this path may not exist (git then refuses to add .env files there). Use --portable if you work in them.",
        );
    }
    Ok(())
}

// --- uninstall ---------------------------------------------------------------

pub fn uninstall(scope: Option<Scope>) -> Result<(), Error> {
    let scope = scope.unwrap_or(Scope::Local);
    git::require_version()?;
    let repo = git::find_repo(None)?;
    if repo.is_none() && scope != Scope::Global {
        return Err(Error::env(NOT_A_REPO));
    }
    let repo = repo.as_ref();
    let removed_block = remove_block(scope, &attributes_path(scope, repo)?)?;
    let flag = scope.config_flag();
    let cwd = repo.map(|r| r.toplevel.as_path());
    let other_scope = if scope == Scope::Local { Scope::Shared } else { Scope::Local };
    let mut keep_for = None;
    if scope != Scope::Global {
        let other = attributes_path(other_scope, repo)?;
        if has_block(read_file(&other)?.as_deref()) {
            keep_for = Some(other);
        }
    }
    if !read_section(flag, cwd)?.is_empty() {
        match keep_for {
            Some(keep_for) => emit_out(&format!(
                "kept the local filter driver: {} still assigns filter={} (without the driver git would commit .env files unfiltered). Run `dotenv-stripout uninstall {}` to remove that too.",
                keep_for.display(),
                git::DRIVER,
                other_scope.option()
            )),
            None => {
                remove_driver(flag, cwd)?;
                emit_out(&format!("removed the filter driver from the {} git config", config_name(flag)));
                return Ok(());
            }
        }
    }
    if !removed_block {
        emit_out(&format!("nothing to uninstall {}", scope.describe(false)));
    }
    Ok(())
}

fn remove_block(scope: Scope, target: &Path) -> Result<bool, Error> {
    let Some(current) = read_file(target)? else {
        return Ok(false);
    };
    let remaining = without_block(&current);
    if remaining == current {
        return Ok(false);
    }
    let message = if scope == Scope::Shared && trim(&remaining).is_empty() {
        fs::remove_file(target).map_err(|e| git::os_error("write", target, &e))?;
        format!("removed {} (it held only the dotenv-stripout block)", target.display())
    } else {
        atomic_write(target, &remaining).map_err(|e| git::os_error("write", target, &e))?;
        format!("removed the dotenv-stripout block from {}", target.display())
    };
    emit_out(&message);
    Ok(true)
}

fn remove_driver(flag: &str, cwd: Option<&Path>) -> Result<(), Error> {
    let args = ["config", flag, "--remove-section", git::SECTION];
    let proc = git::try_run(&args, At::maybe(cwd), None)?;
    // git exits non-zero both when it fails (a stale lock) and when the section
    // is already gone: judge by the config itself.
    if !proc.status.success() && !read_section(flag, cwd)?.is_empty() {
        return Err(Error::env(git::describe_failure(&args, &proc)));
    }
    Ok(())
}

// --- status ------------------------------------------------------------------

/// Split words as Python's shlex.split does (POSIX mode, no comments).
pub fn shlex_split(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\r' | '\n' => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            '\\' => {
                word.push(chars.next()?);
                started = true;
            }
            '\'' => {
                started = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => word.push(c),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            c @ ('"' | '\\') => word.push(c),
                            c => {
                                word.push('\\');
                                word.push(c);
                            }
                        },
                        c => word.push(c),
                    }
                }
            }
            c => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    Some(words)
}

fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The program a filter command runs, as git would run it.
pub fn command_program(command: &str) -> Option<String> {
    if !needs_quoting(command) {
        return Some(command.to_string());
    }
    let words = shlex_split(command)?;
    words.into_iter().find(|w| !is_assignment(w)) // FOO=bar cmd
}

/// Where `program` is, as git would find it from the work tree.
pub fn resolve_program(program: &str, cwd: &Path) -> Option<PathBuf> {
    if program.contains('/') || (cfg!(windows) && program.contains('\\')) {
        let path = cwd.join(git::expand_user(Path::new(program)));
        let mut candidates = vec![path.clone()];
        if cfg!(windows) {
            let mut exe = path.into_os_string();
            exe.push(".exe");
            candidates.push(PathBuf::from(exe));
        }
        return candidates.into_iter().find(|c| is_executable(c));
    }
    which(program)
}

fn shown(value: &str) -> String {
    match value {
        "unset" => "-filter".to_string(),
        "unspecified" => value.to_string(),
        _ => format!("filter={value}"),
    }
}

/// Quick checks for `check --require-filter`.
pub fn driver_problems(cwd: &Path, attributes: &Attributes) -> Result<Vec<String>, Error> {
    let at = At::dir(cwd);
    let mut problems = Vec::new();
    let values = git::config_values(&format!("{}.clean", git::SECTION), at)?;
    match values.last() {
        None => problems.push(format!("no filter.{}.clean command is configured", git::DRIVER)),
        Some(last) => {
            let found = command_program(&last.value).and_then(|p| resolve_program(&p, cwd));
            if found.is_none() {
                problems
                    .push(format!("the filter command's program cannot be found: {}", last.value));
            }
        }
    }
    let required = git::config_get(&format!("{}.required", git::SECTION), at)?;
    if git::parse_bool(required.as_deref()) != Some(true) {
        problems.push(format!("filter.{}.required is not true", git::DRIVER));
    }
    let value = attributes.get(&b".env"[..]).map(String::as_str);
    // `.env -filter` is a deliberate exemption (dotenvx, committed defaults)
    // as long as other .env files are still filtered.
    let exempt = value == Some("unset")
        && attributes.get(&b".env.local"[..]).map(String::as_str) == Some(git::DRIVER);
    if let Some(value) = value {
        if value != git::DRIVER && !exempt {
            problems.push(format!(
                ".env is not assigned filter={} (it is {})",
                git::DRIVER,
                shown(value)
            ));
        }
    }
    Ok(problems)
}

/// What to run about attributes that select the filter with no driver,
/// depending on where they come from (`repo` None: --global).
fn half_install_advice(repo: Option<&Repo>) -> Result<String, Error> {
    let Some(repo) = repo else {
        return Ok("Run `dotenv-stripout install --global` (or `dotenv-stripout uninstall --global` to remove the attributes).".into());
    };
    let default =
        "Run `dotenv-stripout install` (or `dotenv-stripout uninstall` to remove the attributes)."
            .to_string();
    if has_block(read_file(&git::local_attributes_path(repo)?)?.as_deref()) {
        return Ok(default);
    }
    if has_block(read_file(&git::shared_attributes_path(repo))?.as_deref()) {
        return Ok("The attributes come from this repository's .gitattributes: run `dotenv-stripout install` to define the driver.".into());
    }
    let global_path = git::global_attributes_path(Some(&repo.toplevel))?;
    if has_block(read_file(&global_path)?.as_deref()) {
        return Ok(format!(
            "The attributes come from your global attributes file {}: run `dotenv-stripout install --global` (or `dotenv-stripout uninstall --global` to remove them).",
            global_path.display()
        ));
    }
    Ok(default)
}

#[derive(Default)]
struct Report {
    lines: Vec<String>,
    warnings: Vec<String>,
    problems: Vec<String>,
}

pub fn diagnose(global_scope: bool) -> Result<Diagnosis, Error> {
    git::require_version()?;
    let mut report = Report::default();
    if global_scope {
        let outside = Outside::new()?;
        let scratch = outside.path.join("repo");
        let init = [
            git::os_string("init"),
            "-q".into(),
            "--template=".into(),
            scratch.clone().into_os_string(),
        ];
        git::run(&init, git::At { cwd: None, outside: Some(&outside) }, None)?;
        diagnose_in(&scratch, outside.at_dir(&scratch), None, &mut report)?;
    } else {
        let repo = git::require_repo()?;
        report.lines.push(format!("repository: {}", repo.toplevel.display()));
        diagnose_in(&repo.toplevel, At::dir(&repo.toplevel), Some(&repo), &mut report)?;
    }
    Ok(Diagnosis {
        protected: report.problems.is_empty(),
        lines: report.lines,
        warnings: report.warnings,
        problems: report.problems,
    })
}

/// Fill in the diagnosis for a repository, or (`repo` None) for the global
/// configuration seen from a scratch repository at `cwd`.
fn diagnose_in(cwd: &Path, at: At, repo: Option<&Repo>, report: &mut Report) -> Result<(), Error> {
    let global_scope = repo.is_none();
    let rerun =
        if global_scope { "dotenv-stripout install --global" } else { "dotenv-stripout install" };
    let probe_paths: Vec<Vec<u8>> = check::PROBE_PATHS.iter().map(|p| p.to_vec()).collect();
    let attributes = git::check_attr(&probe_paths, at, &[])?;
    let attribute = |p: &[u8]| attributes.get(p).map(String::as_str);
    let assigned: Vec<&[u8]> =
        check::PROBE_PATHS.iter().copied().filter(|p| attribute(p) == Some(git::DRIVER)).collect();
    let mut values = git::config_values(&format!("{}.clean", git::SECTION), at)?;
    if global_scope {
        values.retain(|v| matches!(v.scope.as_str(), "global" | "system" | "command"));
    }
    if values.is_empty() && !assigned.is_empty() {
        report.problems.push(format!(
            "CRITICAL: half-installed: attributes select the {} filter, but no filter driver is defined, so git commits .env files unfiltered. {}",
            git::DRIVER,
            half_install_advice(repo)?
        ));
        return Ok(());
    }
    if values.is_empty() {
        report.problems.push(format!("not installed: run `{rerun}`"));
        return Ok(());
    }
    check_command(cwd, &values, report);
    if let Some(process) = git::config_get(&format!("{}.process", git::SECTION), at)? {
        report.warnings.push(format!(
            "filter.{}.process is set ({process}); git runs it instead of the clean command",
            git::DRIVER
        ));
    }
    let required = git::config_get(&format!("{}.required", git::SECTION), at)?;
    if git::parse_bool(required.as_deref()) == Some(true) {
        report.lines.push("required: true".into());
    } else {
        report.problems.push(format!(
            "filter.{}.required is not true: if the filter fails, git commits the file unfiltered. Run `{rerun}`.",
            git::DRIVER
        ));
    }
    for path in check::PROBE_PATHS {
        let name = String::from_utf8_lossy(path);
        let value = attribute(path).unwrap_or("unspecified");
        if value == git::DRIVER {
            continue;
        }
        if value == "unset" && !assigned.is_empty() {
            // a deliberate exemption
            report.warnings.push(format!(
                "{name} is exempt (-filter): git commits it as it is, values included"
            ));
            continue;
        }
        report.problems.push(format!(
            "{name} is not assigned filter={} (it is {}): run `{rerun}`",
            git::DRIVER,
            shown(value)
        ));
    }
    if !assigned.is_empty() {
        let names: Vec<String> =
            assigned.iter().map(|p| String::from_utf8_lossy(p).into_owned()).collect();
        report.lines.push(format!("attributes: {} -> filter={}", names.join(", "), git::DRIVER));
    }
    match probe(at)? {
        None => report.lines.push("probe: K=v is committed as K=".into()),
        Some(result) => report.problems.push(format!("probe failed: {result}")),
    }
    Ok(())
}

fn normcase(path: &Path) -> String {
    let text = git::path_string(path);
    if cfg!(windows) {
        text.replace('/', "\\").to_lowercase()
    } else {
        text
    }
}

fn under(path: &Path, root: Option<&Path>) -> bool {
    let Some(root) = root.filter(|r| !r.as_os_str().is_empty()) else {
        return false;
    };
    let path = normcase(&realpath(path));
    let root = normcase(&realpath(root));
    let separator = std::path::MAIN_SEPARATOR;
    path == root || path.starts_with(&format!("{}{separator}", root.trim_end_matches(separator)))
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name).map(PathBuf::from)
}

fn is_versioned_cache(part: &str) -> bool {
    let rest = part.strip_prefix("archive-v").or_else(|| part.strip_prefix("builds-v"));
    // Python's `$` also matches before a final newline.
    let rest = rest.map(|r| r.strip_suffix('\n').unwrap_or(r));
    matches!(rest, Some(digits) if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()))
}

/// Why `path` may disappear, or None if it looks stable. The path itself is
/// judged, not its symlink target: a stable symlink is the fix.
pub fn temporary_location(path: &Path) -> Option<&'static str> {
    let normal = git::path_string(path).replace('\\', "/");
    let parts: Vec<String> =
        normal.split('/').filter(|p| !p.is_empty()).map(str::to_lowercase).collect();
    let has = |name: &str| parts.iter().any(|p| p == name);
    if normal.contains("/nix/store/") {
        return Some("the Nix store, which changes with every rebuild");
    }
    if has("_npx") {
        return Some("npx's cache");
    }
    let versioned_cache = parts.iter().any(|p| is_versioned_cache(p));
    if (versioned_cache && (has("uv") || has(".cache") || has("cache")))
        || under(path, env_path("UV_CACHE_DIR").as_deref())
    {
        return Some(
            "uv's cache (a uvx or `uv run --with` environment, deleted by `uv cache clean`)",
        );
    }
    if let Some(at) = parts.iter().position(|p| p == "pipx") {
        let after = &parts[at..];
        let before = &parts[..at];
        if after.iter().any(|p| p == ".cache")
            || before.iter().any(|p| p == ".cache" || p == "caches")
        {
            return Some("pipx's cache (a `pipx run` environment)");
        }
    }
    let versioned = has("shims") || has("installs");
    if has("mise") && versioned {
        return Some("a mise shim or versioned install");
    }
    if (has(".asdf") || under(path, env_path("ASDF_DATA_DIR").as_deref())) && versioned {
        return Some("an asdf shim or versioned install");
    }
    if has(".pyenv") && has("shims") {
        return Some("a pyenv shim");
    }
    if has("cellar") {
        return Some("a versioned Homebrew Cellar directory");
    }
    let mut roots: Vec<Option<PathBuf>> = vec![Some(env::temp_dir())];
    roots.extend(["TMPDIR", "TEMP", "TMP"].iter().map(|n| env_path(n)));
    if !cfg!(windows) {
        roots.push(Some(PathBuf::from("/tmp")));
        roots.push(Some(PathBuf::from("/var/tmp")));
    }
    if roots.iter().any(|root| under(path, root.as_deref())) {
        return Some("a temporary directory");
    }
    None
}

fn check_command(cwd: &Path, values: &[git::ConfigValue], report: &mut Report) {
    let Some(effective) = values.last() else {
        return;
    };
    report.lines.push(format!(
        "filter command: {}  ({} config, {})",
        effective.value, effective.scope, effective.origin
    ));
    if matches!(effective.scope.as_str(), "local" | "worktree")
        && values.iter().any(|v| v.scope == "global")
    {
        report.warnings.push(format!(
            "this repository's own filter command overrides your global one: {}",
            effective.value
        ));
    }
    let program = command_program(&effective.value).filter(|p| !p.is_empty());
    let found = program.as_deref().and_then(|p| resolve_program(p, cwd));
    let (Some(program), Some(found)) = (program.as_deref(), found) else {
        report.problems.push(format!(
            "the filter command's program cannot be found: {} (recorded on another machine, or uninstalled?)",
            program.as_deref().unwrap_or(&effective.value)
        ));
        return;
    };
    let judged = if Path::new(program).is_absolute() { PathBuf::from(program) } else { found };
    if let Some(reason) = temporary_location(&judged) {
        report.warnings.push(format!(
            "the filter command is in {reason}; it may disappear. Reinstall from a permanent install (e.g. `uv tool install dotenv-stripout`)."
        ));
    }
}

pub fn status(global_scope: bool) -> Result<ExitCode, Error> {
    let diagnosis = diagnose(global_scope)?;
    let which = if global_scope { "global: all repositories" } else { "this repository" };
    emit_out(&format!("dotenv-stripout status ({which})"));
    for line in &diagnosis.lines {
        emit_out(&format!("  {line}"));
    }
    for warning in &diagnosis.warnings {
        warn(warning, &[]);
    }
    for problem in &diagnosis.problems {
        if problem.starts_with("CRITICAL") {
            emit_err(problem);
        } else {
            emit_err(&format!("problem: {problem}"));
        }
    }
    emit_out(if diagnosis.protected { "protected" } else { "NOT protected" });
    Ok(if diagnosis.protected { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn current_block() -> Vec<u8> {
        git::block_lines().iter().map(|line| format!("{line}\n")).collect::<String>().into_bytes()
    }

    #[test]
    fn writes_the_block_in_place_or_at_the_end() {
        let block = current_block();
        let with = |before: &[u8]| [before, &block].concat();
        let cases: Vec<(Option<&[u8]>, Vec<u8>)> = vec![
            (None, block.clone()),
            (Some(b""), block.clone()),
            (Some(b"*.png binary\n"), with(b"*.png binary\n\n")),
            (Some(b"*.png binary"), with(b"*.png binary\n\n")),
            (Some(b"*.png binary\n\n"), with(b"*.png binary\n\n")),
            (
                Some(b"a\n\n# >>> dotenv-stripout (managed) >>>\n*.env filter=dotenvstripout\n# <<< dotenv-stripout <<<\nsecret.env -filter\n"),
                [with(b"a\n\n"), b"secret.env -filter\n".to_vec()].concat(),
            ),
            (
                Some(b"a\n\n# >>> dotenv-stripout (managed) >>>\n*.env filter=dotenvstripout\nb\n"),
                [with(b"a\n\n"), b"b\n".to_vec()].concat(),
            ),
        ];
        for (before, after) in cases {
            assert_eq!(with_block(before), after);
            assert!(has_current_block(Some(&after)));
        }
        let crlf = with_block(Some(b"*.png binary\r\n"));
        let expected = String::from_utf8(with(b"*.png binary\n\n")).unwrap().replace('\n', "\r\n");
        assert_eq!(crlf, expected.into_bytes());
        assert!(!has_block(Some(b"*.env filter=dotenvstripout\n")) && !has_block(None));
    }

    #[test]
    fn removing_the_block_undoes_writing_it() {
        for content in [&b""[..], b"*.png binary\n", b"a\nb\n", b"x\n\n# comment\n*.txt text\n"] {
            assert_eq!(without_block(&with_block(Some(content))), content);
        }
        assert_eq!(without_block(&with_block(Some(b"no newline"))), b"no newline\n");
    }

    #[test]
    fn finds_the_program_a_command_runs() {
        let cases = [
            ("/usr/local/bin/dotenv-stripout", Some("/usr/local/bin/dotenv-stripout")),
            ("'/Users/John Doe/bin/dotenv-stripout'", Some("/Users/John Doe/bin/dotenv-stripout")),
            ("\"/usr/bin/python3\" -I -m dotenv_stripout clean", Some("/usr/bin/python3")),
            ("FOO=1 dotenv-stripout clean", Some("dotenv-stripout")),
            ("'unterminated", None),
        ];
        for (command, program) in cases {
            assert_eq!(command_program(command).as_deref(), program, "{command}");
        }
        assert_eq!(shlex_split(r#"a\ b "c\"d\e" ''"#).unwrap(), ["a b", "c\"d\\e", ""]);
        assert_eq!(sq_quote("it's!"), "'it'\\''s'\\!''");
    }

    #[test]
    fn spots_temporary_locations() {
        let temporary = [
            ("/home/me/.cache/uv/archive-v0/abc123/bin/dotenv-stripout", "uv"),
            ("C:\\Users\\me\\AppData\\Local\\uv\\cache\\archive-v0\\x\\Scripts\\d.exe", "uv"),
            ("/home/me/.npm/_npx/1a2b/node_modules/.bin/dotenv-stripout", "npx"),
            ("/home/me/.local/pipx/.cache/0123abcd/bin/dotenv-stripout", "pipx"),
            ("/Users/me/Library/Caches/pipx/0123abcd/bin/dotenv-stripout", "pipx"),
            ("/home/me/.local/share/mise/shims/dotenv-stripout", "mise"),
            ("/home/me/.asdf/installs/python/3.12.1/bin/dotenv-stripout", "asdf"),
            ("/home/me/.pyenv/shims/dotenv-stripout", "pyenv"),
            ("/nix/store/abc-dotenv-stripout-0.2.0/bin/dotenv-stripout", "Nix"),
            ("/opt/homebrew/Cellar/dotenv-stripout/0.2.0/bin/dotenv-stripout", "Cellar"),
        ];
        for (path, reason) in temporary {
            let found = temporary_location(Path::new(path));
            assert!(found.is_some_and(|f| f.contains(reason)), "{path}");
        }
        for path in [
            "/usr/local/bin/dotenv-stripout",
            "/home/me/.local/share/uv/tools/dotenv-stripout/bin/dotenv-stripout",
            "/home/me/.local/share/pipx/venvs/dotenv-stripout/bin/dotenv-stripout",
            "/home/me/.nix-profile/bin/dotenv-stripout",
        ] {
            assert_eq!(temporary_location(Path::new(path)), None, "{path}");
        }
    }
}
