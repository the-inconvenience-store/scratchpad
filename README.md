# Scratchpad

A small, keyboard-first scratchpad for Rust code and text blocks on macOS,
built with GPUI, GPUI Component, and SQLite.

## Run

```sh
cargo run
```

The database is created automatically in the macOS application-support
directory. There is no save command: edits are debounced, flushed at least
every two seconds while typing, and flushed again when the window loses focus
or the app quits.

## Keys

- `⌘ Enter` creates a block below the active block and focuses it.
- `⌘ A` selects the active block; press it again to select the whole scratchpad.
- Standard macOS editing, selection, clipboard, undo, and cursor movement keys
  are handled by GPUI Component's code editor.

The same bindings use Control on Windows and Linux, although only the macOS
build is currently targeted.
