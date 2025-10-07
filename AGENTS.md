# Repository Guidelines

## Project Structure & Module Organization
This crate follows the standard Cargo layout. Runtime entry lives in `src/main.rs`, and OpenAI client logic is split into `src/openai.rs` for easy reuse. Keep new CLI concerns inside dedicated modules under `src/` and expose any shared helpers through `mod.rs` files. Place long-form documentation in `README.md`, and stash experimental utilities under `tools/` if they do not ship with the binary.

## Build, Test, and Development Commands
- `OPENAI_API_KEY=sk-your-key cargo run` — compiles and launches the streaming chat CLI.
- `cargo build --release` — produces an optimized binary in `target/release/` for packaging.
- `cargo fmt && cargo clippy -- -D warnings` — formats sources and enforces lint cleanliness before review.
- `cargo check` — runs a fast type check; execute it before tests when iterating locally.
- `cargo test` — executes the unit and integration suites once they exist; run before every push.

## Coding Style & Naming Conventions
Use rustfmt defaults (four-space indent, 100-column wrap). Follow idiomatic Rust naming: modules and functions in `snake_case`, types in `PascalCase`, constants in `SCREAMING_SNAKE_CASE`. Prefer small modules over a monolithic `main.rs`, and document surprising behavior with Rustdoc comments (`///`). Align error handling with `anyhow`/`Context` patterns already in `main.rs`.

## Testing Guidelines
Unit tests should live beside the code under `#[cfg(test)]` modules; integration scenarios belong in `tests/` with descriptive filenames such as `chat_happy_path.rs`. Name test functions after observable behavior (`returns_error_on_missing_api_key`). Mock network calls where possible; otherwise gate live-call tests behind `OPENAI_API_KEY` checks so CI stays deterministic. Target coverage of new control paths whenever runtime logic changes.

## Commit & Pull Request Guidelines
Use concise, imperative commit messages (`feat: support configurable base URL`). Keep commits scoped to one concern and include rationale in the body when choices are not obvious. Pull requests must describe the change set, call out configuration updates, and link related issues. Before requesting review, confirm `cargo fmt`, `cargo clippy`, and `cargo test` succeed and provide CLI transcripts or screenshots when behavior changes.

## Configuration & Secrets
The CLI requires `OPENAI_API_KEY`; use a `.env` file for local runs but never commit real credentials. Optional overrides include `OPENAI_MODEL`, `OPENAI_BASE_URL`, and `OPENAI_SYSTEM_PROMPT`—document defaults if you change them. When adding new secrets, provide `.example` templates and update `README.md` setup steps.

## Agent Operations Note
When replying through the Codex CLI, respond in Japanese by default. If translating specific log excerpts or review comments would be misleading, keep the original English alongside the Japanese explanation.

## Testing Expectations for Generated Code
Whenever Codex produces new runtime logic, add or expand unit tests as needed to cover the behavior—assume new code should ship with matching tests unless the user says otherwise. If time or context prevents writing tests, call that out explicitly so reviewers understand the remaining risk. Always run `cargo fmt`, `cargo check`, and `cargo test` before returning results.

## Documentation Hygiene
After Codex makes changes, review whether `README.md` or `AGENTS.md` needs updates to reflect new behavior. If they do, revise them in the same change set so guidance stays accurate.
