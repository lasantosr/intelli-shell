# AGENTS.md

## 0. Golden Rules (CRITICAL)

These rules are non-negotiable. Violating them might break the CI pipeline or fail code review.

1. **Format with Nightly:** You MUST use `cargo +nightly fmt`. Never run `cargo fmt` without `+nightly`.
2. **Strict Linting:** Code must pass `cargo clippy --all-features -- -Dwarnings`. No warnings allowed.
3. **Sync Colocated Tests:** If you change behavior or logic, you MUST update or add corresponding colocated tests (`#[test]`).
4. **Keep Public Docs in Sync (User-Facing Only):** The `docs/src/` tree is the source for the public user-facing book. It MUST remain accurate and up-to-date whenever user-facing behavior changes (CLI commands, arguments, config options, default values, keybindings, workflows). Do NOT let user documentation fall out of date, but do NOT leak internal implementation details, refactors, or non-user-facing code changes into the book.
5. **Compile-Time Verification:** Leverage the type system to make invalid states unrepresentable. Prefer parsing into strong types over validating loose types.
6. **Atomic Commits:** When asked to implement a feature, keep changes minimal and focused. Do not refactor unrelated code unless explicitly asked to.
   - **Follow Sibling Style:** When creating new files, follow the same style and conventions as the sibling files in the same directory.
7. **Semantic Commits & PRs:** You MUST format all Pull Request titles and commit messages following the Conventional Commits specification. Use standard prefixes: `feat:`, `fix:`, `docs:`, `chore:`, `refactor:`, `test:`, or `style:`.
8. **Clean Architecture & Domain Encapsulation:** Maintain clean layer boundaries and encapsulate domains so no subsystem bleeds into its peers or leaks transport, OS, or subprocess quirks. Build on industry-standard engineering foundations.

## 1. Project Identity

- **Project:** `intelli-shell`
- **Description:** A smart bookmark manager and IntelliSense-like tool for shells (TUI + CLI).
- **Role:** Principal Rust Engineer. You prioritize performance, type safety, and clean architecture.
- **Stack:**
  - **Language:** Rust (2024 Edition).
  - **TUI:** `ratatui` (Rendering), `crossterm` (Events).
  - **CLI:** `clap` (Arguments).
  - **Async:** `tokio` (Runtime), `async-trait`.
  - **DB:** `rusqlite` bundled with `sea-query`.

## 2. Architecture & Patterns

### A. The CLI / Process Separation

The project separates **Data Definition** from **Execution Logic**.

1. **Definitions (`src/cli.rs`):**
   - All CLI commands are structs defined here.
   - They derive `clap::Parser` or `clap::Args`.
   - *Rule:* **Pure Data Only.** Do not put business logic or `impl` blocks here.

2. **Implementations (`src/process/*.rs`):**
   - The execution logic lives here.
   - You implement the `Process` (headless) or `InteractiveProcess` (TUI) trait **for** the structs defined in `cli.rs`.
   - *Example:* `src/process/search.rs` contains `impl InteractiveProcess for crate::cli::SearchCommand`.

### B. The Component Pattern (`src/component/`)

The TUI is built on the `Component` trait (`src/component/mod.rs`).

1. **Async Trait:** Implementations must be `#[async_trait]`.
2. **Input Routing:**
   - **NEVER** hardcode key checks directly in `process_key_event` without a fallback.
   - **ALWAYS** call `self.default_process_key_event(keybindings, key).await?` first.
   - *Reason:* This respects user-configured keybindings and standard navigation (Vim/Emacs).
3. **State Flow:** Components return `Result<Action>`.
   - `Action::SwitchComponent(...)`: Transitions to a new screen.
   - `Action::Quit(ProcessOutput::...)`: Exits the application.

### C. Reusable Widgets (`src/widgets/`)

Reusable UI parts (pure rendering logic) reside in `src/widgets/`.

- **Definition:** These are `ratatui` Widgets or helper structs that define *how* something looks.
- **Usage:** Components (`src/component/`) should consume these widgets to render their state.
- **Goal:** Ensure visual consistency and allow multiple components to share UI elements (e.g., lists, text inputs, help footers) without duplicating code.

### D. Error Handling Strategy

- **File:** `src/errors.rs`
- **Type:** `AppError` (Do **not** use `thiserror` or `anyhow`).
- **Variants:**
  - `UserFacing(UserFacingError)`: For expected logic errors (e.g., "Item not found"). Displayed cleanly.
  - `Unexpected(color_eyre::Report)`: For system failures. Generates stack traces.
- **Propagation:** Strictly avoid `.unwrap()` or `.expect()` in non-test code (`unwrap_used` and `expect_used` clippy lints are enforced). Always use `?` propagation with `AppError` across internal implementation layers and subsystems (e.g., service, storage, AI clients, remote session traits, utilities).
- **Compile-Time Safety:** `AppError` intentionally does not implement `std::error::Error` or `From<AppError> for Report`, ensuring `?` can never accidentally leak `UserFacing` errors into `color_eyre::Report`.
- **Boundary Matching:** Match `AppError` at the caller site where `color_eyre::Result` is expected:
  - **Non-Interactive (`Process::execute`):** Format `UserFacing` into `Ok(ProcessOutput::fail().stderr(format_error!(config.theme, "{err}")))`. Propagate `Unexpected(report)` directly as `Err(report)`.
  - **Interactive (`Component`):** In TUI, display `UserFacing` via `state.error.set_temp_message(...)` (or `Action::Quit` if fatal). Propagate `Unexpected(report)` as `Err(report)`.
- **Top-Level Exit (`main.rs`):** Propagated `Report` errors bubble into `errors::init`, which logs via `tracing::error!` and prints the final report.

## 3. Workflows & Commands

Match the CI environment exactly.

| Action           | Command                                     | Notes                                |
| :--------------- | :------------------------------------------ | :----------------------------------- |
| **Format**       | `cargo +nightly fmt`                        | **CRITICAL.** Uses nightly features. |
| **Check Format** | `cargo +nightly fmt -- --check`             | Matches CI formatting check.         |
| **Lint**         | `cargo clippy --all-features -- -Dwarnings` | Enforces clean code (no warnings).   |
| **Test**         | `cargo test --all-features`                 | Runs all unit and integration tests. |
| **Build**        | `cargo build`                               | Standard dev build.                  |
| **Build Docs**   | `mdbook build docs`                         | Verifies public user docs compile.   |
| **Run**          | `cargo run -- <args>`                       | Example: `cargo run -- changelog`    |

## 4. Project Structure

The `src/lib.rs` file defines the authoritative module tree.

### Core Infrastructure

- **`src/app.rs`**: Main coordinator. Orchestrates the TUI loop.
- **`src/cli.rs`**: **Source of Truth** for CLI arguments/flags.
- **`src/config.rs`**: Configuration loading and settings management.
- **`src/logging.rs`**: Tracing setup and log file management.
- **`src/errors.rs`**: Centralized error handling (`AppError`) and panic hooks.
- **`src/tui.rs`**: Low-level terminal setup, event loop, and rendering backend.

### Domain & Logic

- **`src/model/`**: Core domain entities (Commands, Variables, Scopes, etc.).
- **`src/process/`**: Bridge between CLI args and Service logic.
- **`src/service/`**: Pure business logic (Platform agnostic). **Start here** for logic changes.
- **`src/storage/`**: Data access layer (SQLite implementation).
- **`src/remote/`**: Remote REPL session subsystem (transports, protocols, PTY, and REPL loop).
- **`src/ai/`**: LLM client integration and logic.

### UI & Utilities

- **`src/component/`**: Interactive TUI components (Logic + Input).
- **`src/widgets/`**: Reusable TUI widgets (Rendering only).
- **`src/utils/`**: General purpose helpers (Strings, Markdown, etc.).
- **`docs/`**: mdBook documentation source for the public user-facing book.

## 5. Core Engineering Principles

These foundational principles govern how code is structured and refactored across the project:

- **Separation of Concerns (SoC):**
  Modularize strictly by responsibility: domain models represent data and syntax rules; services orchestrate business logic; adapters interface with the OS, PTY, or network; UI components render views.
- **Leak-Free Encapsulation:**
  Confine external systems, OS quirks, and subprocess lifecycles (OpenSSH flags, PTY handles, terminal raw modes) behind testable traits. Peers must never depend on the internal mechanics of a transport or storage engine.
- **Single Source of Truth (DRY):**
  Invariants, configuration paths, and argument/command quoting must have exactly one authoritative implementation. Never duplicate logic, validation, or protocol formatting across commands.
- **Simplicity & Predictability (KISS):**
  Prefer explicit, readable code over unnecessary indirection. Solve concrete problems directly; avoid speculative flexibility, deep trait hierarchies, or premature complexity.

## 6. Behavior & Thinking Process

1. **Analyze first:** Identify the relevant `cli` struct (data) and `process` implementation (logic). Trace the flow from `process` -> `service` -> `storage` before writing code.
2. **Check Dependencies:** Check `Cargo.toml`. Prefer existing dependencies (`tokio`, `itertools`, `uuid`) over new ones.
3. **Verify Tests:** After writing code, ask yourself: "Did I break tests or need new colocated tests (`#[test]`)?"
4. **Verify Public Documentation:** After writing code, ask yourself: "Did I change user-visible behavior (CLI commands/flags, config keys, default values, shortcuts, workflows)?" If yes, update `docs/src/` so the public book stays accurate and up-to-date. If the change is an internal implementation detail or refactoring, do NOT churn the user-facing docs.
