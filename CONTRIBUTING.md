# Contributing to Scrip

Thanks for helping. Issues and pull requests are welcome. For anything security-related, please
read [SECURITY.md](SECURITY.md) first and report it privately.

## Before you open a pull request

```sh
pnpm install
pnpm hooks:install     # commit-message and pre-push hooks
./scripts/check.sh     # format, lint, type-check, and all Rust and TypeScript tests
```

Every commit must pass `./scripts/check.sh`. CI runs the same checks.

## Commits

- [Conventional Commits](https://www.conventionalcommits.org/): `<type>(<optional scope>): <summary>`,
  72 characters at most on the subject line.
- Types: `feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `build`, `ci`, `chore`, `revert`.
- Scopes: `proto`, `core`, `spool`, `cli`, `app`, `ui`, `guest-web`, `ios`, `android`, `deps`.
- Never commit secrets, `.env` files, private keys, SQLite databases or build outputs (`.apk`,
  `.aab`, `.ipa`).

## Layout and boundaries

- `crates/scrip-proto`: wire frames, keys, invites and sealed envelopes. No database, UI or
  Tauri dependencies.
- `crates/scrip-core`: the engine (iroh, iroh-blobs, Loro, SQLite). It must never depend on
  Tauri. On Linux, `scripd` is the only owner of a device's data; the CLI and desktop app talk
  to it over a Unix socket. Phones run the same service in-process.
- `crates/scrip-spool-server`: the blind spool. It stores sealed envelopes and shares envelope
  and auth verification with `scrip-proto`.
- `apps/cli`: `scrip` and `scripd`.
- `apps/app`: the desktop, Android and iOS app (React window and Tauri shell).
- `packages/ui`: shared React components for the app.
- `apps/guest-web`: the browser page for guest rooms.

Keep module-level docs accurate: they are the contract other code relies on.

## Code standards

**Rust**

- `unsafe` is forbidden across the workspace.
- No `unwrap()` or `expect()` outside tests (Clippy denies them); propagate typed errors with
  `thiserror`. No `dbg!`, `todo!` or `unimplemented!` in committed code.
- `cargo fmt --all -- --check` and
  `cargo clippy --workspace --all-targets --all-features -- -D warnings` must pass.

**TypeScript**

- Strict mode (`strict`, `noUncheckedIndexedAccess`, `exactOptionalPropertyTypes`,
  `noImplicitOverride`). No `any`, no `@ts-ignore`.
- Formatting and linting with Biome (`pnpm lint`, `pnpm format:check`).
- Keep heavy work off the UI thread, and respect mobile safe areas and keyboard insets.

## Tests

Every feature or fix ships with tests:

- **Unit tests** next to the code: Rust `#[cfg(test)] mod tests`, TypeScript `*.test.ts(x)` with
  Vitest. Cover edge cases, malformed input and failed verification.
- **Integration tests** (`crates/*/tests`, `apps/cli/tests`) run real instances in temporary
  directories: several peers pairing, editing offline and converging, streaming and resuming
  files, the spool's auth and quotas, and `scrip` ↔ `scripd` over the socket. Prefer a real
  local loopback test to mocking internal modules.

Protocol, cryptography and concurrency changes get a second, independent review before they
are merged.
