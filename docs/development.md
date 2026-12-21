# Development

## Layout

```
crates/
  ecliptra-core/      engine-agnostic: model, diff, plan, migration planner, Driver + Dialect traits
  ecliptra-postgres/  Postgres driver: connection/TLS, catalog introspection, DDL dialect, apply
  ecliptra-cli/       the `ecliptra` binary: config, commands, output
    tests/integration.rs   end-to-end tests of the declarative workflow (real binary, real Postgres)
    tests/migrations.rs    end-to-end tests of `migrate` (generation, apply, squash, rebase)
examples/basic/       a small example project
.github/workflows/    ci.yml (lint, unit, integration matrix, MSRV), release.yml
```

Dependencies only point downward: `cli → postgres → core`. The future operator depends on
`core` + drivers, never on `cli`.

## Build and test

```sh
cargo build
cargo test --workspace --lib --bins       # unit tests, no database needed
cargo test --test integration --test migrations   # end-to-end, starts postgres:17-alpine via Docker
cargo fmt --all && cargo clippy --all-targets -- -D warnings
```

Integration test knobs:

| Variable | Effect |
|---|---|
| `ECLIPTRA_TEST_PG_VERSION=13-alpine` | Image tag of the container to start. |
| `ECLIPTRA_TEST_DATABASE_URL=postgres://…/postgres` | Use an existing server instead of Docker (e.g. `docker compose up -d`). The user needs `CREATEDB`. |

Every test creates its own database, so tests run in parallel against one server. To add a
case, write a `fn(&Server) -> Result<(), Failed>` in `tests/integration.rs` and register it
in `tests()`.

## Adding a database engine

1. Create `crates/ecliptra-<engine>` and implement `ecliptra_core::Driver`:
   - `inspect`: read the managed schemas into `model::Database`. Keep expressions in the
     engine's normalized form, so that equal objects give equal strings.
   - `load_desired`: get the desired SQL normalized the same way (a scratch database,
     usually).
   - `apply`: serialize appliers, recompute the plan, compare fingerprints, execute (in a
     transaction where the engine has transactional DDL).
   - `migration_history` / `migrate`: the history table and execution of the steps computed
     by `ecliptra_core::migrate::plan_migrations` (the baseline rules are shared).
2. Implement `ecliptra_core::Dialect` to render each `diff::Change` into SQL. If the engine
   can't express a change, report it from the driver as `Error::Unsupported`.
3. Register the driver in `make_driver` (`crates/ecliptra-cli/src/main.rs`) and in the
   driver inference in `config.rs`.
4. Reuse the integration suite's pattern: a testcontainers fixture plus the same scenarios.

If the shared model lacks a concept the new engine needs, extend `model` and `diff` in
`core`, keeping them engine-neutral.

## Releasing

1. Bump `version` in the root `Cargo.toml` (`[workspace.package]` and the two `ecliptra-*`
   entries in `[workspace.dependencies]`) and run `cargo check` to update `Cargo.lock`.
2. Write the release notes in `docs/releases/v0.2.0.md`. They become the text of the GitHub
   Release.
3. Merge to `main`, then tag: `git tag v0.2.0 && git push origin v0.2.0`. Don't create the
   release in the GitHub UI: it would be "latest" without any files, which breaks `apt update`
   for users until the workflow is done.
4. `release.yml` checks that the tag matches the crate version and that the notes and the
   signing key exist, runs the tests, builds static binaries for Linux x86_64 and arm64, and
   publishes a GitHub Release with `.tar.gz` and `.deb` files, `SHA256SUMS` and the apt
   repository. It also pushes `ghcr.io/<owner>/ecliptra:<version>` (linux/amd64 +
   linux/arm64). Tags with a `-` (e.g. `v0.2.0-rc.1`) are marked as pre-releases, use the
   notes of the final version, and don't reach apt users.

### The apt repository

The release assets are the repository: `Packages`, `InRelease` and the `.deb` files are
uploaded next to each other, and apt reads them from `releases/latest/download/`. Nothing else
is hosted. `.github/scripts/` has the two scripts that build it.

It's signed with the key in the repository secret `APT_SIGNING_KEY`. To create it, once:

```sh
export GNUPGHOME=$(mktemp -d)
gpg --batch --passphrase '' --quick-gen-key "ecliptra apt repository" rsa4096 sign never
gpg --armor --export-secret-keys | gh secret set APT_SIGNING_KEY -R ecliptra-db/ecliptra-db-cli
gpg --armor --export-secret-keys > ~/ecliptra-apt-key.asc   # move this backup to a safe place
```

Keep using the same key: users have its public half installed, so after a change `apt update`
fails for them until they download `ecliptra.asc` again.
