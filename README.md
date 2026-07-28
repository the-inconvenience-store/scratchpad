# Scratchpad

A small, keyboard-first Rust and notes scratchpad for macOS, built with GPUI,
GPUI Component, and SQLite.

## Run

```sh
cargo run
```

The database is created automatically in the macOS application-support
directory. There is no save command: edits are debounced, flushed at least
every two seconds while typing, and flushed again when the window loses focus
or the app quits.

## Keys

- `⌘ Enter` creates a note below the active note and focuses it.
- `⌘ A` selects the active note; press it again to select the whole scratchpad.
- Standard macOS editing, selection, clipboard, undo, and cursor movement keys
  are handled by GPUI Component's code editor.

The same bindings use Control on Windows and Linux, although only the macOS
build is currently targeted.
