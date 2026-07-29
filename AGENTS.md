# Scratchpad

## What this project is

Scratchpad is a small, keyboard-first macOS application for quickly writing
Rust, other programming languages, Markdown, and plain text. It is built with
Rust, GPUI, GPUI Component, and SQLite.

The app manages multiple persisted documents. Each document presents an
ordered collection of independently styled blocks through one continuous code
editor. Blocks have their own line numbering, syntax, spellcheck and
inline-calculation behavior, while selection and cursor movement can cross
block boundaries within the active document.

There is no explicit save command. Changes are persisted automatically to a
local SQLite database using a bounded debounce, with additional flushes when
the window loses focus and when the application quits.

Only macOS builds are currently required. Code and configurable keybindings
should continue to use GPUI's platform-neutral modifier conventions so Windows
and Linux can be supported later.

## Main dependencies

- `gpui`: application, window, input, and rendering framework.
- `gpui-component`: code editor, settings UI, themes, and other controls.
- `rusqlite`: local persistence using bundled SQLite.
- `os-spellcheck`: spellchecking for Plain Text and Markdown blocks.
- `betlang`: language detection
- `fend-core` and `numbat-exchange-rates`: inline calculations,
  formulas, units, and currency conversion.

## Repository layout

- `src/main.rs`: application startup, globals, native window, and menu setup.
- `src/app.rs`: top-level `Scratchpad` state, rendering, autosave scheduling,
  toolbar, and integration between editor features.
- `src/documents.rs`: document tabs, create/open/close/rename/delete flows, and
  switching the shared editor between persisted documents.
- `src/model.rs`: `Block`, block serialization, invisible block boundaries, and
  document layouts.
- `src/editor.rs`: block creation, selection, navigation, gutter rendering, and
  syntax decorations.
- `src/keybinds.rs`: actions, default and configurable bindings, native menus,
  validation, and binding display.
- `src/settings.rs`: settings window and its pages and controls.
- `src/editor_preferences.rs`: persisted editor feature preferences.
- `src/theme_preferences.rs`: theme registration and persistence.
- `src/language.rs`: supported syntax definitions and automatic detection.
- `src/calculation.rs`: inline calculation completions, variables, protected
  results, and hover values.
- `src/spellcheck.rs`: spellcheck preference and diagnostic decorations.
- `src/store.rs`: SQLite schema, reads, writes, and compatibility migrations.
- `themes/`: bundled GPUI Component themes.
- `.agents/skills/`: project-specific GPUI and Rust implementation guidance.

## Commands

Run the application:

```sh
cargo run
```

Build the macOS application bundle:

```sh
cargo package-app
```

Build the bundle and install or update `/Applications/Scratchpad.app`:

```sh
cargo install-app
```

Both tasks use `scripts/package-macos.sh`, which automatically installs the
project's pinned cargo-packager 0.11.8 when missing. The installation task
stages and validates the new bundle before replacing the existing app. Quit a
running Scratchpad instance before updating it. The bundle icon source and
generated macOS resource live in `resources/icons/`.

The repository pins Rust 1.95 in `rust-toolchain.toml`, matching the minimum
toolchain required by the current GPUI revision. Rustup installs it
automatically on the first project command.

Format the code:

```sh
cargo fmt --all
```

Check formatting without modifying files:

```sh
cargo fmt --all -- --check
```

Run the test suite:

```sh
cargo test --all-targets
```

Run the configured lints:

```sh
cargo clippy --all-targets --all-features -- -D warnings
```

Before handing off a code change, run the formatting check, tests, Clippy, and
`git diff --check`. Add focused unit tests for model, persistence, calculation,
or keybinding behavior when changing those areas.

## Development conventions

- Read and follow the applicable project skills before changing GPUI,
  GPUI Component, or Rust code:
  - `.agents/skills/gpui/`
  - `.agents/skills/gpui-component/`
  - `.agents/skills/rust-best-practices/`
- Do not use Superbeads skills or the `beads`/`bd` CLI in this repository.
- Preserve user data and stored preferences. Schema, database filename, or
  persistence-key changes require a tested compatibility migration.
- Keep block boundaries structural. Editing boundary-adjacent text must not
  merge blocks, and creating a block must not insert an editable extra line.
- Use GPUI's `secondary` modifier for Command on macOS and Control on Windows
  and Linux. Do not hard-code macOS-only shortcuts unless the behavior is
  genuinely platform-specific.
- Declare user actions in `BINDING_DEFINITIONS`, including their native menu
  section. Settings and the operating-system menu bar are generated from this
  shared registry; do not add a shortcut or menu item through a separate list.
- Put every configurable editor behavior in Settings and persist it through the
  existing preference system.
- Theme-aware colors must come from the active GPUI Component theme rather than
  fixed light or dark values.
- Avoid `unwrap` and `expect` in production code; the crate denies both through
  its Clippy configuration. Unsafe code is forbidden.

## Glossary

- **Block**: One independently styled, editable, syntax-aware section in the
  Scratchpad. Use `Block` in domain types, functions, fields, actions, settings,
  tests, persistence schema, and user-facing copy.
- **Scratchpad**: The application and its persisted collection of documents.
- **Document**: One named, persisted workspace containing an ordered collection
  of Blocks. Documents can be open as tabs, closed without deletion, renamed,
  reopened, or permanently deleted.
- **Editor buffer**: The encoded text for the active Document presented to the
  shared editor. It contains all of that Document's Blocks and internal,
  non-user-editable block separators.
- **Note**: Generic prose only when it does not refer to a Scratchpad block, such
  as third-party syntax metadata or example text. Do not use “note” as a synonym
  for the app's `Block` concept.
- **Legacy note identifier**: An old persisted filename, table name, or
  keybinding key retained only inside a compatibility migration. Keep these
  identifiers isolated from current APIs and user-facing copy.

New features and refactors must preserve this terminology distinction.
