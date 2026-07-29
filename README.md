# Scratchpad

A small, keyboard-first, multi-document scratchpad for Rust code and text
blocks on macOS, built with GPUI, GPUI Component, and SQLite.
Inspired by [Edna](https://github.com/kjk/edna).

## Run

```sh
cargo run
```

The database is created automatically in the macOS application-support
directory. There is no save command: edits are debounced, flushed at least
every two seconds while typing, and flushed again when the window loses focus
or the app quits.

## macOS app bundle

Install the pinned packaging tool once, then build the release application:

```sh
cargo install cargo-packager --version 0.11.8 --locked
cargo packager --release
```

The generated `Scratchpad.app` uses `resources/icons/icon.icns` in Finder,
Launchpad, and the Dock. The original 1024×1024 export is retained at
`resources/icons/icon.png`.

## Keys

- `⌘ N` creates a new document.
- `⌘ O` opens an existing document.
- `⌘ W` closes the active document without deleting it.
- `⌘ Enter` creates a block after the active block.
- `⌥ Enter` creates a block before the active block.
- `⇧ ⌘ Enter` creates a block at the end of the scratchpad.
- `⇧ ⌥ Enter` creates a block at the start of the scratchpad.
- `⌥ ⌘ Enter` splits the active block at the cursor.
- `⌘ L` opens the language and syntax selector.
- `⌘ A` selects the active block; press it again to select the whole scratchpad.
- Standard macOS editing, selection, clipboard, undo, and cursor movement keys
  are handled by GPUI Component's code editor.

The same bindings use Control on Windows and Linux, although only the macOS
build is currently targeted.
