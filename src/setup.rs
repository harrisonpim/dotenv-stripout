//! Is the filter set up here? The quick checks `check` and the overview
//! make, and the command locations that `install` warns may disappear.

use std::env;
use std::path::{Path, PathBuf};

use crate::attributes::realpath;
use crate::check::{Attributes, PROBE_PATHS};
use crate::git::{self, At};
use crate::install::{is_executable, needs_quoting, which};
use crate::Error;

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

/// What stops `git add` stripping .env files in this work tree, whose
/// .gitattributes may not be staged yet.
pub fn problems_here(top: &Path) -> Result<Vec<String>, Error> {
    let paths: Vec<Vec<u8>> = PROBE_PATHS.iter().map(|p| p.to_vec()).collect();
    let attributes = git::check_attr(&paths, At::dir(top), &[])?;
    driver_problems(top, &attributes)
}

/// What stops the filter working, given the attributes of `PROBE_PATHS`.
pub fn driver_problems(cwd: &Path, attributes: &Attributes) -> Result<Vec<String>, Error> {
    let at = At::dir(cwd);
    let mut problems = Vec::new();
    let values = git::config_values(&format!("{}.clean", git::SECTION), at)?;
    match values.last() {
        None => problems.push(format!("no filter.{}.clean command is configured", git::DRIVER)),
        Some(last) => {
            let found = command_program(last).and_then(|p| resolve_program(&p, cwd));
            if found.is_none() {
                problems.push(format!("the filter command's program cannot be found: {last}"));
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
        in_sandbox("setup::tests::honours_cache_and_temp_variables", |_| {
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
        in_sandbox("setup::tests::judges_a_symlink_where_it_is", |sandbox| {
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
