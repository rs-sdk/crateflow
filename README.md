# CrateFlow

🚀 Fearlessly release workspace crates with beautiful semi-handcrafted changelogs and API compatibility checks.

CrateFlow is a Cargo plugin that understands your whole workspace graph: it bumps versions, generates changelogs, publishes crates, and verifies that your public API stays compatible — all from conventional commits and a little manifest metadata.

## Install

```sh
cargo install --path .
```

This provides three Cargo subcommands: `cargo crateflow`, `cargo changelog`, and `cargo api-check`.

## Commands

### `cargo crateflow` — release workspace crates

Dry-run is the default; pass `--execute` to actually perform the release.

```sh
cargo crateflow              # preview the release plan
cargo crateflow --execute    # bump versions, write changelogs, tag, push, publish
```

* **zero-configuration** — `cargo crateflow` needs no extra flags to _do the right thing™️_ smartly. If your intervention is needed it will let you know before it makes changes. It won't do anything if there are no changes.
* **made for multi-crate workspaces** — "Nothing stands by itself, and everything is interconnected" is how it sees the world, allowing it to efficiently handle complex workspace graphs. It works just as well for single-crate workspaces.
* **smart version bumps** — `--bump`/`--bump-dependencies` accept `auto` (default, derived from conventional commits), `keep`, `patch`, `minor`, or `major`.
* **changelogs-deluxe** — it maintains beautiful changelogs for you while allowing you to edit them for the final polish. See your release notes via in-repository _tag objects_ and in _GitHub Releases_.
* **API-aware releases** — runs `cargo api-check` compatibility checks before mutating anything, so breaking changes get the version bumps they deserve.
* **plays well with `cargo release`** — `cargo changelog` writes changelogs non-destructively, and only that, leaving the release workflow to [cargo-release].

### `cargo changelog` — generate changelogs

Writes changelogs non-destructively, leaving the release workflow to you or to `cargo release`.

```sh
cargo changelog            # preview the generated changelog
cargo changelog --write    # write CHANGELOG.md files
```

Useful flags: `--without clippy,commit-statistics` to omit generated segments, `--no-dependencies` to skip dependency sections, `--no-links` to omit commit/issue links, `--formatter 'rumdl fmt --stdin'` to post-process the Markdown.

### `cargo api-check` — audit the supported API

Checks a workspace crate's supported public API — including uncommitted changes — against its newest supported release tag, or audits the current boundary when no baseline exists yet.

```sh
cargo api-check my-crate                          # compare with the supported baseline
cargo api-check my-crate --baseline v1.2.3        # compare with an explicit revision
cargo api-check my-crate --release-plan           # check crateflow's proposed release plan
cargo api-check release < request.json            # run the JSON check protocol on stdin
cargo api-check boundary <manifest>               # boundary audit of a manifest
cargo api-check audit <doc.json> [allowed,...]    # list public dependencies of rustdoc JSON
```

#### Declaring the supported API

A crate opts in with `package.metadata.api-check.profiles` in its `Cargo.toml`:

```toml
[package.metadata.api-check]
profiles = [
    { default-features = false, features = [] },
    { default-features = true,  features = ["serde"] },
]
```

Each profile is a supported feature configuration; removing one is itself reported as an incompatibility. Crates can also declare `allowed-unstable-types`, `allowed-unstable-crates`, and `recursive` policy keys, plus `package.metadata.crateflow.unstable-features` for features excluded from the stable promise.

#### Experimental markers

Rustdoc items whose docs contain a line `**Unstable.**` or starting with `**Unstable:**` are treated as experimental: excluded from the supported API, but still flagged if the supported API exposes them. This is a checker convention, not a Rust stability attribute.

## Development

```sh
just test     # clippy, check, doc, unit tests, journey tests
just fmt      # nightly rustfmt + stable check
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for details.

[cargo-release]: https://github.com/crate-ci/cargo-release
