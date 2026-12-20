# :see_no_evil: dotenv-stripout

A git filter that strips the values out of your `.env` files as they are committed. The committed file keeps its keys, comments and layout but holds no secrets, so it becomes the always-current template for your project. It's like [nbstripout](https://github.com/kynan/nbstripout) for `.env` files. I wrote about why in [You should commit your .env files to version control](https://harrisonpim.com/blog/you-should-commit-your-env-files-to-version-control).

Your working copy keeps its values:

```dotenv
DATABASE_URL=postgres://app:hunter2@db.internal:5432/app
# DATABASE_URL=postgres://app:old-password@old-db:5432/app
export API_TOKEN="tok_9f8e7d6c5b4a"
DEPLOY_KEY="-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQ
-----END OPENSSH PRIVATE KEY-----"
```

and git commits this:

```dotenv
DATABASE_URL=
# DATABASE_URL=
export API_TOKEN=
DEPLOY_KEY=
```

## Install

You need git 2.34+. It's one small native binary, installed whichever way suits the project:

```sh
uv tool install dotenv-stripout              # or: pipx install dotenv-stripout
brew install harrisonpim/tap/dotenv-stripout
npm install --save-dev dotenv-stripout       # or pnpm, yarn, bun; then run it with npx
cargo install dotenv-stripout
```

Or download a binary for Linux, macOS or Windows (x86-64 or arm64) from the [releases](https://github.com/harrisonpim/dotenv-stripout/releases), each with a checksum and a build attestation. Elsewhere, pip builds it from source, which needs [Rust](https://rustup.rs/).

Then, in a repo:

```sh
dotenv-stripout install    # set up the filter for this repo (--global for every repo)
git add .env
git show :.env             # what will be committed: keys, no values
```

`install` sets the filter up with `required = true`, so if it ever can't run, git refuses to stage the file rather than committing it raw. Your working copy is never modified.

## Teams

A filter only runs on machines where it is installed. For a team:

1. Run `dotenv-stripout install --shared` and commit `.gitattributes`. Each teammate then runs `dotenv-stripout install` once.
2. Add a pre-commit hook that fails if a staged `.env` file still holds values:

   ```yaml
   # .pre-commit-config.yaml
   repos:
     - repo: https://github.com/harrisonpim/dotenv-stripout-pre-commit
       rev: 0.11.0
       hooks:
         - id: dotenv-stripout
   ```

   With husky, lefthook or a plain git hook, run `dotenv-stripout check --staged`. In a package.json `prepare` script, `dotenv-stripout install --if-repo` does nothing outside a git repo.
3. Check in CI. On GitHub, the action checks every commit a push or pull request brings in, and annotates the findings on the pull request:

   ```yaml
   # .github/workflows/dotenv-stripout.yml
   on: [push, pull_request]
   permissions:
     contents: read
   jobs:
     check:
       runs-on: ubuntu-latest
       steps:
         - uses: actions/checkout@v7
           with:
             fetch-depth: 0
             persist-credentials: false
         - uses: harrisonpim/dotenv-stripout@0.11.0
   ```

   It downloads the release binary and verifies its checksum and build attestation. Elsewhere, `dotenv-stripout check --range origin/main..HEAD` checks every commit a branch adds.

`check` prints one line per problem, such as `.env:2: DATABASE_URL has a value`, and never prints the value.

## What gets stripped

- Values of assignments (`KEY=value`, `export KEY=value`, `KEY: value`), including quoted values that span lines, `\` continuations and inline comments.
- Values of commented-out assignments (`# KEY=value`, `# OLD_KEY: value`).
- Private key blocks (`-----BEGIN ` to `-----END `), wherever they appear.
- Lines it doesn't recognise. These are dropped rather than passed through.

Blank lines, prose comments, indentation and line endings are kept. Where parsers disagree about where a value ends, it takes the reading that removes more.

To commit one value on purpose, put `# dotenv-stripout: keep` on the line directly above it.

The filter applies to `*.env` and `*.env.*`, but not to templates (`.env.example`, `.env.sample`, `.env.template`, `.env.dist`, `.env.defaults` and similar), encrypted files (`.env.vault`, `*.enc.env`, `*.sops.env`) or source files such as `config.env.ts`. To exempt another file, add a line such as `.env.test -filter` below the dotenv-stripout block in the file `install` wrote it to: `.git/info/attributes`, or `.gitattributes` with `--shared`.

## Caveats

- **Your values are also kept in `.git/dotenv-stripout/`.** A pull, checkout, stash or merge writes the committed version, which has no values, and dotenv-stripout puts yours back from the copy it saved when you last staged the file, so run `git add .env` after filling values in. Anything that copies the whole folder, such as a Docker build without `.git` in `.dockerignore`, copies them too. Delete that folder to forget them.
- **Prose comments are committed as they are.** Don't put secrets in them.
- **Some clients skip filters,** including tools built on libgit2 or JGit, and web uploads. `check` in a hook and in CI catches those cases. JGit strips, but doesn't put values back.
- **History is not cleaned.** If a value was already committed, rotate it.

## Commands

| Command | What it does |
|---|---|
| `install [--global \| --shared]` | Set up the filter for this repo, for every repo, or for the team via `.gitattributes`. Also takes `--portable`, `--command CMD`, `--no-restore`, `--if-repo` and `--dry-run`. |
| `uninstall [--global \| --shared]` | Remove it. |
| `status [--global]` | Exit 0 if the repo is protected. |
| `check [--staged \| --rev REV \| --range A..B]` | Fail if a staged `.env` file, one in a commit, or one that any commit in a range added holds values. Also takes `--format github`. |
| `strip [FILE]` | Print the stripped file, for example `dotenv-stripout strip .env > .env.example`. |

If git says `clean filter 'dotenvstripout' failed`, the filter couldn't run (usually because the tool was reinstalled or moved), so nothing was staged. Run `dotenv-stripout install` again.

MIT licensed. See [CONTRIBUTING.md](https://github.com/harrisonpim/dotenv-stripout/blob/main/CONTRIBUTING.md) to help out.
