# Bundled themes

These theme definitions are vendored from the
[longbridge/gpui-component themes directory](https://github.com/longbridge/gpui-component/tree/main/themes)
at the revision pinned in `Cargo.toml`.

They are embedded into the Scratchpad binary and loaded through
`gpui_component::ThemeRegistry`, so themes remain available when the application
is launched outside the repository working directory.
