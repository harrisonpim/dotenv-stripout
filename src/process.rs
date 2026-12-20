//! The filter as one process per git command, over git's long-running filter
//! protocol (gitattributes(5), "Long Running Filter Process"). It cleans as
//! `clean` does, saving the working file, and smudges by putting the saved
//! values back.

use std::env;
use std::fs;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use dotenv_stripout::restore::restore;
use dotenv_stripout::strip::strip;

use crate::check::display_path;
use crate::store::Store;
use crate::{emit_err, git, report_notices, say, MAX_INPUT};

/// The most data one pkt-line carries.
const MAX_PACKET: usize = 65516;

pub fn run() -> ExitCode {
    let mut input = BufReader::new(io::stdin().lock());
    let mut output = BufWriter::new(io::stdout().lock());
    match serve(&mut input, &mut output, &mut Filter::new()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            say(&format!("filter protocol: {error}"));
            ExitCode::from(3)
        }
    }
}

fn serve(input: &mut impl Read, output: &mut impl Write, filter: &mut Filter) -> io::Result<()> {
    handshake(input, output)?;
    while let Some(request) = read_list(input)? {
        let content = read_content(input)?;
        let reply = match (field(&request, "command"), content) {
            (_, None) => Err(format!("input is larger than {} MiB", MAX_INPUT >> 20)),
            (Some(b"clean"), Some(data)) => Ok(filter.clean(pathname(&request), &data)),
            (Some(b"smudge"), Some(data)) => Ok(filter.smudge(pathname(&request), data)),
            (command, _) => Err(format!(
                "unknown command {}",
                String::from_utf8_lossy(command.unwrap_or_default())
            )),
        };
        match reply {
            Ok(data) => {
                write_text(output, "status=success")?;
                flush(output)?;
                for chunk in data.chunks(MAX_PACKET) {
                    write_packet(output, chunk)?;
                }
                flush(output)?;
                flush(output)?; // the status stays success
            }
            Err(message) => {
                say(&format!(
                    "{}: {message}; refusing to filter it",
                    display_path(pathname(&request))
                ));
                write_text(output, "status=error")?;
                flush(output)?;
            }
        }
        output.flush()?;
    }
    Ok(())
}

// --- the filter --------------------------------------------------------------

/// What the process keeps between files: the store, found on first use.
struct Filter {
    store: Option<Option<Store>>,
    /// Off in CI, where a job may write secrets into .env: they must not end
    /// up in .git/, which caches and uploaded workspaces can carry off.
    saving: bool,
}

impl Filter {
    fn new() -> Self {
        let ci = env::var("CI").unwrap_or_default();
        Filter { store: None, saving: matches!(ci.to_lowercase().as_str(), "" | "0" | "false") }
    }

    fn store(&mut self) -> Option<&Store> {
        self.store
            .get_or_insert_with(|| {
                // git runs filters at the top of the work tree.
                let found = env::current_dir().map_err(|e| git::strerror(&e)).and_then(|top| {
                    Store::find_quickly(&top)
                        .map_or_else(|| Store::find(&top), Ok)
                        .map_err(|e| e.to_string())
                });
                found
                    .map_err(|error| warning(&format!("values are not saved or put back: {error}")))
                    .ok()
            })
            .as_ref()
    }

    /// Strip, and save the working file if it holds values. Only the file
    /// itself is saved: `hash-object --path`, the install probe and merges
    /// clean other content under its name.
    fn clean(&mut self, pathname: &[u8], data: &[u8]) -> Vec<u8> {
        let result = strip(data);
        report_notices(Some(&display_path(pathname)), &result.notices);
        let worth_saving = !result.findings.is_empty() && self.saving;
        if worth_saving && fs::read(local(pathname)).is_ok_and(|file| file == data) {
            if let Some(store) = self.store() {
                if let Err(error) = store.save(pathname, data) {
                    let error = git::strerror(&error);
                    warning(&format!("{}: values not saved: {error}", display_path(pathname)));
                }
            }
        }
        result.output
    }

    /// Put the saved values back. A checkout deletes the old file before it
    /// asks, while `git archive` and `cat-file --filters` leave it: so a path
    /// that still exists gets the template, and values stay out of archives.
    fn smudge(&mut self, pathname: &[u8], blob: Vec<u8>) -> Vec<u8> {
        if fs::symlink_metadata(local(pathname)).is_ok() {
            return blob;
        }
        let Some(store) = self.store() else { return blob };
        let saved = match store.load(pathname) {
            Ok(Some(saved)) => saved,
            Ok(None) => return blob,
            Err(error) => {
                let error = git::strerror(&error);
                warning(&format!("{}: values not put back: {error}", display_path(pathname)));
                return blob;
            }
        };
        let restored = restore(&blob, &saved);
        let path = display_path(pathname);
        if !restored.new_keys.is_empty() {
            let (keys, verb) = match restored.new_keys.len() {
                1 => ("new key", "has"),
                _ => ("new keys", "have"),
            };
            say(&format!("{path}: {keys} {} {verb} no value yet", restored.new_keys.join(", ")));
        }
        if restored.skipped > 0 {
            let count = match restored.skipped {
                1 => "1 saved value".to_string(),
                n => format!("{n} saved values"),
            };
            match store.keep_previous(pathname, &saved) {
                Ok(()) => warning(&format!(
                    "{path}: couldn't put back {count}; your previous file is at {}",
                    store.shown(&store.previous_path(pathname))
                )),
                Err(error) => warning(&format!(
                    "{path}: couldn't put back {count}, or copy your previous file ({}); it is still at {}",
                    git::strerror(&error),
                    store.shown(&store.path(pathname))
                )),
            }
        }
        restored.output
    }
}

fn warning(text: &str) {
    emit_err(&format!("dotenv-stripout: warning: {text}"));
}

/// A path git names, relative to the top of the work tree, where we run.
fn local(pathname: &[u8]) -> PathBuf {
    git::os_path(pathname)
}

// --- pkt-lines ---------------------------------------------------------------

enum Packet {
    Data(Vec<u8>),
    Flush,
    End,
}

fn read_packet(input: &mut impl Read) -> io::Result<Packet> {
    let mut head = [0u8; 4];
    let mut got = 0;
    while got < head.len() {
        match input.read(&mut head[got..])? {
            0 if got == 0 => return Ok(Packet::End),
            0 => return Err(invalid("truncated packet")),
            n => got += n,
        }
    }
    let len = std::str::from_utf8(&head)
        .ok()
        .and_then(|hex| usize::from_str_radix(hex, 16).ok())
        .ok_or_else(|| invalid("bad packet length"))?;
    match len {
        0 => Ok(Packet::Flush),
        1..=4 => Err(invalid("bad packet length")),
        _ => {
            let mut data = vec![0; len - 4];
            input.read_exact(&mut data)?;
            Ok(Packet::Data(data))
        }
    }
}

/// Text packets up to a flush, without their newlines; None when git is done.
fn read_list(input: &mut impl Read) -> io::Result<Option<Vec<Vec<u8>>>> {
    let mut list = Vec::new();
    loop {
        match read_packet(input)? {
            Packet::Data(mut data) => {
                if data.last() == Some(&b'\n') {
                    data.pop();
                }
                list.push(data);
            }
            Packet::Flush => return Ok(Some(list)),
            Packet::End if list.is_empty() => return Ok(None),
            Packet::End => return Err(invalid("unexpected end of input")),
        }
    }
}

/// The content up to a flush, or None (read and dropped) if it is too large.
fn read_content(input: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut content = Some(Vec::new());
    loop {
        match read_packet(input)? {
            Packet::Data(data) => {
                if let Some(buffer) = &mut content {
                    buffer.extend_from_slice(&data);
                    if buffer.len() > MAX_INPUT {
                        content = None;
                    }
                }
            }
            Packet::Flush => return Ok(content),
            Packet::End => return Err(invalid("unexpected end of input")),
        }
    }
}

/// The value of `key=value` in a list.
fn field<'a>(list: &'a [Vec<u8>], key: &str) -> Option<&'a [u8]> {
    list.iter().find_map(|item| item.strip_prefix(key.as_bytes())?.strip_prefix(b"="))
}

fn pathname(request: &[Vec<u8>]) -> &[u8] {
    field(request, "pathname").unwrap_or_default()
}

fn write_packet(output: &mut impl Write, data: &[u8]) -> io::Result<()> {
    write!(output, "{:04x}", data.len() + 4)?;
    output.write_all(data)
}

fn write_text(output: &mut impl Write, text: &str) -> io::Result<()> {
    write_packet(output, format!("{text}\n").as_bytes())
}

fn flush(output: &mut impl Write) -> io::Result<()> {
    output.write_all(b"0000")
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

/// Greet git and agree on clean and smudge.
fn handshake(input: &mut impl Read, output: &mut impl Write) -> io::Result<()> {
    let hello = read_list(input)?.unwrap_or_default();
    if !hello.iter().any(|item| item == b"git-filter-client")
        || !hello.iter().any(|item| item == b"version=2")
    {
        return Err(invalid("git did not offer filter protocol version 2"));
    }
    write_text(output, "git-filter-server")?;
    write_text(output, "version=2")?;
    flush(output)?;
    output.flush()?;
    let offered = read_list(input)?.unwrap_or_default();
    for capability in ["capability=clean", "capability=smudge"] {
        if offered.iter().any(|item| item == capability.as_bytes()) {
            write_text(output, capability)?;
        }
    }
    flush(output)?;
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(text: &str) -> Vec<u8> {
        let mut out = Vec::new();
        write_text(&mut out, text).unwrap();
        out
    }

    fn session(requests: &[(&str, &[u8])]) -> Vec<u8> {
        let mut input = Vec::new();
        for text in ["git-filter-client", "version=2"] {
            input.extend(packet(text));
        }
        input.extend(b"0000");
        for text in ["capability=clean", "capability=smudge", "capability=delay"] {
            input.extend(packet(text));
        }
        input.extend(b"0000");
        for (command, content) in requests {
            input.extend(packet(&format!("command={command}")));
            input.extend(packet("pathname=no/such/dir/.env"));
            input.extend(b"0000");
            for chunk in content.chunks(MAX_PACKET) {
                write_packet(&mut input, chunk).unwrap();
            }
            input.extend(b"0000");
        }
        input
    }

    fn run_session(input: &[u8]) -> Vec<u8> {
        let mut output = Vec::new();
        let mut filter = Filter { store: Some(None), saving: false };
        serve(&mut &input[..], &mut output, &mut filter).unwrap();
        output
    }

    #[test]
    fn speaks_the_protocol() {
        let big = [b"A=1\n".as_slice(), &b"#".repeat(70_000), b"\n"].concat();
        let output =
            run_session(&session(&[("clean", b"A=1\n"), ("smudge", b"A=\n"), ("clean", &big)]));
        let mut expected = Vec::new();
        for text in ["git-filter-server", "version=2"] {
            expected.extend(packet(text));
        }
        expected.extend(b"0000");
        expected.extend(packet("capability=clean"));
        expected.extend(packet("capability=smudge"));
        expected.extend(b"0000");
        for content in [b"A=\n".to_vec(), b"A=\n".to_vec(), strip(&big).output] {
            expected.extend(packet("status=success"));
            expected.extend(b"0000");
            for chunk in content.chunks(MAX_PACKET) {
                write_packet(&mut expected, chunk).unwrap();
            }
            expected.extend(b"00000000");
        }
        assert_eq!(output.escape_ascii().to_string(), expected.escape_ascii().to_string());
    }

    #[test]
    fn empty_content_and_an_unknown_command() {
        let output = run_session(&session(&[("clean", b""), ("frob", b"x")]));
        let tail = [packet("status=success"), b"00000000".to_vec(), b"0000".to_vec()].concat();
        let tail = [tail, packet("status=error"), b"0000".to_vec()].concat();
        assert!(output.ends_with(&tail), "{}", output.escape_ascii());
    }

    #[test]
    fn rejects_garbage() {
        let mut output = Vec::new();
        let mut filter = Filter { store: Some(None), saving: false };
        assert!(serve(&mut &b"zzzz"[..], &mut output, &mut filter).is_err());
        assert!(serve(&mut &packet("hello")[..], &mut output, &mut filter).is_err());
    }
}
