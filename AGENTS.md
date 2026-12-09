# Repository Guidelines

## Domain & Issue Tracker

- Track issues via `gh` in `Lemonawa/music163bot-rust` ([issue-tracker.md](docs/agents/issue-tracker.md)).
- Read [CONTEXT.md](CONTEXT.md) and relevant ADRs in [docs/adr/](docs/adr/) before changing domain behavior.

## Project Structure

- `src/main.rs` is the bot entry point; `src/lib.rs` exposes the shared library used by both the bot and `src/bin/refresh_hires.rs`.
- `bot`, `music_api`, `audio_buffer`, `config`, `database`, and `i18n` each use a root module file and a subdirectory under `src/`. The Telegram client lives in `src/telegram/`. Shared utilities live in `src/error.rs`, `src/memory.rs`, and `src/utils.rs`.
- `config.ini.example` documents runtime settings. Translations in `locales/` are embedded at compile time.

## Commands

- `cargo check` / `cargo test` / `cargo clippy -- -D warnings` / `cargo fmt -- --check`
- `cargo build --release` builds both `music163bot-rust` and `refresh_hires`.
- `cargo run --release --bin music163bot-rust -- --config config.ini` runs the bot locally.

## Coding Style

- Rust 2024 edition with `rustfmt` defaults. Group imports as `std`, external crates, then `crate::...`.
- Prefer `crate::error::Result<T>` and `?` over `unwrap()`/`expect()` in production paths.
- Keep tests colocated with the implementation (`#[tokio::test]` for async paths).
- Use Conventional Commits (`feat:`, `fix:`, `refactor:`, `docs:`, `test:`, `chore:`).

## Verification & CI

Before pushing, run:

```bash
cargo fmt -- --check && cargo check && cargo clippy -- -D warnings && cargo test
```

- [CI](.github/workflows/ci.yml): format check, Clippy, tests, and Linux x86-64 release build.
- [Build and Release](.github/workflows/build.yml): cross-platform release builds on `v*` tags.
