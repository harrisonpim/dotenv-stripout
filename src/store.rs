//! Each person's own copy of their `.env` files, kept in the repository's
//! `.git/dotenv-stripout/`, from which a checkout puts their values back.
//! It never leaves the machine: git transfers only objects and refs.

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use dotenv_stripout::strip::strip;

use crate::attributes::private_write;
use crate::git::{self, At};
use crate::Error;

const DIR: &str = "dotenv-stripout";
/// Older copies with values a newer one lacks. No filtered path is named
/// `previous` (they all hold `.env`), so it cannot clash with a saved file.
const PREVIOUS: &str = "previous";

pub struct Store {
    top: PathBuf,
    dir: PathBuf,
}

impl Store {
    /// The store for the work tree at `top`, shared by all its worktrees.
    pub fn find(top: &Path) -> Result<Store, Error> {
        let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        let out = git::run(&args, At::dir(top), None)?.stdout;
        let common = git::os_path(out.strip_suffix(b"\n").unwrap_or(&out));
        Ok(Store { top: top.to_path_buf(), dir: common.join(DIR) })
    }

    /// The same, without running git (which costs a filter more than all
    /// else), as git leaves things for a filter it runs at `top`: GIT_DIR and
    /// GIT_COMMON_DIR if set, else `.git` there, a folder or a `gitdir:` file.
    /// None if `top` holds neither.
    pub fn find_quickly(top: &Path) -> Option<Store> {
        let git_dir = match env::var_os("GIT_DIR") {
            Some(dir) => top.join(dir),
            None => {
                let dot_git = top.join(".git");
                if dot_git.is_dir() {
                    dot_git
                } else {
                    top.join(git::os_path(
                        line(&fs::read(&dot_git).ok()?).strip_prefix(b"gitdir: ")?,
                    ))
                }
            }
        };
        let common = match env::var_os("GIT_COMMON_DIR") {
            Some(dir) => top.join(dir),
            // Linked worktrees and submodules name the shared folder.
            None => match fs::read(git_dir.join("commondir")) {
                Ok(data) => git_dir.join(git::os_path(line(&data))),
                Err(_) => git_dir,
            },
        };
        let common = git::normpath(&common);
        if !common.is_dir() {
            return None;
        }
        Some(Store { top: top.to_path_buf(), dir: common.join(DIR) })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn exists(&self) -> bool {
        self.dir.is_dir()
    }

    pub fn path(&self, pathname: &[u8]) -> PathBuf {
        self.dir.join(file_name(pathname))
    }

    pub fn previous_path(&self, pathname: &[u8]) -> PathBuf {
        self.dir.join(PREVIOUS).join(file_name(pathname))
    }

    /// The saved copy of the working file at `pathname`, if there is one.
    pub fn load(&self, pathname: &[u8]) -> io::Result<Option<Vec<u8>>> {
        match fs::read(self.path(pathname)) {
            Ok(data) => Ok(Some(data)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Save the working file at `pathname`. A copy it replaces that holds
    /// more values is kept as the previous one.
    pub fn save(&self, pathname: &[u8], data: &[u8]) -> io::Result<()> {
        let old = self.load(pathname)?;
        if old.as_deref() == Some(data) {
            return Ok(());
        }
        if let Some(old) = old.filter(|old| values(old) > values(data)) {
            private_write(&self.previous_path(pathname), &old)?;
        }
        private_write(&self.path(pathname), data)
    }

    /// Keep `saved` as the previous copy, for values a checkout could not put
    /// back.
    pub fn keep_previous(&self, pathname: &[u8], saved: &[u8]) -> io::Result<()> {
        private_write(&self.previous_path(pathname), saved)
    }

    /// `path` as shown to people: relative to the work tree, if inside it.
    pub fn shown(&self, path: &Path) -> String {
        path.strip_prefix(&self.top).unwrap_or(path).display().to_string()
    }
}

/// The first line of a file git wrote, without its line ending.
fn line(data: &[u8]) -> &[u8] {
    let first = data.split(|&c| c == b'\n').next().unwrap_or_default();
    first.strip_suffix(b"\r").unwrap_or(first)
}

/// How many assignments in `data` have values.
pub fn values(data: &[u8]) -> usize {
    strip(data).findings.iter().filter(|finding| finding.key.is_some()).count()
}

/// A repository path as one file name: every byte but `[A-Za-z0-9._-]`
/// becomes `%XX`, so `config/.env` is saved as `config%2F.env`.
fn file_name(pathname: &[u8]) -> String {
    let mut name = String::with_capacity(pathname.len());
    for &byte in pathname {
        if byte.is_ascii_alphanumeric() || b"._-".contains(&byte) {
            name.push(byte as char);
        } else {
            name.push_str(&format!("%{byte:02X}"));
        }
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::TempDir;

    fn store(tmp: &TempDir) -> Store {
        Store { top: tmp.join("repo"), dir: tmp.join("repo").join(".git").join(DIR) }
    }

    #[test]
    fn file_names_are_flat_and_unambiguous() {
        assert_eq!(file_name(b".env"), ".env");
        assert_eq!(file_name(b"config/.env.local"), "config%2F.env.local");
        assert_eq!(file_name(b"a%2F.env"), "a%252F.env");
        assert_eq!(file_name("é/.env".as_bytes()), "%C3%A9%2F.env");
    }

    #[test]
    fn saves_and_keeps_a_copy_with_more_values() {
        let tmp = TempDir::new();
        let store = store(&tmp);
        assert_eq!(store.load(b"app/.env").unwrap(), None);
        store.save(b"app/.env", b"A=1\nB=2\n").unwrap();
        store.save(b"app/.env", b"A=1\nB=3\n").unwrap();
        assert!(!store.previous_path(b"app/.env").exists(), "same number of values");
        store.save(b"app/.env", b"A=1\n").unwrap();
        assert_eq!(store.load(b"app/.env").unwrap().unwrap(), b"A=1\n");
        assert_eq!(fs::read(store.previous_path(b"app/.env")).unwrap(), b"A=1\nB=3\n");
        let shown = store.shown(&store.previous_path(b".env"));
        assert_eq!(Path::new(&shown), Path::new(".git/dotenv-stripout/previous/.env"));
    }
}
