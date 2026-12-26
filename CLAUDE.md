# ccstatus development notes

Domain vocabulary is in [`CONTEXT.md`](CONTEXT.md).

## Checks

CI runs these on Linux and macOS; run them before committing:

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo deny --locked check
```

`rust-toolchain.toml` pins the toolchain, but only rustup reads it. A distro `cargo` ignores the pin and may disagree
with CI.

## Supply chain

This binary reads the user's Claude OAuth token, so every dependency can too.

- **Adding a dependency is a decision, not a convenience.** Prefer the standard library or a few lines of code; justify
  a new crate in the commit message.
- **Always pass `--locked`** in CI and scripts. A `Cargo.toml` dependency change ships with its `Cargo.lock` change in
  the same commit.
- **Update narrowly**: `cargo update <crate>`, not the whole graph, and avoid versions published in the last week
  unless they fix an advisory.
- **Pin GitHub Actions to a commit SHA** with the version in a trailing comment, never a tag. Prefer a
  checksum-verified download, or a tool already on the runner, over a third-party action.
- **Never silence `cargo deny` without a reason**: an `ignore` entry in `deny.toml` says why it is safe and what
  removes it.

## Releasing

Bump `version` in `Cargo.toml` and `Cargo.lock`, and the `--tag` in the README's install command. Merge, then push a
matching `vX.Y.Z` tag on `main`. `.github/workflows/release.yml` builds, attests and publishes the binaries.
