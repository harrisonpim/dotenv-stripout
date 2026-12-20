//! status: is the filter effectively installed?

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::attributes::{has_block, read_file, realpath};
use crate::check::{self, display_path, Attributes};
use crate::git::{self, At, Outside, Repo};
use crate::install::{
    is_executable, needs_quoting, probe, probe_checkout, which, PROCESS_ARGUMENT,
};
use crate::store::{self, Store};
use crate::{emit_err, emit_out, warn, Error};

pub struct Diagnosis {
    pub protected: bool,
    pub lines: Vec<String>,
    pub warnings: Vec<String>,
    pub problems: Vec<String>,
}

/// Split words as a POSIX shell would (quotes and backslashes; no comments).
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

pub fn shown(value: &str) -> String {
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
    let mut processes = git::config_values(&format!("{}.process", git::SECTION), at)?;
    if global_scope {
        processes.retain(|v| matches!(v.scope.as_str(), "global" | "system" | "command"));
    }
    // git runs the process when there is one; the clean command is then only
    // for clients that don't speak its protocol.
    match processes.last() {
        Some(process) if process.value.trim_end().ends_with(PROCESS_ARGUMENT) => {
            check_command(cwd, &processes, "filter process", report);
            report.lines.push(format!(
                "clean command, for other clients: {}",
                values[values.len() - 1].value
            ));
            report_restore(repo, report)?;
        }
        Some(process) => {
            check_command(cwd, &values, "filter command", report);
            report.warnings.push(format!(
                "filter.{}.process is set ({}); git runs it instead of the clean command",
                git::DRIVER,
                process.value
            ));
        }
        None => {
            check_command(cwd, &values, "filter command", report);
            report.lines.push(format!(
                "restore: off (git writes the committed template over your .env files; `{rerun}` turns it on)"
            ));
        }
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
    if let Some(result) = probe_checkout(at)? {
        report.problems.push(format!("probe failed: {result}"));
    }
    Ok(())
}

/// Where values are saved, and which files have values not saved yet.
fn report_restore(repo: Option<&Repo>, report: &mut Report) -> Result<(), Error> {
    let Some(repo) = repo else {
        report
            .lines
            .push("restore: on (each repository saves values in .git/dotenv-stripout/)".into());
        return Ok(());
    };
    let store = Store::find(&repo.toplevel)?;
    report.lines.push(format!("restore: on (values saved in {})", store.shown(store.dir())));
    let unsaved = unsaved_files(repo, &store)?;
    if !unsaved.is_empty() {
        let paths: Vec<String> =
            unsaved.iter().map(|p| format!("\n    {}", display_path(p))).collect();
        report.warnings.push(format!(
            "these files have changes that are not saved yet, so a pull or checkout could undo them; run `git add` on them to save them (it stages no values):{}",
            paths.concat()
        ));
    }
    Ok(())
}

/// Tracked .env files with values that differ from their saved copy. git
/// saves a file only when it runs the filter on it, and `git status` doesn't.
fn unsaved_files(repo: &Repo, store: &Store) -> Result<Vec<Vec<u8>>, Error> {
    let top = &repo.toplevel;
    let pathspecs: Vec<String> = check::ENV_PATHSPECS.iter().map(|s| s.to_string()).collect();
    let paths: Vec<Vec<u8>> = check::list_index(top, &pathspecs)?
        .into_iter()
        .filter(|e| e.stage == 0 && check::REGULAR_MODES.contains(&e.mode.as_str()))
        .map(|e| e.path)
        .collect();
    let attributes = git::check_attr(&paths, At::dir(top), &[])?;
    Ok(paths
        .into_iter()
        .filter(|path| attributes.get(path).map(String::as_str) == Some(git::DRIVER))
        .filter(|path| {
            let Ok(file) = fs::read(top.join(git::os_path(path))) else { return false };
            store::values(&file) > 0 && store.load(path).ok().flatten().as_deref() != Some(&file)
        })
        .collect())
}

fn normcase(path: &Path) -> String {
    let text = git::path_string(path);
    if cfg!(windows) {
        text.replace('/', "\\").to_lowercase()
    } else {
        text
    }
}

/// Is `path` inside `root`? Directories are resolved (macOS's `/var` is a link
/// to `/private/var`), but not a final symlink: the path is judged as written.
fn under(path: &Path, root: Option<&Path>) -> bool {
    let Some(root) = root.filter(|r| !r.as_os_str().is_empty()) else {
        return false;
    };
    let path = match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => realpath(dir).join(name),
        _ => realpath(path),
    };
    let path = normcase(&path);
    let root = normcase(&realpath(root));
    let separator = std::path::MAIN_SEPARATOR;
    path == root || path.starts_with(&format!("{}{separator}", root.trim_end_matches(separator)))
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name).map(PathBuf::from)
}

fn is_versioned_cache(part: &str) -> bool {
    let rest = part.strip_prefix("archive-v").or_else(|| part.strip_prefix("builds-v"));
    // A trailing newline is allowed.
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

/// Check the command git runs, named by `label` ("filter command").
fn check_command(cwd: &Path, values: &[git::ConfigValue], label: &str, report: &mut Report) {
    let Some(effective) = values.last() else {
        return;
    };
    report.lines.push(format!(
        "{label}: {}  ({} config, {})",
        effective.value, effective.scope, effective.origin
    ));
    if matches!(effective.scope.as_str(), "local" | "worktree")
        && values.iter().any(|v| v.scope == "global")
    {
        report.warnings.push(format!(
            "this repository's own {label} overrides your global one: {}",
            effective.value
        ));
    }
    let program = command_program(&effective.value).filter(|p| !p.is_empty());
    let found = program.as_deref().and_then(|p| resolve_program(p, cwd));
    let (Some(program), Some(found)) = (program.as_deref(), found) else {
        report.problems.push(format!(
            "the {label}'s program cannot be found: {} (recorded on another machine, or uninstalled?)",
            program.as_deref().unwrap_or(&effective.value)
        ));
        return;
    };
    let judged = if Path::new(program).is_absolute() { PathBuf::from(program) } else { found };
    if let Some(reason) = temporary_location(&judged) {
        report.warnings.push(format!(
            "the {label} is in {reason}; it may disappear. Reinstall from a permanent install (e.g. `uv tool install dotenv-stripout`)."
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
    use crate::git::testing::in_sandbox;
    use crate::install::sq_quote;

    #[test]
    fn finds_the_program_a_command_runs() {
        let cases = [
            ("/usr/local/bin/dotenv-stripout", Some("/usr/local/bin/dotenv-stripout")),
            ("dotenv-stripout", Some("dotenv-stripout")),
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
            ("/home/me/.cache/uv/builds-v0/.tmpXYZ/bin/dotenv-stripout", "uv"),
            ("C:\\Users\\me\\AppData\\Local\\uv\\cache\\archive-v0\\x\\Scripts\\d.exe", "uv"),
            ("/home/me/.npm/_npx/1a2b/node_modules/.bin/dotenv-stripout", "npx"),
            (
                "C:\\Users\\me\\AppData\\Local\\npm-cache\\_npx\\1a\\node_modules\\.bin\\d.cmd",
                "npx",
            ),
            ("/home/me/.local/pipx/.cache/0123abcd/bin/dotenv-stripout", "pipx"),
            ("/home/me/.cache/pipx/0123abcd/bin/dotenv-stripout", "pipx"),
            ("/Users/me/Library/Caches/pipx/0123abcd/bin/dotenv-stripout", "pipx"),
            ("C:\\Users\\me\\AppData\\Local\\pipx\\pipx\\.cache\\0a1b\\Scripts\\d.exe", "pipx"),
            ("/home/me/.local/share/mise/shims/dotenv-stripout", "mise"),
            ("/home/me/.local/share/mise/installs/python/3.12.1/bin/dotenv-stripout", "mise"),
            ("C:\\Users\\me\\AppData\\Local\\mise\\shims\\d.exe", "mise"),
            ("/home/me/.asdf/shims/dotenv-stripout", "asdf"),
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
            "/opt/homebrew/bin/dotenv-stripout",
            "/home/me/.local/bin/dotenv-stripout",
            "/home/me/.local/share/uv/tools/dotenv-stripout/bin/dotenv-stripout",
            "/home/me/.local/share/pipx/venvs/dotenv-stripout/bin/dotenv-stripout",
            "/home/me/project/.venv/bin/dotenv-stripout",
            "/home/me/.nix-profile/bin/dotenv-stripout",
        ] {
            assert_eq!(temporary_location(Path::new(path)), None, "{path}");
        }
        if cfg!(unix) {
            let path = Path::new("/tmp/x/bin/dotenv-stripout");
            assert_eq!(temporary_location(path), Some("a temporary directory"));
        }
    }

    #[test]
    fn honours_cache_and_temp_variables() {
        in_sandbox("status::tests::honours_cache_and_temp_variables", |_| {
            // Roots outside the real temp dir, so only the variables can match.
            let cached = Path::new("/dotenv-stripout-cache/x/bin/d");
            assert_eq!(temporary_location(cached), None);
            env::set_var("UV_CACHE_DIR", "/dotenv-stripout-cache");
            assert!(temporary_location(cached).is_some_and(|f| f.contains("uv")));

            let temp = Path::new("/dotenv-stripout-temp/bin/d");
            assert_eq!(temporary_location(temp), None);
            env::set_var("TMPDIR", "/dotenv-stripout-temp");
            assert_eq!(temporary_location(temp), Some("a temporary directory"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn judges_a_symlink_where_it_is() {
        use std::fs;
        in_sandbox("status::tests::judges_a_symlink_where_it_is", |sandbox| {
            let (temp, stable) = (sandbox.root.join("temp"), sandbox.root.join("stable"));
            fs::create_dir_all(temp.join("bin")).unwrap();
            fs::create_dir(&stable).unwrap();
            fs::write(stable.join("d"), "").unwrap();
            std::os::unix::fs::symlink(stable.join("d"), temp.join("bin/d")).unwrap();
            env::set_var("TMPDIR", &temp);
            let found = temporary_location(&temp.join("bin/d"));
            assert_eq!(found, Some("a temporary directory"));
        });
    }
}
