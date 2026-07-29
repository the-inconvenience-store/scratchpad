mod app;
mod editor;
mod editor_preferences;
mod keybinds;
mod language;
mod model;
mod settings;
mod store;

use anyhow::{Context as _, Result};
use gpui::{App, AppContext as _, Bounds, WindowBounds, WindowOptions, px, size};
use gpui_component::{Root, TitleBar};

use crate::{
    app::Scratchpad,
    editor_preferences::EditorPreferences,
    keybinds::{KeybindingConfig, QuitScratchpad},
    store::Store,
};

fn run() -> Result<()> {
    let store = Store::open_default().context("failed to open the Scratchpad database")?;
    let notes = store.load().context("failed to load notes")?;
    let keybindings =
        KeybindingConfig::load(&store).context("failed to load keyboard shortcuts")?;
    let editor_preferences =
        EditorPreferences::load(&store).context("failed to load editor settings")?;

    gpui_platform::application().run(move |cx: &mut App| {
        gpui_component::init(cx);
        keybinds::install(&keybindings, cx);
        cx.on_action(|_: &QuitScratchpad, cx| cx.quit());

        let window_options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(860.0), px(680.0)),
                cx,
            ))),
            app_id: Some("dev.scratchpad.Scratchpad".to_owned()),
            titlebar: Some(TitleBar::title_bar_options()),
            ..Default::default()
        };

        let notes_for_window = notes.clone();
        let store_for_window = store.clone();
        let keybindings_for_window = keybindings.clone();
        let editor_preferences_for_window = editor_preferences.clone();
        if let Err(error) = cx.open_window(window_options, move |window, cx| {
            let view = cx.new(|cx| {
                Scratchpad::new(
                    notes_for_window,
                    store_for_window,
                    keybindings_for_window,
                    editor_preferences_for_window,
                    window,
                    cx,
                )
            });
            cx.new(|cx| Root::new(view, window, cx))
        }) {
            eprintln!("failed to open Scratchpad window: {error}");
            cx.quit();
        }
    });

    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("Scratchpad could not start: {error:#}");
    }
}
