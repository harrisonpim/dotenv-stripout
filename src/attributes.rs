//! The managed attribute block, and reading and writing attribute files safely.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::git;
use crate::Error;

fn block() -> Vec<Vec<u8>> {
    git::block_lines().into_iter().map(String::into_bytes).collect()
}

pub fn trim(line: &[u8]) -> &[u8] {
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
    // canonicalize gives \\?\C:\... on Windows; show the plain C:\... form.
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
    let folder = target.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    fs::create_dir_all(&folder)?;
    let existing = fs::metadata(&target).ok().map(|m| m.permissions());
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (temp, mut file) = create_temp(&folder, &name, false)?;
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

/// Replace a file that holds secrets: owner-only on Unix, in folders created
/// owner-only, through a temp file and a rename. Not synced, to keep the
/// filter fast: the working file still holds what is written.
pub fn private_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let folder = path.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&folder)?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (temp, mut file) = create_temp(&folder, &name, true)?;
    let written = file.write_all(data).and_then(|()| {
        drop(file);
        fs::rename(&temp, path)
    });
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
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
    cfg!(unix) && matches!(error.raw_os_error(), Some(45 | 95 | 22))
}

/// A new temp file in `folder`; owner-only on Unix if `private`.
fn create_temp(folder: &Path, name: &str, private: bool) -> std::io::Result<(PathBuf, fs::File)> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut attempt = 0;
    loop {
        let temp = folder.join(format!(".{name}.{}.tmp", git::unique_suffix(attempt)));
        match options.open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::TempDir;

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
        assert_eq!(with_block(Some(&crlf)), crlf);
        assert!(has_block(Some(&block)) && has_block(Some(&with(b"*.png binary\n\n"))));
        assert!(!has_block(Some(b"*.env filter=dotenvstripout\n")) && !has_block(None));
    }

    #[test]
    fn removing_the_block_undoes_writing_it() {
        for content in [&b""[..], b"*.png binary\n", b"a\nb\n", b"x\n\n# comment\n*.txt text\n"] {
            assert_eq!(without_block(&with_block(Some(content))), content);
        }
        assert_eq!(without_block(&with_block(Some(b"no newline"))), b"no newline\n");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_follows_symlinks_and_keeps_the_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = TempDir::new();
        let target = tmp.join("dotfiles").join("attributes");
        fs::create_dir(target.parent().unwrap()).unwrap();
        fs::write(&target, "old\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        let link = tmp.join("config").join("git").join("attributes");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&target, &link).unwrap();

        atomic_write(&link, b"new\n").unwrap();
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"new\n");
        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o7777, 0o640);
        let names: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["attributes"]); // no temp file left
    }

    #[cfg(unix)]
    #[test]
    fn private_write_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new();
        let path = tmp.join("store").join("previous").join(".env");
        private_write(&path, b"A=1\n").unwrap();
        private_write(&path, b"A=2\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"A=2\n");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(&tmp.join("store")), 0o700);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn atomic_write_creates_parent_directories() {
        let tmp = TempDir::new();
        let path = tmp.join("a").join("b").join("attributes");
        atomic_write(&path, b"x\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"x\n");
    }
}
