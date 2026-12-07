mod app;
mod benchmark;
mod block_structure;
mod calculation;
mod cli;
mod cli_docs;
mod collaboration;
mod diagnostics_cli;
mod documents;
mod editor;
mod editor_preferences;
mod footer;
mod global_capture;
mod keybind_cli;
mod keybinds;
mod language;
mod model;
mod portable;
mod preferences_cli;
mod search_cli;
mod settings;
mod skills_cli;
mod spellcheck;
mod store;
mod theme_preferences;
mod whiteboard;
mod whiteboard_apply;
mod whiteboard_cli;
mod whiteboard_digest;
mod whiteboard_layout;
mod whiteboard_render;
mod whiteboard_revert;
mod whiteboard_templates;
mod whiteboard_watch;
mod workspace;

use std::process::ExitCode;

use anyhow::{Context as _, Result};
use gpui::{App, AppContext as _, Bounds, WindowBounds, WindowOptions, px, size};
use gpui_component::{Root, TitleBar};
use gpui_component_assets::Assets;

use crate::{
    app::{Scratchpad, ScratchpadInit},
    calculation::{install_calculations, load_currency_rates},
    editor_preferences::EditorPreferences,
    global_capture::GlobalCaptureService,
    keybinds::{KeybindingConfig, QuitScratchpad},
    settings::install_settings_action,
    spellcheck::install_spellcheck_preference,
    theme_preferences::{ThemePreference, install_bundled_themes},
    workspace::{DocumentCommand, Workspace},
};

fn run_app() -> Result<()> {
    let mut owner = Workspace::discover()?.acquire()?;
    let store = owner.open_store()?;
    let mut documents = store.load_documents().context("failed to load documents")?;
    let active_document = documents
        .iter()
        .find(|document| document.active)
        .or_else(|| documents.iter().find(|document| document.is_open()))
        .or_else(|| documents.first())
        .context("Scratchpad did not create a default document")?;
    let active_document_id = active_document.id;
    if !active_document.active || !active_document.is_open() {
        store
            .activate_document(active_document_id)
            .context("could not reopen the initial document")?;
        documents = store
            .load_documents()
            .context("failed to reload documents")?;
    }
    let blocks = store
        .load_document(active_document_id)
        .context("failed to load blocks")?;
    let keybindings =
        KeybindingConfig::load(&store).context("failed to load keyboard shortcuts")?;
    let editor_preferences =
        EditorPreferences::load(&store).context("failed to load editor settings")?;
    let theme_preference =
        ThemePreference::load(&store).context("failed to load theme preference")?;

    let (open_tx, open_rx) = async_channel::unbounded();
    let (document_server, document_requests) = owner.listen()?;
    let application = gpui_platform::application().with_assets(Assets);
    application.on_open_urls(move |urls| {
        if let Err(error) = open_tx.try_send(urls) {
            eprintln!("Scratchpad could not queue files to import: {error}");
        }
    });
    application.run(move |cx: &mut App| {
        let mut document_server = Some(document_server);
        cx.on_app_quit(move |cx| {
            let server = document_server.take();
            cx.background_executor().spawn(async move { drop(server) })
        })
        .detach();
        gpui_component::init(cx);
        install_calculations(editor_preferences.calculations, cx);
        load_currency_rates(cx);
        install_spellcheck_preference(editor_preferences.spellcheck, cx);
        if let Err(error) = install_bundled_themes(cx) {
            eprintln!("failed to load bundled themes: {error:#}");
        }
        let mut theme_preference = theme_preference.clone();
        theme_preference.validate(cx);
        theme_preference.apply(cx);
        install_settings_action(cx);
        keybinds::install(&keybindings, cx);
        cx.on_action(|_: &QuitScratchpad, cx| cx.quit());
        let global_capture = GlobalCaptureService::start(
            editor_preferences.capture_selected_text,
            keybindings.binding(keybinds::BindingId::CaptureSelectedText),
        );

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

        let blocks_for_window = blocks.clone();
        let documents_for_window = documents.clone();
        let store_for_window = store.clone();
        let keybindings_for_window = keybindings.clone();
        let editor_preferences_for_window = editor_preferences.clone();
        let theme_preference_for_window = theme_preference.clone();
        let global_capture_for_window = global_capture.clone();
        let open_rx_for_window = open_rx.clone();
        let document_requests = document_requests.clone();
        let query_store = store.clone();
        if let Err(error) = cx.open_window(window_options, move |window, cx| {
            let view = cx.new(|cx| {
                let mut scratchpad = Scratchpad::new(
                    ScratchpadInit {
                        blocks: blocks_for_window,
                        documents: documents_for_window,
                        active_document_id,
                        store: store_for_window,
                        keybindings: keybindings_for_window,
                        editor_preferences: editor_preferences_for_window,
                        theme_preference: theme_preference_for_window,
                        global_capture: global_capture_for_window,
                        focus_editor: true,
                    },
                    window,
                    cx,
                );
                scratchpad.start_cli_open_task(open_rx_for_window, window, cx);
                scratchpad
            });
            view.update(cx, |_, cx| cx.spawn_in(window, async move |document_view, cx| {
                while let Ok(workspace::LiveQuery { query, reply }) = document_requests.recv().await
                {
                    let response = match query {
                        DocumentCommand::Read(query) => match document_view.update(cx, |this, _| {
                            query.resolve(&this.documents, Some(this.active_document_id))
                        }) {
                            Ok(response) => response,
                            Err(_) => {
                                let store = query_store.clone();
                                cx.background_executor()
                                    .spawn(async move {
                                        query.resolve_stored(&store).unwrap_or_else(|error| {
                                            workspace::DocumentResponse::error(
                                                "workspace_error",
                                                format!("{error:#}"),
                                            )
                                        })
                                    })
                                    .await
                            }
                        },
                        DocumentCommand::Write(write) => {
                            let store = query_store.clone();
                            match cx
                                .background_executor()
                                .spawn(async move { write.execute(&store) })
                                .await
                            {
                                Ok((response, document)) => {
                                    if let Some(document) = document {
                                        let _ = document_view.update(cx, |this, cx| {
                                            if !this.documents.iter().any(|candidate| candidate.id == document.id) {
                                                this.documents.push(document);
                                                cx.notify();
                                            }
                                        });
                                    }
                                    response
                                }
                                Err(error) => workspace::DocumentResponse::error(
                                    "workspace_error",
                                    format!("{error:#}"),
                                ),
                            }
                        }
                        DocumentCommand::Export(command) => {
                            if let Ok(Some(error)) = document_view.update_in(cx, |this,window,cx| this.settle_content_read(|active|command.reads_document(active),window,cx)) {
                                let _ = reply.send(error);
                                continue;
                            }
                            let store = query_store.clone();
                            cx.background_executor().spawn(async move {
                                command.execute(&store).unwrap_or_else(|error| workspace::DocumentResponse::error("export_error",format!("{error:#}")))
                            }).await
                        }
                        DocumentCommand::Tab(command) => document_view
                            .update_in(cx, |this, window, cx| this.execute_document_tab(command, window, cx))
                            .unwrap_or_else(|_| workspace::DocumentResponse::error("busy", "Scratchpad is closing; retry the tab command")),
                        DocumentCommand::Deletion(command) => document_view
                            .update_in(cx, |this, window, cx| this.execute_document_deletion(command, window, cx))
                            .unwrap_or_else(|_| workspace::DocumentResponse::error("busy", "reopen the Scratchpad window or quit before deleting a document")),
                        DocumentCommand::Whiteboard(command) => {
                            if let Ok(Some(error)) = document_view.update_in(cx, |this, window, cx| this.settle_content_read(|active| command.reads_document(active), window, cx)) {
                                let _ = reply.send(error);
                                continue;
                            }
                            let store = query_store.clone();
                            cx.background_executor().spawn(async move {
                                command.execute(&store).unwrap_or_else(|error| workspace::DocumentResponse::error("workspace_error", format!("{error:#}")))
                            }).await
                        }
                        DocumentCommand::Apply(command) => document_view
                            .update_in(cx, |this, window, cx| this.execute_whiteboard_apply_command(command, window, cx))
                            .unwrap_or_else(|_| workspace::DocumentResponse::error("busy", "Scratchpad is closing; retry with the original idempotency key")),
                        DocumentCommand::History(command) => document_view
                            .update_in(cx, |this, window, cx| this.execute_whiteboard_revert(command, window, cx))
                            .unwrap_or_else(|_| workspace::DocumentResponse::error("busy", "Scratchpad is closing; retry with the original idempotency key")),
                        DocumentCommand::Session(command) =>
                            collaboration::dispatch_session_request(command, &document_view, cx).await,
                        DocumentCommand::Watch(command) => {
                            let store = query_store.clone();
                            cx.background_executor().spawn(async move {
                                command.execute(&store).unwrap_or_else(|error| workspace::DocumentResponse::error("workspace_error", format!("{error:#}")))
                            }).await
                        }
                        DocumentCommand::Journal(command) => {
                            let store = query_store.clone();
                            cx.background_executor().spawn(async move {
                                command.execute(&store).unwrap_or_else(|error| workspace::DocumentResponse::error("workspace_error", format!("{error:#}")))
                            }).await
                        }
                        DocumentCommand::Theme(command) => {
                            let store = query_store.clone();
                            cx.background_executor().spawn(async move {
                                command.execute(&store).unwrap_or_else(|error| workspace::DocumentResponse::error("workspace_error", format!("{error:#}")))
                            }).await
                        }
                        DocumentCommand::Preferences(command) =>
                            preferences_cli::dispatch_preference(command, &document_view, cx),
                        DocumentCommand::Keybindings(command) =>
                            keybind_cli::dispatch_keybinding(command, &document_view, cx),
                        DocumentCommand::Diagnostics(command) => {
                            let store = query_store.clone();
                            let rates = document_view.update(cx, |_, cx| calculation::calculation_snapshot(cx).1).unwrap_or_default();
                            cx.background_executor().spawn(async move {
                                command.execute(&store, rates).unwrap_or_else(|error| workspace::DocumentResponse::error("workspace_error", format!("{error:#}")))
                            }).await
                        }
                        DocumentCommand::Search(command) => {
                            let live = document_view.update(cx, |this, _| {
                                this.documents.iter().find(|document| document.id == this.active_document_id)
                                    .map_or(Ok(None), |active| command.capture_active(&this.store, active, &this.blocks))
                            });
                            let live = match live {
                                Ok(Ok(live)) => live,
                                Ok(Err(error)) => {
                                    let _ = reply.send(workspace::DocumentResponse::error("workspace_error", format!("{error:#}")));
                                    continue;
                                }
                                Err(_) => {
                                    let _ = reply.send(workspace::DocumentResponse::error("busy", "reopen the Scratchpad window or quit to search headlessly"));
                                    continue;
                                }
                            };
                            let store = query_store.clone();
                            cx.background_executor().spawn(async move {
                                command.execute(&store, live).unwrap_or_else(|error| workspace::DocumentResponse::error("workspace_error", format!("{error:#}")))
                            }).await
                        }
                        DocumentCommand::BlockStructure(command) => {
                            match command.prepare() {
                                Ok(request) => document_view.update_in(cx, |this, window, cx| {
                                    this.execute_block_structure(request, window, cx)
                                }).unwrap_or_else(|_| workspace::DocumentResponse::error("busy", "Scratchpad is closing; retry the request")),
                                Err(message) => workspace::DocumentResponse::error("invalid_input", message),
                            }
                        }
                        DocumentCommand::TextBlock(command) => {
                            let mut pending = Some(command);
                            let live = document_view.update_in(cx, |this, window, cx| {
                                let command = pending.as_ref()?;
                                let active = this.documents.iter().find(|document| document.id == this.active_document_id)?;
                                let settle_active = command.settles_active_document(active.public_id);
                                if command.is_update() || settle_active {
                                    return pending.take().map(|command| this.execute_text_block(command, settle_active, window, cx));
                                }
                                command.resolve_live(&this.store, active.public_id, &this.blocks)
                            });
                            match (live, pending) {
                                (Ok(Some(response)), _) => response,
                                (_, Some(command)) if !command.is_update() => {
                                    let store = query_store.clone();
                                    cx.background_executor().spawn(async move {
                                        command.execute_stored(&store).unwrap_or_else(|error| workspace::DocumentResponse::error("workspace_error", format!("{error:#}")))
                                    }).await
                                }
                                _ => workspace::DocumentResponse::error("busy", "Scratchpad is closing; retry with the original idempotency key"),
                            }
                        }
                    };
                    let _ = reply.send(response);
                }
            }).detach());
            cx.new(|cx| Root::new(view, window, cx))
        }) {
            eprintln!("failed to open Scratchpad window: {error}");
            cx.quit();
        }
    });

    Ok(())
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == cli::ENTRY_ARG) {
        return match cli::run(args.collect()) {
            Ok(status) => status,
            Err(error) => {
                eprintln!("sp: {error:#}");
                ExitCode::FAILURE
            }
        };
    }

    let result = benchmark::command_from_env().and_then(|command| match command {
        Some(command) => benchmark::run(command),
        None => run_app(),
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Scratchpad could not start: {error:#}");
            ExitCode::FAILURE
        }
    }
}
