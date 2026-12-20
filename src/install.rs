//! install and uninstall: wire the filter into git safely.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::attributes::{
    atomic_write, has_block, has_current_block, read_file, realpath, trim, with_block,
    without_block,
};
use crate::check::{self, display_path};
use crate::git::{self, At, Outside, Repo};
use crate::status::shown;
use crate::store::Store;
use crate::{emit_err, emit_out, warn, Error};

pub const BARE_COMMAND: &str = "dotenv-stripout";
/// Set by the npm launcher to this binary's path inside node_modules, one that
/// stays valid across upgrades, so git runs the binary rather than node.
const SELF_VAR: &str = "DOTENV_STRIPOUT_SELF";
const DRIVER_KEYS: &[&str] = &["clean", "smudge", "required", "process"];
/// Appended to the recorded command for `filter.dotenvstripout.process`.
pub const PROCESS_ARGUMENT: &str = "filter-process";
// git runs a filter command through sh if it holds any of these
// (run-command.c); otherwise it execs it directly.
const GIT_SHELL_META: &str = "|&;<>()$`\\\"' \t\n*?[#~=%";
const DOTENVX_MARKER: &[u8] = b"DOTENV_PUBLIC_KEY";
const NOT_A_REPO: &str = "not inside a git work tree (run this in a repository, or use --global)";

type Section = HashMap<String, Vec<String>>;

struct FileWrite {
    path: PathBuf,
    old: Option<Vec<u8>>,
    new: Vec<u8>,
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

pub fn is_executable(path: &Path) -> bool {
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
#[allow(unsafe_code)]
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

/// The clean command to record: CMD as given, the bare name, or an absolute
/// path: the one the npm launcher passed, else the executable on PATH, else
/// this one.
pub fn choose_command(command: Option<&str>, portable: bool) -> Result<String, Error> {
    if let Some(command) = command {
        // Blank also covers the separators \x1c to \x1f.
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
    let launched = env::var_os(SELF_VAR).map(PathBuf::from).filter(|p| is_executable(p));
    let path = launched.or_else(|| which(BARE_COMMAND)).or_else(|| env::current_exe().ok());
    match path {
        Some(path) => Ok(quote_if_needed(&git::path_string(&git::abspath(&path)))),
        None => Err(Error::env(
            "cannot find the `dotenv-stripout` executable to record as the filter command; pass --command CMD with a command that runs it",
        )),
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
pub fn probe(at: At) -> Result<Option<String>, Error> {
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

/// None if git checks the probe file out through the filter unchanged, else
/// what went wrong. Needs a repository, for the probe's blob.
pub fn probe_checkout(at: At) -> Result<Option<String>, Error> {
    let args = ["hash-object", "-w", "--no-filters", "--stdin"];
    let written = git::try_run(&args, at, Some(b"K=\n"))?;
    if !written.status.success() {
        return Ok(Some(git::describe_failure(&args, &written)));
    }
    let sha = git::decode(trim(&written.stdout));
    let path = format!("--path={}", git::PROBE_PATH);
    let shown = git::try_run(&["cat-file", "--filters", &path, &sha], at, None)?;
    if !shown.status.success() {
        let message = git::decode(&shown.stderr).trim().to_string();
        return Ok(Some(format!("git could not check a file out through the filter ({message})")));
    }
    if shown.stdout != b"K=\n" {
        return Ok(Some("checking out the probe file did not give it back unchanged".into()));
    }
    Ok(None)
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
    /// Define the filter process, which saves and puts back values.
    pub restore: bool,
    pub if_repo: bool,
    pub dry_run: bool,
}

pub fn install(options: &InstallOptions) -> Result<(), Error> {
    if options.dry_run {
        emit_out("dry run: nothing will be changed");
    }
    let Ok(repo) = find_repo_for_install(options.scope, options.if_repo)? else {
        return Ok(());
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
    let process = format!("{recorded} {PROCESS_ARGUMENT}");
    let mut desired = vec![("clean", recorded.as_str()), ("smudge", "cat"), ("required", "true")];
    if options.restore {
        desired.push(("process", &process));
    }
    let config_changes: Vec<(&str, &str)> =
        desired.into_iter().filter(|(k, v)| values(&before, k) != [v.to_string()]).collect();
    let removals: Vec<&str> = ["process"]
        .into_iter()
        .filter(|k| !options.restore && !values(&before, k).is_empty())
        .collect();
    let change = write.filter(|w| w.old.as_deref() != Some(w.new.as_slice()));

    if options.dry_run {
        preview(repo, scope, driver_only, &config_changes, &removals, change.as_ref())?;
        return Ok(());
    }

    apply(flag, cwd, &before, &config_changes, &removals, change.as_ref())?;
    let problem = match repo {
        Some(repo) if scope != Scope::Global => {
            let at = At::dir(&repo.toplevel);
            match probe(at)? {
                None => probe_checkout(at)?,
                problem => problem,
            }
        }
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

    if !config_changes.is_empty() || !removals.is_empty() || change.is_some() {
        emit_out(&format!("installed dotenv-stripout {}", scope.describe(driver_only)));
        if let Some(change) = &change {
            emit_out(&format!("  attributes: {}", change.path.display()));
        }
    } else {
        emit_out(&format!("dotenv-stripout is already installed {}", scope.describe(driver_only)));
    }
    emit_out(&format!("  filter command: {recorded}"));
    emit_out("  self-test passed: K=v is committed as K=");
    if !options.restore {
        emit_out(
            "  restore: off (--no-restore): git writes the committed template over your .env files",
        );
    } else if let Some(repo) = repo.filter(|_| scope != Scope::Global) {
        let store = Store::find(&repo.toplevel)?;
        emit_out(&format!(
            "  restore: on: your .env files are saved in {} when staged, and your values put back when git checks them out",
            store.shown(store.dir())
        ));
    } else {
        emit_out("  restore: on: each repository saves your .env files in .git/dotenv-stripout/ when staged, and puts your values back when git checks them out");
    }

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
    removals: &[&str],
    change: Option<&FileWrite>,
) -> Result<(), Error> {
    let place = if scope == Scope::Global { "global" } else { "local" };
    for (key, value) in config_changes {
        emit_out(&format!("would set {}.{key} = {value} ({place} config)", git::SECTION));
    }
    for key in removals {
        emit_out(&format!("would unset {}.{key} ({place} config)", git::SECTION));
    }
    if let Some(change) = change {
        let verb = if change.old.is_some() { "update" } else { "create" };
        emit_out(&format!("would {verb} {} with the dotenv-stripout block", change.path.display()));
    }
    if config_changes.is_empty() && removals.is_empty() && change.is_none() {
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
    removals: &[&str],
    change: Option<&FileWrite>,
) -> Result<(), Error> {
    let written = (|| -> Result<(), Error> {
        for (key, value) in config_changes {
            let name = format!("{}.{key}", git::SECTION);
            git::run(&["config", flag, "--replace-all", &name, value], At::maybe(cwd), None)?;
        }
        for key in removals {
            let name = format!("{}.{key}", git::SECTION);
            git::run(&["config", flag, "--unset-all", &name], At::maybe(cwd), None)?;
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
    matches!(value, None | Some("unspecified" | "set"))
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
                return note_saved_values(repo);
            }
        }
    }
    if !removed_block {
        emit_out(&format!("nothing to uninstall {}", scope.describe(false)));
    }
    note_saved_values(repo)
}

/// Saved values outlive the filter: say where, so they can be deleted.
fn note_saved_values(repo: Option<&Repo>) -> Result<(), Error> {
    let Some(repo) = repo else { return Ok(()) };
    let store = Store::find(&repo.toplevel)?;
    if store.exists() {
        emit_out(&format!(
            "your saved .env files are still in {}; delete it to forget those values",
            store.shown(store.dir())
        ));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_commands_as_git_would_need() {
        let cases = [
            ("/usr/local/bin/dotenv-stripout", "/usr/local/bin/dotenv-stripout"),
            ("C:/Users/me/bin/dotenv-stripout.exe", "C:/Users/me/bin/dotenv-stripout.exe"),
            ("/Users/John Doe/bin/x", "'/Users/John Doe/bin/x'"),
            ("/home/o'brien/bin/x", r"'/home/o'\''brien/bin/x'"),
            ("/opt/a$b/x", "'/opt/a$b/x'"),
            ("/opt/a~b/x", "'/opt/a~b/x'"),
            ("/opt/a=b/x", "'/opt/a=b/x'"),
            ("/opt/a%b/x", "'/opt/a%b/x'"),
            ("/opt/a#b/x", "'/opt/a#b/x'"),
            ("/opt/wow!/x", "/opt/wow!/x"), // `!` alone is not a git metacharacter
            ("/opt/wow! x/y", r"'/opt/wow'\!' x/y'"),
        ];
        for (text, quoted) in cases {
            assert_eq!(quote_if_needed(text), quoted, "{text}");
        }
    }

    #[test]
    fn every_git_metacharacter_forces_quoting() {
        for c in "|&;<>()$`\\\"' \t\n*?[#~=%".chars() {
            assert!(needs_quoting(&format!("/a{c}b")), "{c:?}");
        }
        assert!(!needs_quoting("/opt/homebrew/bin/dotenv-stripout"));
    }

    #[cfg(unix)]
    #[test]
    fn quoted_commands_round_trip_through_sh() {
        for text in ["/Users/John Doe/x", "/a'b/c", "/a!b c", "/a$HOME`x`/c", "/a\\b c"] {
            let script = format!("printf %s {}", sq_quote(text));
            let output = std::process::Command::new("sh").args(["-c", &script]).output().unwrap();
            assert_eq!(output.stdout, text.as_bytes());
        }
    }

    #[test]
    fn records_a_given_command_verbatim_or_the_bare_name() {
        assert_eq!(choose_command(Some("/x/y --flag"), false).unwrap(), "/x/y --flag");
        for blank in ["", "  ", "\t\n", "\x1c"] {
            assert!(matches!(choose_command(Some(blank), false), Err(Error::Refused(_))));
        }
        assert_eq!(choose_command(None, true).unwrap(), BARE_COMMAND);
    }

    #[cfg(unix)]
    fn script(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "#!/bin/sh\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn records_the_executable_found_on_path() {
        use crate::git::testing::in_sandbox;
        in_sandbox("install::tests::records_the_executable_found_on_path", |sandbox| {
            let recorded = |dir: &Path| {
                env::set_var("PATH", dir);
                choose_command(None, false).unwrap()
            };
            let shown = |path: &Path| quote_if_needed(&git::path_string(path));
            let plain = sandbox.root.join("bin");
            let spaced = sandbox.root.join("John Doe").join("bin");
            for dir in [&plain, &spaced] {
                script(&dir.join(BARE_COMMAND));
                assert_eq!(recorded(dir), shown(&dir.join(BARE_COMMAND)));
            }
            assert!(recorded(&spaced).starts_with('\''));

            // a symlink is recorded as is, not resolved
            let link = sandbox.root.join("links").join(BARE_COMMAND);
            fs::create_dir(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(plain.join(BARE_COMMAND), &link).unwrap();
            assert_eq!(recorded(link.parent().unwrap()), shown(&link));

            // with none on PATH, the running executable
            let running = git::abspath(&env::current_exe().unwrap());
            assert_eq!(recorded(&sandbox.root.join("empty")), shown(&running));

            // the npm launcher's path wins over PATH, if it is executable
            let launched = sandbox.root.join("node_modules").join(BARE_COMMAND);
            env::set_var(SELF_VAR, &launched);
            assert_eq!(recorded(&plain), shown(&plain.join(BARE_COMMAND)));
            script(&launched);
            assert_eq!(recorded(&plain), shown(&launched));
        });
    }
}
