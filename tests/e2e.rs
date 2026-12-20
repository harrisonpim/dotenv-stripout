//! End-to-end tests with real git in sandboxed repositories.
//!
//! POSIX only, as before: they rely on symlinks, permission bits, sh hooks and
//! POSIX paths.
#![cfg(unix)]

mod common;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

use common::{assert_has, assert_lacks, mkdir, read, write, Output, Sandbox, BIN};

const DOTENV: &str = "K=v\nTOKEN=hunter2-very-secret\n\
    PEM=\"-----BEGIN X-----\nabchunter2-very-secret\n-----END X-----\"\n\
    # OLD=hunter2-very-secret\n";
const STRIPPED: &str = "K=\nTOKEN=\nPEM=\n# OLD=\n";
const BLOCK_BEGIN: &str = "# >>> dotenv-stripout (managed) >>>";
const BLOCK: &str = "# >>> dotenv-stripout (managed) >>>
*.env filter=dotenvstripout
*.env.* filter=dotenvstripout
*.env.example -filter
*.env.sample -filter
*.env.template -filter
*.env.*.example -filter
*.env.*.sample -filter
*.env.*.template -filter
*.env.dist -filter
*.env.defaults -filter
example.env -filter
sample.env -filter
template.env -filter
*.env.vault -filter
*.enc.env -filter
*.sops.env -filter
*.env.ts -filter
*.env.js -filter
*.env.mjs -filter
*.env.cjs -filter
*.env.tsx -filter
*.env.mts -filter
*.env.cts -filter
*.env.py -filter
*.env.rb -filter
*.env.php -filter
*.env.go -filter
*.env.rs -filter
*.env.java -filter
*.env.kt -filter
# <<< dotenv-stripout <<<
";

#[track_caller]
fn no_secret(proc: &Output) {
    assert_lacks(&proc.out(), "hunter2");
    assert_lacks(&proc.err(), "hunter2");
}

fn install(sandbox: &Sandbox, cwd: &Path, args: &[&str]) -> Output {
    let proc = sandbox.cli(cwd, &["install"]).args(args).run();
    no_secret(&proc);
    proc
}

fn staged_blob(sandbox: &Sandbox, repo: &Path, path: &str) -> Vec<u8> {
    sandbox.git(repo, &["cat-file", "-p", &format!(":{path}")]).ok().stdout
}

/// Stage `content` at `path` without any filter, as a teammate without the
/// driver would.
fn stage_raw(sandbox: &Sandbox, repo: &Path, path: &str, content: &str) {
    write(&repo.join(path), content);
    sandbox.git(repo, &["add", "--", path]).ok();
}

fn local_config(sandbox: &Sandbox, repo: &Path, key: &str) -> String {
    sandbox.out(repo, &["config", "--local", key])
}

fn info_attributes(repo: &Path) -> PathBuf {
    repo.join(".git").join("info").join("attributes")
}

fn ends_with_block(path: &Path) -> bool {
    read(path).ends_with(BLOCK.as_bytes())
}

fn lacks_block(path: &Path) -> bool {
    !path.exists() || !String::from_utf8_lossy(&read(path)).contains(BLOCK_BEGIN)
}

fn append(path: &Path, data: &str) {
    let mut file = OpenOptions::new().append(true).open(path).expect("open to append");
    file.write_all(data.as_bytes()).expect("append");
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
}

/// A `dotenv-stripout` in `dir`: the binary under test, hard-linked or copied
/// (status would judge a symlink by where its target lives).
fn binary_in(dir: PathBuf) -> PathBuf {
    let path = mkdir(dir).join("dotenv-stripout");
    if fs::hard_link(BIN, &path).is_err() {
        fs::copy(BIN, &path).expect("copy the binary");
    }
    path
}

/// False when running as root, which ignores permission bits.
fn permissions_enforced(sandbox: &Sandbox) -> bool {
    let dir = mkdir(sandbox.root.join("read-only"));
    chmod(&dir, 0o555);
    let enforced = fs::write(dir.join("probe"), "").is_err();
    chmod(&dir, 0o755);
    if !enforced {
        eprintln!("skipped: permission bits are not enforced (root?)");
    }
    enforced
}

// --- install modes -------------------------------------------------------------

#[test]
fn repository_path_with_line_separator_characters() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("sep\x1cdir\x0bx");
    sandbox.cli(&repo, &["install", "--portable"]).ok();
    sandbox.cli(&repo, &["status"]).ok();
}

#[test]
fn global_status_survives_an_unusable_tmpdir() {
    let sandbox = Sandbox::new();
    let proc = sandbox
        .cli(&sandbox.root, &["status", "--global"])
        .env("TMPDIR", sandbox.root.join("missing"))
        .run();
    proc.assert_exit(1);
    assert_has(&proc.err(), "not installed");
}

#[test]
fn local_install_strips_on_add_and_commit() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    write(&repo.join(".env"), DOTENV);
    let proc = install(&sandbox, &repo, &["--portable"]);
    proc.assert_exit(0);
    assert_has(&proc.out(), "self-test passed");

    assert_eq!(local_config(&sandbox, &repo, "filter.dotenvstripout.clean"), "dotenv-stripout");
    assert_eq!(local_config(&sandbox, &repo, "filter.dotenvstripout.smudge"), "cat");
    assert_eq!(local_config(&sandbox, &repo, "filter.dotenvstripout.required"), "true");
    assert!(ends_with_block(&info_attributes(&repo)));
    assert!(!repo.join(".gitattributes").exists());
    assert!(!sandbox.global_config.exists());

    sandbox.commit(&repo, &[".env"]);
    assert_eq!(staged_blob(&sandbox, &repo, ".env"), STRIPPED.as_bytes());
    assert_eq!(sandbox.git(&repo, &["show", "HEAD:.env"]).ok().stdout, STRIPPED.as_bytes());
    assert_eq!(read(&repo.join(".env")), DOTENV.as_bytes()); // the working tree keeps values
    assert_eq!(sandbox.out(&repo, &["status", "--porcelain"]), "");
}

#[test]
fn global_install_applies_to_new_repositories() {
    let sandbox = Sandbox::new();
    let outside = mkdir(sandbox.root.join("outside"));
    install(&sandbox, &outside, &["--global", "--portable"]).assert_exit(0);
    let config = String::from_utf8(read(&sandbox.global_config)).unwrap();
    assert_has(&config, "[filter \"dotenvstripout\"]");
    assert_has(&config, "required = true");
    assert_eq!(read(&sandbox.xdg_attributes), BLOCK.as_bytes());

    let repo = sandbox.init_repo("repo");
    write(&repo.join(".env.local"), DOTENV);
    write(&repo.join(".env.example"), "EXAMPLE=kept\n");
    sandbox.commit(&repo, &[]);
    assert_eq!(staged_blob(&sandbox, &repo, ".env.local"), STRIPPED.as_bytes());
    assert_eq!(staged_blob(&sandbox, &repo, ".env.example"), b"EXAMPLE=kept\n");
    sandbox.cli(&repo, &["status"]).ok();
    let status = sandbox.cli(&outside, &["status", "--global"]).ok();
    assert_has(&status.out(), "protected");
}

#[test]
fn shared_install_writes_gitattributes() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    write(&repo.join(".gitattributes"), "*.png binary\n");
    sandbox.commit(&repo, &[]);
    install(&sandbox, &repo, &["--shared", "--portable"]).assert_exit(0);
    assert_eq!(read(&repo.join(".gitattributes")), format!("*.png binary\n\n{BLOCK}").as_bytes());
    assert!(lacks_block(&info_attributes(&repo)));
    assert_eq!(local_config(&sandbox, &repo, "filter.dotenvstripout.clean"), "dotenv-stripout");
    write(&repo.join("sub").join("prod.env"), DOTENV);
    sandbox.git(&repo, &["add", "sub/prod.env"]).ok();
    assert_eq!(staged_blob(&sandbox, &repo, "sub/prod.env"), STRIPPED.as_bytes());
}

#[test]
fn install_is_idempotent() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    let attributes = info_attributes(&repo);
    install(&sandbox, &repo, &["--portable"]).assert_exit(0);
    let first = read(&attributes);
    let config = read(&repo.join(".git").join("config"));
    let proc = install(&sandbox, &repo, &["--portable"]);
    proc.assert_exit(0);
    assert_has(&proc.out(), "already installed");
    assert_eq!(read(&attributes), first);
    assert_eq!(read(&repo.join(".git").join("config")), config);
}

#[test]
fn dry_run_advice_is_a_step_for_after_installing() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    write(&repo.join(".env"), DOTENV);
    sandbox.commit(&repo, &[]);
    let proc = install(&sandbox, &repo, &["--portable", "--dry-run"]);
    proc.assert_exit(0);
    assert_has(
        &proc.err(),
        "After installing, re-stage them stripped with (your working-tree files are not \
         changed):\n    git add --renormalize -- .env",
    );
    let proc = install(&sandbox, &repo, &["--portable"]);
    proc.assert_exit(0);
    assert_has(&proc.err(), "  Re-stage them stripped (your");
}

#[test]
fn dry_run_changes_nothing() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    let config = read(&repo.join(".git").join("config"));
    let proc = install(&sandbox, &repo, &["--portable", "--dry-run"]);
    proc.assert_exit(0);
    assert_has(&proc.out(), "would set filter.dotenvstripout.clean = dotenv-stripout");
    assert_has(&proc.out(), "would create");
    assert_eq!(read(&repo.join(".git").join("config")), config);
    assert!(!info_attributes(&repo).exists());
    install(&sandbox, &repo, &["--global", "--portable", "--dry-run"]).assert_exit(0);
    assert!(!sandbox.global_config.exists());
    assert!(!sandbox.xdg_attributes.exists());
}

#[test]
fn if_repo_outside_a_work_tree_exits_0() {
    let sandbox = Sandbox::new();
    let outside = mkdir(sandbox.root.join("outside"));
    let proc = install(&sandbox, &outside, &["--shared", "--if-repo", "--portable"]);
    proc.assert_exit(0);
    assert_has(&proc.out(), "not inside a git work tree");
    assert!(!sandbox.global_config.exists());
    // without --if-repo it is an environment error
    install(&sandbox, &outside, &["--portable"]).assert_exit(3);
}

#[test]
fn if_repo_without_git_exits_0() {
    let sandbox = Sandbox::new();
    let empty = mkdir(sandbox.root.join("empty-path"));
    let proc = sandbox.cli(&sandbox.root, &["install", "--if-repo"]).env("PATH", &empty).ok();
    assert_has(&proc.out(), "git is not installed");
    sandbox.cli(&sandbox.root, &["install"]).env("PATH", &empty).run().assert_exit(3);
}

#[test]
fn shared_if_repo_never_rewrites_gitattributes() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    write(&repo.join(".gitattributes"), "*.png binary\n");
    sandbox.commit(&repo, &[]);
    let proc = install(&sandbox, &repo, &["--shared", "--if-repo", "--portable"]);
    proc.assert_exit(0);
    assert_eq!(read(&repo.join(".gitattributes")), b"*.png binary\n");
    assert_has(&proc.err(), "lacks the current dotenv-stripout block");
    assert!(ends_with_block(&info_attributes(&repo)));
    assert_eq!(local_config(&sandbox, &repo, "filter.dotenvstripout.required"), "true");
    write(&repo.join(".env"), DOTENV);
    sandbox.git(&repo, &["add", ".env"]).ok();
    assert_eq!(staged_blob(&sandbox, &repo, ".env"), STRIPPED.as_bytes());
}

#[test]
fn shared_if_repo_verifies_a_current_gitattributes() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    write(&repo.join(".gitattributes"), BLOCK);
    sandbox.commit(&repo, &[]);
    let proc = install(&sandbox, &repo, &["--shared", "--if-repo", "--portable"]);
    proc.assert_exit(0);
    assert_has(&proc.out(), "has the current dotenv-stripout block");
    assert_eq!(read(&repo.join(".gitattributes")), BLOCK.as_bytes());
    assert!(lacks_block(&info_attributes(&repo)));
    sandbox.cli(&repo, &["status"]).ok();
}

/// A repository installed with --shared whose .gitattributes (with
/// `exemption` after the block) is committed.
fn shared_origin(sandbox: &Sandbox, exemption: &str) -> PathBuf {
    let origin = sandbox.init_repo("origin");
    write(&origin.join("README"), "x");
    sandbox.commit(&origin, &[]);
    install(sandbox, &origin, &["--shared", "--portable"]).assert_exit(0);
    append(&origin.join(".gitattributes"), exemption);
    write(&origin.join("config").join("defaults.env"), "B=2\n");
    sandbox.git(&origin, &["add", "-A"]).ok();
    sandbox.git(&origin, &["commit", "-q", "--no-verify", "-m", "shared"]).ok();
    origin
}

fn clone(sandbox: &Sandbox, origin: &Path, args: &[&str]) -> PathBuf {
    let clone = sandbox.root.join("clone");
    sandbox.git(&sandbox.root, &["clone", "-q"]).args(args).arg(origin).arg(&clone).ok();
    clone
}

#[test]
fn plain_install_in_a_clone_of_a_shared_repo_defines_only_the_driver() {
    let sandbox = Sandbox::new();
    let origin = shared_origin(&sandbox, "config/defaults.env -filter\n");
    let clone = clone(&sandbox, &origin, &[]);
    let proc = install(&sandbox, &clone, &["--portable"]);
    proc.assert_exit(0);
    assert_has(&proc.out(), "only defines the filter driver");
    assert_has(&proc.out(), "the filter driver only");
    assert!(lacks_block(&info_attributes(&clone)));
    assert_eq!(local_config(&sandbox, &clone, "filter.dotenvstripout.required"), "true");
    // the team's exemption still works, and .env files are still stripped
    write(&clone.join("config").join("defaults.env"), "B=3\n");
    write(&clone.join(".env"), DOTENV);
    sandbox.git(&clone, &["add", "-A"]).ok();
    assert_eq!(staged_blob(&sandbox, &clone, "config/defaults.env"), b"B=3\n");
    assert_eq!(staged_blob(&sandbox, &clone, ".env"), STRIPPED.as_bytes());
    sandbox.cli(&clone, &["status"]).ok();
    // idempotent
    let proc = install(&sandbox, &clone, &["--portable"]);
    proc.assert_exit(0);
    assert_has(&proc.out(), "already installed");
}

#[test]
fn explicit_local_install_keeps_writing_the_local_block() {
    let sandbox = Sandbox::new();
    let origin = shared_origin(&sandbox, "config/defaults.env -filter\n");
    let clone = clone(&sandbox, &origin, &[]);
    let proc = install(&sandbox, &clone, &["--local", "--portable"]);
    proc.assert_exit(0);
    assert_lacks(&proc.out(), "only defines the filter driver");
    assert!(ends_with_block(&info_attributes(&clone)));
}

#[test]
fn plain_install_ignores_an_uncommitted_or_outdated_gitattributes_block() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    write(&repo.join("README"), "x");
    sandbox.commit(&repo, &[]);
    write(&repo.join(".gitattributes"), BLOCK); // not committed
    let proc = install(&sandbox, &repo, &["--portable"]);
    proc.assert_exit(0);
    assert_lacks(&proc.out(), "only defines the filter driver");
    assert!(ends_with_block(&info_attributes(&repo)));
}

// --- git's language and ownership checks ---------------------------------------

const GERMAN: &[(&str, &str)] =
    &[("LC_ALL", "de_DE.UTF-8"), ("LANG", "de_DE.UTF-8"), ("LANGUAGE", "de")];

fn has_german_git(sandbox: &Sandbox, outside: &Path) -> bool {
    let proc = sandbox.git(outside, &["rev-parse", "--show-toplevel"]).envs(GERMAN).run();
    let translated = !proc.stderr.is_empty() && !proc.err().contains("not a git repository");
    if !translated {
        eprintln!("skipped: this git has no German translation (or no de_DE locale)");
    }
    translated
}

#[test]
fn translated_git_messages_do_not_matter() {
    let sandbox = Sandbox::new();
    let outside = mkdir(sandbox.root.join("outside"));
    if !has_german_git(&sandbox, &outside) {
        return;
    }
    let german = |cwd: &Path, args: &[&str]| sandbox.cli(cwd, args).envs(GERMAN).run();
    let proc = german(&outside, &["install", "--if-repo", "--portable"]);
    proc.assert_exit(0);
    assert_has(&proc.out(), "not inside a git work tree");
    german(&outside, &["install", "--global", "--portable"]).assert_exit(0);
    german(&outside, &["uninstall", "--global"]).assert_exit(0);
    let proc = german(&outside, &["status"]);
    proc.assert_exit(3);
    assert_has(&proc.err(), "not inside a git work tree");
    // a bare repository has no work tree: check --rev still works there
    let repo = sandbox.init_repo("repo");
    stage_raw(&sandbox, &repo, ".env", DOTENV);
    sandbox.git(&repo, &["commit", "-q", "--no-verify", "-m", "leak"]).ok();
    let bare = sandbox.root.join("bare.git");
    sandbox.git(&sandbox.root, &["clone", "-q", "--bare"]).arg(&repo).arg(&bare).ok();
    let proc = german(&bare, &["check", "--rev", "HEAD"]);
    proc.assert_exit(1);
    assert_has(&proc.out(), ".env:2: TOKEN has a value");
}

#[test]
fn if_repo_exits_0_when_git_refuses_the_repository() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    let dubious = ("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");
    if !sandbox.git(&repo, &["status"]).envs(&[dubious]).run().err().contains("dubious") {
        eprintln!("skipped: this git does not simulate dubious ownership");
        return;
    }
    let proc = sandbox.cli(&repo, &["install", "--if-repo", "--portable"]).envs(&[dubious]).ok();
    let err = proc.err();
    let lines: Vec<&str> = err.lines().collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("warning: could not detect a git repository here"), "{err}");
    assert_has(lines[0], "dubious ownership");
    assert!(lines[0].ends_with("not installing (--if-repo)"), "{err}");
    assert_lacks(
        &String::from_utf8_lossy(&read(&repo.join(".git").join("config"))),
        "dotenvstripout",
    );
    // without --if-repo it is an environment error, with git's advice
    let proc = sandbox.cli(&repo, &["install", "--portable"]).envs(&[dubious]).run();
    proc.assert_exit(3);
    assert_has(&proc.err(), "safe.directory");
}

// --- the recorded command ------------------------------------------------------

#[test]
fn default_install_records_the_path_found_on_path() {
    let sandbox = Sandbox::new();
    let link = mkdir(sandbox.root.join("links")).join("dotenv-stripout");
    symlink(binary_in(sandbox.root.join("stable-bin")), &link).unwrap();
    let repo = sandbox.init_repo("repo");
    let path = common::path_with(&[link.parent().unwrap()]);
    sandbox.cli(&repo, &["install"]).env("PATH", path).ok();
    let recorded = local_config(&sandbox, &repo, "filter.dotenvstripout.clean");
    assert_eq!(recorded, link.to_str().unwrap()); // the symlink, not its target
}

#[test]
fn default_install_without_an_executable_on_path() {
    let sandbox = Sandbox::new();
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .expect("git on PATH");
    let only_git = mkdir(sandbox.root.join("only-git"));
    symlink(git, only_git.join("git")).unwrap();
    let repo = sandbox.init_repo("repo");
    sandbox.cli(&repo, &["install"]).env("PATH", &only_git).ok();
    // The binary knows where it is, and records that.
    assert_eq!(sandbox.out(&repo, &["config", "filter.dotenvstripout.clean"]), BIN);
}

#[test]
fn a_temporary_command_is_recorded_and_status_warns() {
    let sandbox = Sandbox::new();
    let tmpdir = sandbox.root.join("tmpdir");
    let launcher = binary_in(tmpdir.join("bin"));
    let repo = sandbox.init_repo("repo");
    let run = |args: &[&str]| {
        sandbox
            .cli(&repo, args)
            .env("TMPDIR", &tmpdir)
            .env("PATH", common::path_with(&[launcher.parent().unwrap()]))
    };
    run(&["install"]).ok();
    let recorded = local_config(&sandbox, &repo, "filter.dotenvstripout.clean");
    assert_eq!(recorded, launcher.to_str().unwrap());
    let process = local_config(&sandbox, &repo, "filter.dotenvstripout.process");
    assert_eq!(process, format!("{} filter-process", launcher.to_str().unwrap()));
    let status = run(&["status"]).ok();
    assert_has(&status.err(), "the filter process is in a temporary directory; it may disappear");
}

#[test]
fn command_with_spaces_is_quoted_and_works() {
    let sandbox = Sandbox::new();
    let launcher = binary_in(sandbox.root.join("my tools"));
    let repo = sandbox.init_repo("repo");
    let command = format!("'{}'", launcher.display());
    install(&sandbox, &repo, &["--command", &command]).assert_exit(0);
    assert_eq!(sandbox.out(&repo, &["config", "filter.dotenvstripout.clean"]), command);
    write(&repo.join(".env"), DOTENV);
    sandbox.git(&repo, &["add", ".env"]).ok();
    assert_eq!(staged_blob(&sandbox, &repo, ".env"), STRIPPED.as_bytes());
}

#[test]
fn failed_self_test_rolls_back() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    let attributes = info_attributes(&repo);
    write(&attributes, "*.png binary\n");
    let config = read(&repo.join(".git").join("config"));
    let proc = install(&sandbox, &repo, &["--command", "cat"]);
    proc.assert_exit(3);
    assert_has(&proc.err(), "self-test failed");
    assert_has(&proc.err(), "rolled back");
    assert_eq!(read(&attributes), b"*.png binary\n");
    let filters = sandbox.git(&repo, &["config", "--local", "--get-regexp", "^filter\\."]).run();
    assert_eq!(filters.stdout, b"");
    let after = read(&repo.join(".git").join("config"));
    assert!(after == config || !String::from_utf8_lossy(&after).contains("dotenvstripout"));
}

#[test]
fn install_names_the_attributes_file_it_cannot_write() {
    let sandbox = Sandbox::new();
    if !permissions_enforced(&sandbox) {
        return;
    }
    let repo = sandbox.init_repo("repo");
    let info = mkdir(repo.join(".git").join("info"));
    chmod(&info, 0o555);
    let proc = install(&sandbox, &repo, &["--portable"]);
    chmod(&info, 0o755);
    proc.assert_exit(3);
    let err = proc.err();
    assert_has(
        &err,
        &format!("cannot write {}: Permission denied", info_attributes(&repo).display()),
    );
    assert_lacks(&err, ".tmp");
    assert_lacks(&err, "rollback was incomplete");
    assert_lacks(
        &String::from_utf8_lossy(&read(&repo.join(".git").join("config"))),
        "dotenvstripout",
    );
}

#[test]
fn uninstall_reports_failures() {
    let sandbox = Sandbox::new();
    if !permissions_enforced(&sandbox) {
        return;
    }
    let repo = sandbox.init_repo("repo");
    install(&sandbox, &repo, &["--portable"]).assert_exit(0);
    let info = repo.join(".git").join("info");
    chmod(&info, 0o555);
    let proc = sandbox.cli(&repo, &["uninstall"]).run();
    chmod(&info, 0o755);
    proc.assert_exit(3);
    assert_has(
        &proc.err(),
        &format!("cannot write {}: Permission denied", info_attributes(&repo).display()),
    );
    // a stale lock makes `git config` fail: say so, do not claim success
    let lock = repo.join(".git").join("config.lock");
    write(&lock, "");
    let proc = sandbox.cli(&repo, &["uninstall"]).run();
    fs::remove_file(&lock).unwrap();
    proc.assert_exit(3);
    assert_has(&proc.out(), "removed the dotenv-stripout block");
    assert_lacks(&proc.out(), "removed the filter driver");
    assert_has(&proc.err(), "git config failed");
    let proc = sandbox.cli(&repo, &["uninstall"]).ok();
    assert_has(&proc.out(), "removed the filter driver");
}

#[test]
fn uninstall_reports_an_unreadable_other_attributes_file() {
    let sandbox = Sandbox::new();
    if !permissions_enforced(&sandbox) {
        return;
    }
    let repo = sandbox.init_repo("repo");
    let shared = repo.join(".gitattributes");
    write(&shared, "");
    chmod(&shared, 0);
    let proc = sandbox.cli(&repo, &["uninstall", "--local"]).run();
    chmod(&shared, 0o644);
    proc.assert_exit(3);
    assert_has(&proc.err(), &format!("cannot read {}: Permission denied", shared.display()));
    assert_lacks(&proc.out(), "nothing to uninstall");
}

// --- fail closed -----------------------------------------------------------------

#[test]
fn missing_filter_program_makes_git_add_fail() {
    let sandbox = Sandbox::new();
    let launcher = binary_in(sandbox.root.join("vanishing"));
    for (name, message) in [
        // sh says why it can't run it, in words that differ by platform.
        ("process", "dotenv-stripout filter-process: "),
        // As a 0.10 install leaves it, with only the clean command.
        ("clean-only", "clean filter 'dotenvstripout' failed"),
    ] {
        let repo = sandbox.init_repo(name);
        install(&sandbox, &repo, &["--command", launcher.to_str().unwrap()]).assert_exit(0);
        if name == "clean-only" {
            sandbox.git(&repo, &["config", "--unset", "filter.dotenvstripout.process"]).ok();
        }
        fs::rename(&launcher, sandbox.root.join("gone")).unwrap();
        write(&repo.join(".env"), DOTENV);
        let proc = sandbox.git(&repo, &["add", ".env"]).run();
        proc.assert_exit(128);
        assert_has(&proc.err(), message);
        assert_eq!(sandbox.git(&repo, &["ls-files"]).ok().stdout, b"");
        let status = sandbox.cli(&repo, &["status"]).run();
        status.assert_exit(1);
        assert_has(&status.err(), "cannot be found");
        fs::rename(sandbox.root.join("gone"), &launcher).unwrap();
    }
}

// --- half installs ---------------------------------------------------------------

/// Attributes, but no driver.
fn half_install() -> String {
    format!("\n{BLOCK}")
}

#[test]
fn half_install_is_reported_and_uninstall_repairs_it() {
    let sandbox = Sandbox::new();
    write(&sandbox.xdg_attributes, half_install());
    let repo = sandbox.init_repo("repo");
    write(&repo.join(".env"), DOTENV);
    // git commits the raw file: no driver is defined
    sandbox.git(&repo, &["add", ".env"]).ok();
    assert_eq!(staged_blob(&sandbox, &repo, ".env"), DOTENV.as_bytes());

    let status = sandbox.cli(&repo, &["status"]).run();
    status.assert_exit(1);
    assert_has(&status.err(), "CRITICAL: half-installed");
    let status = sandbox.cli(&sandbox.root, &["status", "--global"]).run();
    status.assert_exit(1);
    assert_has(&status.err(), "CRITICAL: half-installed");

    sandbox.cli(&sandbox.root, &["uninstall", "--global"]).ok();
    assert_eq!(read(&sandbox.xdg_attributes), b"");
    let status = sandbox.cli(&sandbox.root, &["status", "--global"]).run();
    status.assert_exit(1);
    assert_lacks(&status.err(), "CRITICAL");
    assert_has(&status.err(), "not installed");
    sandbox.cli(&sandbox.root, &["uninstall", "--global"]).ok(); // idempotent
}

#[test]
fn half_install_advice_names_where_the_attributes_come_from() {
    let sandbox = Sandbox::new();
    write(&sandbox.xdg_attributes, half_install());
    let repo = sandbox.init_repo("repo");
    let status = sandbox.cli(&repo, &["status"]).run();
    status.assert_exit(1);
    let err = status.err();
    assert_has(&err, "CRITICAL: half-installed");
    assert_has(&err, "install --global");
    assert_has(&err, "uninstall --global");
    assert_has(&err, sandbox.xdg_attributes.to_str().unwrap());
    write(&sandbox.xdg_attributes, "");
    // a clone of a --shared repository where nobody installed the driver
    let clone = clone(&sandbox, &shared_origin(&sandbox, ""), &[]);
    let status = sandbox.cli(&clone, &["status"]).run();
    status.assert_exit(1);
    let err = status.err();
    assert_has(&err, "CRITICAL: half-installed");
    assert_has(&err, "this repository's .gitattributes");
    assert_lacks(&err, "uninstall");
    // a local block: local advice, as before
    write(&info_attributes(&repo), BLOCK);
    let status = sandbox.cli(&repo, &["status"]).run();
    assert_has(&status.err(), "(or `dotenv-stripout uninstall` to remove the attributes)");
}

#[test]
fn half_install_is_repaired_by_install() {
    let sandbox = Sandbox::new();
    write(&sandbox.xdg_attributes, format!("*.png binary\n{}", half_install()));
    install(&sandbox, &sandbox.root, &["--global", "--portable"]).assert_exit(0);
    assert_eq!(read(&sandbox.xdg_attributes), format!("*.png binary\n\n{BLOCK}").as_bytes());
    let repo = sandbox.init_repo("repo");
    write(&repo.join(".env"), DOTENV);
    sandbox.git(&repo, &["add", ".env"]).ok();
    assert_eq!(staged_blob(&sandbox, &repo, ".env"), STRIPPED.as_bytes());
}

// --- unusual layouts -------------------------------------------------------------

#[test]
fn linked_worktree() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    write(&repo.join("README"), "x");
    sandbox.commit(&repo, &[]);
    let worktree = sandbox.root.join("worktree");
    sandbox.git(&repo, &["worktree", "add", "-q"]).arg(&worktree).ok();
    install(&sandbox, &worktree, &["--portable"]).assert_exit(0);
    assert!(ends_with_block(&info_attributes(&repo)));
    let own = repo.join(".git").join("worktrees").join("worktree").join("info").join("attributes");
    assert!(!own.exists());
    write(&worktree.join(".env"), DOTENV);
    sandbox.git(&worktree, &["add", ".env"]).ok();
    assert_eq!(staged_blob(&sandbox, &worktree, ".env"), STRIPPED.as_bytes());
    sandbox.cli(&worktree, &["status"]).ok();
}

#[test]
fn custom_attributes_file() {
    let sandbox = Sandbox::new();
    let custom = sandbox.home.join("my-attributes");
    write(&custom, "*.png binary\n");
    sandbox
        .git(&sandbox.root, &["config", "--global", "core.attributesFile", "~/my-attributes"])
        .ok();
    install(&sandbox, &sandbox.root, &["--global", "--portable"]).assert_exit(0);
    assert_eq!(read(&custom), format!("*.png binary\n\n{BLOCK}").as_bytes());
    assert!(!sandbox.xdg_attributes.exists());
    let repo = sandbox.init_repo("repo");
    write(&repo.join(".env"), DOTENV);
    sandbox.git(&repo, &["add", ".env"]).ok();
    assert_eq!(staged_blob(&sandbox, &repo, ".env"), STRIPPED.as_bytes());
}

#[test]
fn included_attributes_file_setting() {
    let sandbox = Sandbox::new();
    let included = sandbox.home.join("included.gitconfig");
    write(&included, "[core]\n\tattributesFile = ~/included-attributes\n");
    sandbox.git(&sandbox.root, &["config", "--global", "include.path"]).arg(&included).ok();
    install(&sandbox, &sandbox.root, &["--global", "--portable"]).assert_exit(0);
    assert_eq!(read(&sandbox.home.join("included-attributes")), BLOCK.as_bytes());
    assert!(!sandbox.xdg_attributes.exists());
}

#[test]
fn symlinked_attributes_file_stays_a_symlink() {
    let sandbox = Sandbox::new();
    let target = sandbox.home.join("dotfiles").join("attributes");
    write(&target, "*.png binary\n");
    mkdir(sandbox.xdg_attributes.parent().unwrap().to_path_buf());
    symlink(&target, &sandbox.xdg_attributes).unwrap();
    let is_symlink = |path: &Path| fs::symlink_metadata(path).unwrap().file_type().is_symlink();
    install(&sandbox, &sandbox.root, &["--global", "--portable"]).assert_exit(0);
    assert!(is_symlink(&sandbox.xdg_attributes));
    assert_eq!(read(&target), format!("*.png binary\n\n{BLOCK}").as_bytes());
    sandbox.cli(&sandbox.root, &["uninstall", "--global"]).ok();
    assert!(is_symlink(&sandbox.xdg_attributes));
    assert_eq!(read(&target), b"*.png binary\n");
}

#[test]
fn template_variants_keep_their_values() {
    let templates = [
        ".env.local.example",
        ".env.development.sample",
        "web/.env.production.template",
        ".env.dist",
        ".env.defaults",
        "example.env",
        "sample.env",
        "template.env",
    ];
    let sample = "NEXT_PUBLIC_SITE_URL=http://localhost:3000\nLOG_LEVEL=info\n";
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    for name in templates {
        stage_raw(&sandbox, &repo, name, sample);
    }
    // nothing installed: check (the teammates' hook) passes
    sandbox.cli(&repo, &["check"]).ok();
    sandbox.git(&repo, &["commit", "-q", "--no-verify", "-m", "templates"]).ok();
    let proc = sandbox.cli(&repo, &["install", "--portable"]).ok();
    assert_lacks(&proc.err(), "renormalize");
    assert_lacks(&proc.err(), "HEAD already contains values");
    for name in templates {
        assert!(sandbox.out(&repo, &["check-attr", "filter", name]).ends_with("unset"), "{name}");
        assert_eq!(staged_blob(&sandbox, &repo, name), sample.as_bytes());
    }
    let changed = format!("{sample}NEW=value\n");
    write(&repo.join(".env.local.example"), &changed);
    sandbox.git(&repo, &["add", ".env.local.example"]).ok();
    assert_eq!(staged_blob(&sandbox, &repo, ".env.local.example"), changed.as_bytes());
    sandbox.cli(&repo, &["check"]).ok();
}

const DOTENVX: &str = "#/---[DOTENV_PUBLIC_KEY]---/\nDOTENV_PUBLIC_KEY=\"03abcdef\"\n\
    API_KEY=\"encrypted:BFake==\"\n";

#[test]
fn a_deliberate_env_exemption_is_not_a_missing_install() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    write(&repo.join(".env"), DOTENVX);
    sandbox.commit(&repo, &[]);
    let proc = install(&sandbox, &repo, &["--portable"]);
    proc.assert_exit(0);
    // re-staging would strip the ciphertext, so install does not advise it
    assert_lacks(&proc.err(), "--renormalize");
    let info = info_attributes(&repo);
    append(&info, "/.env -filter\n");
    let status = sandbox.cli(&repo, &["status"]).ok();
    assert_has(&status.err(), ".env is exempt (-filter)");
    assert_has(&status.out(), "protected");
    let changed = format!("{DOTENVX}NEW=\"encrypted:BNew==\"\n");
    write(&repo.join(".env"), &changed);
    sandbox.git(&repo, &["add", ".env"]).ok();
    assert_eq!(staged_blob(&sandbox, &repo, ".env"), changed.as_bytes());
    let proc = sandbox.cli(&repo, &["check", "--require-filter"]).ok();
    assert_lacks(&proc.err(), "filter not installed");
    install(&sandbox, &repo, &["--portable"]).assert_exit(0);
    assert!(read(&info).ends_with(b"/.env -filter\n")); // kept after the block
                                                        // but .env.local must still be filtered
    append(&info, "/.env.local -filter\n");
    let status = sandbox.cli(&repo, &["status"]).run();
    status.assert_exit(1);
    assert_has(
        &status.err(),
        "problem: .env is not assigned filter=dotenvstripout (it is -filter)",
    );
    let proc = sandbox.cli(&repo, &["check", "--require-filter"]).run();
    proc.assert_exit(1);
    assert_has(&proc.err(), ".env is not assigned filter=dotenvstripout (it is -filter)");
}

#[test]
fn install_advises_restaging_values_in_the_index() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    write(&repo.join(".env"), DOTENV);
    write(&repo.join("skipped.env"), DOTENV);
    sandbox.commit(&repo, &[]); // committed with values before the filter existed
    sandbox.git(&repo, &["update-index", "--skip-worktree", "skipped.env"]).ok();
    let proc = install(&sandbox, &repo, &["--portable"]);
    proc.assert_exit(0);
    let err = proc.err();
    assert_has(&err, "git add --renormalize -- .env\n");
    assert_has(&err, "HEAD already contains values");
    assert_has(&err, "rotate those secrets now");
    assert_eq!(staged_blob(&sandbox, &repo, ".env"), DOTENV.as_bytes()); // install never touches the index
    sandbox.git(&repo, &["add", "--renormalize", "--", ".env"]).ok();
    assert_eq!(staged_blob(&sandbox, &repo, ".env"), STRIPPED.as_bytes());
    assert_eq!(read(&repo.join(".env")), DOTENV.as_bytes());
}

#[test]
fn install_names_env_files_the_filter_does_not_reach() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    sandbox.git(&repo, &["config", "core.ignorecase", "false"]).ok();
    write(&repo.join("Prod.ENV"), "K=\n");
    write(&repo.join("x.env"), "K=\n");
    install(&sandbox, &repo, &["--portable"]).assert_exit(0);
    append(&info_attributes(&repo), "/x.env filter=lfs\n");
    let proc = install(&sandbox, &repo, &["--portable"]);
    proc.assert_exit(0);
    assert_has(&proc.out(), "keep their own filter attribute and are not stripped:\n    x.env:");
    assert_has(&proc.out(), "filter=lfs");
    assert_has(&proc.err(), "(letter case?)");
    assert_has(&proc.err(), "    Prod.ENV\n");
}

#[test]
fn commit_with_pathspec_and_autocrlf() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    write(&repo.join("README"), "x");
    sandbox.commit(&repo, &[]);
    install(&sandbox, &repo, &["--portable"]).assert_exit(0);
    sandbox.git(&repo, &["config", "core.autocrlf", "true"]).ok();
    write(&repo.join(".env"), DOTENV.replace('\n', "\r\n"));
    sandbox.git(&repo, &["add", "-N", ".env"]).ok();
    sandbox.git(&repo, &["commit", "-q", "-m", "env", "--", ".env"]).ok();
    assert_eq!(sandbox.git(&repo, &["show", "HEAD:.env"]).ok().stdout, STRIPPED.as_bytes());
}

// --- uninstall -------------------------------------------------------------------

#[test]
fn uninstall_local_and_idempotency() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    let info = info_attributes(&repo);
    write(&info, "*.png binary\n");
    install(&sandbox, &repo, &["--portable"]).assert_exit(0);
    sandbox.cli(&repo, &["uninstall"]).ok();
    assert_eq!(read(&info), b"*.png binary\n");
    assert_lacks(
        &String::from_utf8_lossy(&read(&repo.join(".git").join("config"))),
        "dotenvstripout",
    );
    let proc = sandbox.cli(&repo, &["uninstall"]).ok();
    assert_has(&proc.out(), "nothing to uninstall");
}

#[test]
fn uninstall_shared_keeps_driver_while_local_block_remains() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    install(&sandbox, &repo, &["--portable"]).assert_exit(0);
    install(&sandbox, &repo, &["--shared", "--portable"]).assert_exit(0);
    let proc = sandbox.cli(&repo, &["uninstall", "--shared"]).ok();
    assert!(!repo.join(".gitattributes").exists());
    assert_has(&proc.out(), "kept the local filter driver");
    assert_eq!(sandbox.out(&repo, &["config", "filter.dotenvstripout.clean"]), "dotenv-stripout");
    sandbox.cli(&repo, &["uninstall"]).ok();
    sandbox.git(&repo, &["config", "filter.dotenvstripout.clean"]).run().assert_exit(1);
}

// --- status ----------------------------------------------------------------------

#[test]
fn status_exit_codes() {
    let sandbox = Sandbox::new();
    let outside = mkdir(sandbox.root.join("outside"));
    sandbox.cli(&outside, &["status"]).run().assert_exit(3);
    let repo = sandbox.init_repo("repo");
    let proc = sandbox.cli(&repo, &["status"]).run();
    proc.assert_exit(1);
    assert_has(&proc.err(), "not installed");
    install(&sandbox, &repo, &["--portable"]).assert_exit(0);
    let proc = sandbox.cli(&repo, &["status"]).ok();
    assert_has(&proc.out(), "filter process: dotenv-stripout filter-process  (local config");
    assert_has(&proc.out(), "restore: on (values saved in .git");
    // A 0.10 install has no process.
    sandbox.git(&repo, &["config", "--unset", "filter.dotenvstripout.process"]).ok();
    let proc = sandbox.cli(&repo, &["status"]).ok();
    assert_has(&proc.out(), "filter command: dotenv-stripout  (local config");
    assert_has(&proc.out(), "restore: off");
}

#[test]
fn status_reports_a_local_command_shadowing_the_global_one() {
    let sandbox = Sandbox::new();
    install(&sandbox, &sandbox.root, &["--global", "--portable"]).assert_exit(0);
    sandbox
        .git(&sandbox.root, &["config", "--global", "--unset", "filter.dotenvstripout.process"])
        .ok();
    let repo = sandbox.init_repo("repo");
    sandbox.git(&repo, &["config", "filter.dotenvstripout.clean", "cat"]).ok();
    let proc = sandbox.cli(&repo, &["status"]).run();
    proc.assert_exit(1);
    assert_has(&proc.err(), "overrides your global one");
    assert_has(&proc.err(), "probe failed");

    // With restore on, git runs the global process and ignores the clean command.
    install(&sandbox, &sandbox.root, &["--global", "--portable"]).assert_exit(0);
    let proc = sandbox.cli(&repo, &["status"]).run();
    proc.assert_exit(0);
    assert_has(&proc.out(), "filter process: dotenv-stripout filter-process  (global config");
    assert_has(&proc.out(), "clean command, for other clients: cat");
}

// --- check -----------------------------------------------------------------------

#[test]
fn check_staged_reports_keys_and_lines_never_values() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    stage_raw(&sandbox, &repo, ".env", DOTENV);
    let proc = sandbox.cli(&repo, &["check"]).run();
    no_secret(&proc);
    proc.assert_exit(1);
    assert_eq!(
        proc.out().lines().collect::<Vec<_>>(),
        [
            ".env:1: K has a value",
            ".env:2: TOKEN has a value",
            ".env:3: contains a private key block",
            ".env:6: commented-out OLD has a value",
        ]
    );
    assert_has(&proc.err(), "git add --renormalize -- .env");
    // --staged is the default
    assert_eq!(sandbox.cli(&repo, &["check", "--staged"]).run().stdout, proc.stdout);
}

#[test]
fn check_messages_for_every_kind() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    stage_raw(&sandbox, &repo, "app/.env.production", "A=1\nB= \njunk hunter2-very-secret\n");
    let proc = sandbox.cli(&repo.join("app"), &["check"]).run(); // from a subdirectory
    no_secret(&proc);
    proc.assert_exit(1);
    assert_eq!(
        proc.out().lines().collect::<Vec<_>>(),
        [
            "app/.env.production:1: A has a value",
            "app/.env.production:2: B has trailing whitespace",
            "app/.env.production:3: unrecognised line",
        ]
    );
}

#[test]
fn check_passes_on_stripped_content() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    stage_raw(&sandbox, &repo, ".env", STRIPPED);
    let proc = sandbox.cli(&repo, &["check"]).ok();
    assert_eq!((proc.stdout, proc.stderr), (vec![], vec![]));
}

#[test]
fn check_rev() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    stage_raw(&sandbox, &repo, ".env", DOTENV);
    sandbox.git(&repo, &["commit", "-q", "-m", "leak"]).ok();
    stage_raw(&sandbox, &repo, ".env", STRIPPED);
    sandbox.cli(&repo, &["check"]).ok();
    let proc = sandbox.cli(&repo, &["check", "--rev", "HEAD"]).run();
    no_secret(&proc);
    proc.assert_exit(1);
    assert_has(&proc.out(), ".env:2: TOKEN has a value");
    assert_has(&proc.err(), "rotate");
    sandbox.git(&repo, &["commit", "-q", "-m", "fix"]).ok();
    sandbox.cli(&repo, &["check", "--rev", "HEAD"]).ok();
    sandbox.cli(&repo, &["check", "--rev", "HEAD~1"]).run().assert_exit(1);
    sandbox.cli(&repo, &["check", "--rev", "no-such-rev"]).run().assert_exit(3);
}

/// Commit what is staged, and return the commit's abbreviated ID.
fn commit_staged(sandbox: &Sandbox, repo: &Path, message: &str) -> String {
    sandbox.git(repo, &["commit", "-q", "-m", message]).ok();
    sandbox.out(repo, &["rev-parse", "--short", "HEAD"])
}

#[test]
fn check_range() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    stage_raw(&sandbox, &repo, ".env", DOTENV);
    let leak = commit_staged(&sandbox, &repo, "leak");
    stage_raw(&sandbox, &repo, ".env", STRIPPED);
    commit_staged(&sandbox, &repo, "fix");
    stage_raw(&sandbox, &repo, "README", "hi\n");
    commit_staged(&sandbox, &repo, "other");

    // the root commit is in range, though the value is gone from HEAD
    let proc = sandbox.cli(&repo, &["check", "--range", "HEAD"]).run();
    no_secret(&proc);
    proc.assert_exit(1);
    assert_eq!(proc.out().matches("TOKEN has a value").count(), 1);
    assert_has(&proc.out(), &format!("{leak}:.env:2: TOKEN has a value"));
    assert_has(&proc.err(), "1 file holds values in HEAD");
    assert_has(&proc.err(), "rotate");

    sandbox.cli(&repo, &["check", "--range", "HEAD~2..HEAD"]).ok();
    let empty = sandbox.cli(&repo, &["check", "--range", "HEAD..HEAD"]).ok();
    assert_eq!((empty.stdout, empty.stderr), (vec![], vec![]));
    sandbox.cli(&repo, &["check", "--range", "no-such..HEAD"]).run().assert_exit(3);
    sandbox.cli(&repo, &["check", "--range=--all"]).run().assert_exit(3);
}

#[test]
fn check_range_reports_a_merged_blob_once() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    stage_raw(&sandbox, &repo, ".env", STRIPPED);
    commit_staged(&sandbox, &repo, "base");
    sandbox.git(&repo, &["checkout", "-q", "-b", "side"]).ok();
    stage_raw(&sandbox, &repo, "side.env", DOTENV);
    let leak = commit_staged(&sandbox, &repo, "leak on a branch");
    sandbox.git(&repo, &["checkout", "-q", "main"]).ok();
    stage_raw(&sandbox, &repo, "README", "hi\n");
    commit_staged(&sandbox, &repo, "main moves on");
    sandbox.git(&repo, &["merge", "-q", "--no-ff", "-m", "merge", "side"]).ok();
    let merge = sandbox.out(&repo, &["rev-parse", "--short", "HEAD"]);

    let proc = sandbox.cli(&repo, &["check", "--range", "HEAD^1..HEAD"]).run();
    proc.assert_exit(1);
    assert_eq!(proc.out().matches("TOKEN has a value").count(), 1, "{}", proc.out());
    assert_has(&proc.out(), &format!("{leak}:side.env:2: TOKEN has a value"));
    // without the branch's commits, the merge is what brings the blob
    let proc = sandbox.cli(&repo, &["check", "--range", "HEAD^2..HEAD"]).run();
    proc.assert_exit(1);
    assert_has(&proc.out(), &format!("{merge}:side.env:2: TOKEN has a value"));
}

#[test]
fn check_range_judges_each_commit_by_its_own_attributes() {
    let sandbox = Sandbox::new();
    let version = sandbox.out(&sandbox.root, &["--version"]);
    let repo = sandbox.init_repo("repo");
    stage_raw(&sandbox, &repo, ".gitattributes", ".env -filter\n");
    stage_raw(&sandbox, &repo, ".env", DOTENV);
    commit_staged(&sandbox, &repo, "exempt");
    write(&repo.join(".gitattributes"), "");
    sandbox.commit(&repo, &[".gitattributes"]);
    let proc = sandbox.cli(&repo, &["check", "--range", "HEAD"]).run();
    // git before 2.40 can only read attributes from the work tree
    let old = version.split_whitespace().nth(2).is_some_and(|v| v.as_bytes() < b"2.40".as_slice());
    if old {
        proc.assert_exit(1);
    } else {
        proc.assert_exit(0);
    }
}

#[test]
fn check_formats_github_annotations() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    stage_raw(&sandbox, &repo, "dir/a,b.env", DOTENV);
    let leak = commit_staged(&sandbox, &repo, "leak");

    let proc = sandbox.cli(&repo, &["check", "--rev", "HEAD", "--format", "github"]).run();
    no_secret(&proc);
    proc.assert_exit(1);
    assert_has(&proc.out(), "::error file=dir/a%2Cb.env,line=2::TOKEN has a value\n");
    assert_has(&proc.err(), "rotate");

    let proc = sandbox.cli(&repo, &["check", "--range", "HEAD", "--format=github"]).run();
    let title = format!("title=in commit {leak}::TOKEN has a value");
    assert_has(&proc.out(), &format!("::error file=dir/a%2Cb.env,line=2,{title}"));
}

#[test]
fn check_honours_git_index_file() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    stage_raw(&sandbox, &repo, ".env", STRIPPED);
    let other = sandbox.root.join("other-index");
    write(&repo.join(".env"), DOTENV);
    sandbox.git(&repo, &["add", "--", ".env"]).env("GIT_INDEX_FILE", &other).ok();
    sandbox.cli(&repo, &["check"]).ok();
    let proc = sandbox.cli(&repo, &["check"]).env("GIT_INDEX_FILE", &other).run();
    no_secret(&proc);
    proc.assert_exit(1);
}

fn check_hook(repo: &Path, command: &str) {
    let hook = repo.join(".git").join("hooks").join("pre-commit");
    write(&hook, format!("#!/bin/sh\n{command}\n"));
    chmod(&hook, 0o755);
}

fn commit_count(sandbox: &Sandbox, repo: &Path) -> String {
    sandbox.out(repo, &["rev-list", "--count", "HEAD"])
}

#[test]
fn check_hook_that_changes_directory_reads_the_real_index() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    write(&repo.join("frontend").join("a"), "x");
    sandbox.commit(&repo, &[]);
    // husky's recipe for a project below the git root; a plain `git commit`
    // passes GIT_INDEX_FILE=.git/index (relative) to the hook
    check_hook(&repo, "cd frontend && exec dotenv-stripout check");
    stage_raw(&sandbox, &repo, "frontend/.env", DOTENV);
    let proc = sandbox.git(&repo, &["commit", "-q", "-m", "add env"]).run();
    no_secret(&proc);
    proc.assert_exit(1);
    assert_has(&(proc.out() + &proc.err()), "frontend/.env:2: TOKEN has a value");
    assert_eq!(commit_count(&sandbox, &repo), "1");
    // the same check passes once the file is stripped
    stage_raw(&sandbox, &repo, "frontend/.env", STRIPPED);
    sandbox.git(&repo, &["commit", "-q", "-m", "add env"]).ok();
}

#[test]
fn check_refuses_a_missing_index_file() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    stage_raw(&sandbox, &repo, ".env", DOTENV);
    let missing = sandbox.root.join("no-such-index");
    for value in [missing.to_str().unwrap(), ".git/no-such-index"] {
        let proc = sandbox.cli(&repo, &["check"]).env("GIT_INDEX_FILE", value).run();
        proc.assert_exit(3);
        assert_has(&proc.err(), "which does not exist; refusing to check an empty index");
    }
    let sub = mkdir(repo.join("sub"));
    // relative to the top, not to where it runs
    sandbox.cli(&sub, &["check"]).env("GIT_INDEX_FILE", ".git/index").run().assert_exit(1);
}

#[test]
fn check_hook_under_literal_pathspecs() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    check_hook(&repo, "exec dotenv-stripout check --staged");
    stage_raw(&sandbox, &repo, ".env", DOTENV);
    // Magit runs every git command with --literal-pathspecs
    let proc = sandbox.git(&repo, &["--literal-pathspecs", "commit", "-q", "-m", "a"]).run();
    proc.assert_exit(1);
    assert_has(&(proc.out() + &proc.err()), ".env:2: TOKEN has a value");
    let head = sandbox.git(&repo, &["rev-parse", "-q", "--verify", "HEAD"]).run();
    assert_ne!(head.code, 0);
}

#[test]
fn check_ignores_global_pathspec_settings() {
    let paths = [".env", "deep/er/est/prod.env", "a b/c/.env.local", "Prod.ENV"];
    for variable in [
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        let sandbox = Sandbox::new();
        let repo = sandbox.init_repo("repo");
        for path in paths {
            stage_raw(&sandbox, &repo, path, DOTENV);
        }
        let expected = sandbox.cli(&repo, &["check"]).run();
        expected.assert_exit(1);
        for path in paths {
            assert_has(&expected.out(), &format!("{path}:2: TOKEN has a value"));
        }
        let proc = sandbox.cli(&repo, &["check"]).env(variable, "1").run();
        proc.assert_exit(1);
        assert_eq!(proc.stdout, expected.stdout, "{variable}");
        let proc = sandbox.cli(&repo, &["install", "--portable"]).env(variable, "1").run();
        no_secret(&proc);
        proc.assert_exit(0);
        for path in paths {
            assert_has(&proc.err(), &format!("    {path}")); // staged with values
        }
    }
}

#[test]
fn check_summary_matches_what_the_files_hold() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    let passed_through =
        "# passed through from the host (docker --env-file)\nAWS_PROFILE\nDATABASE_URL=\n";
    stage_raw(&sandbox, &repo, "app.env", passed_through);
    let proc = sandbox.cli(&repo, &["check"]).run();
    proc.assert_exit(1);
    assert_has(&proc.out(), "app.env:2: unrecognised line");
    assert_has(
        &proc.err(),
        "1 staged file holds values or unrecognised lines (shown by key and line only).",
    );
    sandbox.git(&repo, &["commit", "-q", "--no-verify", "-m", "a"]).ok();
    let proc = sandbox.cli(&repo, &["check", "--rev", "HEAD"]).run();
    proc.assert_exit(1);
    assert_has(
        &proc.err(),
        "1 file holds values or unrecognised lines in HEAD. If any of them is a secret, it is \
         in git history: rotate it.",
    );
    stage_raw(&sandbox, &repo, "app.env", "B=  \n");
    let proc = sandbox.cli(&repo, &["check"]).run();
    proc.assert_exit(1);
    assert_has(&proc.err(), "1 staged file holds only trailing whitespace (no values).");
    sandbox.git(&repo, &["commit", "-q", "--no-verify", "-m", "b"]).ok();
    let proc = sandbox.cli(&repo, &["check", "--rev", "HEAD"]).run();
    proc.assert_exit(1);
    assert_has(&proc.err(), "1 file holds only trailing whitespace in HEAD (no values).");
    assert_lacks(&proc.err(), "rotate");
}

#[test]
fn check_advice_for_letter_case_variants() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    sandbox.git(&repo, &["config", "core.ignorecase", "false"]).ok();
    install(&sandbox, &repo, &["--portable"]).assert_exit(0);
    for path in [".ENV", "Prod.Env", "other.env"] {
        stage_raw(&sandbox, &repo, path, DOTENV);
    }
    sandbox.git(&repo, &["add", "--renormalize", "--", ".ENV", "Prod.Env"]).ok();
    let proc = sandbox.cli(&repo, &["check"]).run();
    proc.assert_exit(1);
    let err = proc.err();
    assert_has(&err, "letter case?");
    assert_has(&err, "    .ENV\n");
    assert_has(&err, "    Prod.Env\n");
    assert_lacks(&err, "git add --renormalize -- "); // other.env is stripped by git
                                                     // with nothing installed, a lower-case name gets the install advice
    let plain = sandbox.init_repo("plain");
    stage_raw(&sandbox, &plain, ".env", DOTENV);
    let proc = sandbox.cli(&plain, &["check"]).run();
    assert_has(&proc.err(), "git add --renormalize -- .env");
    assert_lacks(&proc.err(), "letter case");
}

#[test]
fn check_candidates() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    write(
        &repo.join(".gitattributes"),
        "secrets/* filter=dotenvstripout\nopt-out.env -filter\nlfs.env filter=lfs\n",
    );
    sandbox.git(&repo, &["add", ".gitattributes"]).ok();
    for path in [
        "secrets/creds", // selected by attribute: checked
        "Prod.ENV",      // name match, any case: checked
        ".env.example",  // exempt template: skipped
        "config.env.ts", // exempt source file: skipped
        "opt-out.env",   // -filter: skipped
        "x.env.d/file",  // only the directory matches: skipped
        ".envrc",        // not a candidate name: skipped
        "lfs.env",       // another filter (no lfs driver here, so staged as is): skipped
    ] {
        stage_raw(&sandbox, &repo, path, "A=hunter2-very-secret\n");
    }
    symlink("secrets/creds", repo.join("link.env")).unwrap(); // a symlink blob: skipped
    sandbox.git(&repo, &["add", "link.env"]).ok();
    let proc = sandbox.cli(&repo, &["check"]).run();
    no_secret(&proc);
    proc.assert_exit(1);
    let mut lines: Vec<String> = proc.out().lines().map(String::from).collect();
    lines.sort();
    assert_eq!(lines, ["Prod.ENV:1: A has a value", "secrets/creds:1: A has a value"]);
}

#[test]
fn check_require_filter() {
    let sandbox = Sandbox::new();
    let repo = sandbox.init_repo("repo");
    stage_raw(&sandbox, &repo, ".env", STRIPPED);
    let proc = sandbox.cli(&repo, &["check", "--require-filter"]).run();
    proc.assert_exit(1);
    assert_has(&proc.err(), "filter not installed");
    install(&sandbox, &repo, &["--portable"]).assert_exit(0);
    sandbox.cli(&repo, &["check", "--require-filter"]).ok();
}

#[test]
fn check_outside_a_repository() {
    let sandbox = Sandbox::new();
    let outside = mkdir(sandbox.root.join("outside"));
    let proc = sandbox.cli(&outside, &["check"]).run();
    proc.assert_exit(3);
    assert_has(&proc.err(), "not inside a git work tree");
}
