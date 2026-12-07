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

Build a release application bundle:

```sh
cargo package-app
```

Build and install or update Scratchpad in `/Applications`:

```sh
cargo install-app
```

The packaging task installs the pinned `cargo-packager` version automatically
when needed. The repository's Rust toolchain is also pinned and bootstrapped by
rustup. Quit Scratchpad before running the installation task.

The generated `Scratchpad.app` uses `resources/icons/icon.icns` in Finder,
Launchpad, and the Dock. The original 1024×1024 export is retained at
`resources/icons/icon.png`.

Enable the `sp` command in Scratchpad’s **Settings → Integrations**. After
updating from an older release, enable it again to replace the legacy launcher.
`sp` opens Scratchpad, `sp <file>` imports a file into the active document,
and `sp --help` and `sp --version` work without opening the app.
Use `sp open -- <file>` for a filename that looks like an option or command.
Use `sp doc list --json` to find document IDs, then `sp doc get <id> --json`
to read metadata without opening or selecting a tab.
Use `sp doc create --idempotency-key <key> --title <title>` to create a
closed document. Repeat the same request with the same key to recover its ID.

## Performance benchmarks

Run all checked-in headless usage and stress workloads with:

```sh
python3 scripts/run-benchmarks.py
```

The harness records memory, CPU, and disk-throughput samples as machine-readable
JSON. See [`benchmarks/README.md`](benchmarks/README.md) for repeated runs,
scenario definitions, and the result schema.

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
