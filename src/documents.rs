use std::{cell::Cell, rc::Rc};

use gpui::{
    AppContext as _, Context, Entity, Focusable as _, IntoElement, ParentElement as _, Styled as _,
    Window, px,
};
use gpui_component::{
    ActiveTheme as _, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogButtonProps,
    h_flex,
    input::{Input, InputState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
    tab::{Tab, TabBar},
    v_flex,
};

use crate::{
    app::Scratchpad,
    keybinds::{CloseDocument, CreateDocument, DeleteDocument, OpenDocument, RenameDocument},
    language::detect_syntax,
    model::{Block, encode, layouts},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Document {
    pub id: i64,
    pub title: String,
    pub tab_position: Option<i64>,
    pub active: bool,
}

impl Document {
    pub fn is_open(&self) -> bool {
        self.tab_position.is_some()
    }
}

impl Scratchpad {
    pub(crate) fn create_document(
        &mut self,
        _: &CreateDocument,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.create_document_internal(true, window, cx);
    }

    fn create_document_internal(
        &mut self,
        save_current: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if save_current {
            self.save_active_document();
        }
        match self.store.create_document() {
            Ok(document) => {
                self.documents.push(document.clone());
                self.active_document_id = document.id;
                self.replace_active_document(vec![empty_block()], window, cx);
            }
            Err(error) => eprintln!("Could not create document: {error}"),
        }
    }

    pub(crate) fn open_document_picker(
        &mut self,
        _: &OpenDocument,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let closed = self
            .documents
            .iter()
            .filter(|document| !document.is_open())
            .cloned()
            .collect::<Vec<_>>();
        if closed.is_empty() {
            window.open_alert_dialog(cx, |dialog, _, _| {
                dialog
                    .title("Open document")
                    .description("Every document is already open.")
            });
            return;
        }

        let view = cx.entity();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title("Open document")
                .w(px(420.0))
                .child(v_flex().gap_1().children(closed.iter().map(|document| {
                    let view = view.clone();
                    let document_id = document.id;
                    Button::new(format!("open-document-{document_id}"))
                        .ghost()
                        .label(document.title.clone())
                        .on_click(move |_, window, cx| {
                            view.update(cx, |this, cx| {
                                this.open_document(document_id, window, cx);
                            });
                            window.close_dialog(cx);
                        })
                })))
        });
    }

    pub(crate) fn rename_active_document(
        &mut self,
        _: &RenameDocument,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_rename_dialog(self.active_document_id, window, cx);
    }

    pub(crate) fn close_active_document(
        &mut self,
        _: &CloseDocument,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_document(self.active_document_id, window, cx);
    }

    pub(crate) fn delete_active_document(
        &mut self,
        _: &DeleteDocument,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm_delete_document(self.active_document_id, window, cx);
    }

    pub(crate) fn render_document_tabs(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let open_documents = self.open_documents();
        let active_index = open_documents
            .iter()
            .position(|document| document.id == self.active_document_id)
            .unwrap_or(0);
        let view = cx.entity();
        let tabs = open_documents
            .iter()
            .map(|document| {
                let document_id = document.id;
                let close_view = view.clone();
                let rename_view = view.clone();
                let delete_view = view.clone();
                let tab_content =
                    h_flex()
                        .child(document.title.clone())
                        .context_menu(move |menu, window, _| {
                            let rename_view = rename_view.clone();
                            let delete_view = delete_view.clone();
                            menu.item(PopupMenuItem::new("Rename…").on_click(window.listener_for(
                                &rename_view,
                                move |this, _, window, cx| {
                                    this.open_rename_dialog(document_id, window, cx);
                                },
                            )))
                            .item(
                                PopupMenuItem::new("Delete…").on_click(window.listener_for(
                                    &delete_view,
                                    move |this, _, window, cx| {
                                        this.confirm_delete_document(document_id, window, cx);
                                    },
                                )),
                            )
                        });
                Tab::new().child(tab_content).suffix(
                    Button::new(format!("close-document-{document_id}"))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            close_view.update(cx, |this, cx| {
                                this.close_document(document_id, window, cx);
                            });
                        }),
                )
            })
            .collect::<Vec<_>>();

        let select_view = view.clone();
        let add_view = view.clone();
        let library_view = view.clone();
        TabBar::new("document-tabs")
            .h_full()
            .bg(cx.theme().tokens.title_bar)
            .selected_index(active_index)
            .on_click(move |index, window, cx| {
                let document_id = select_view
                    .read(cx)
                    .open_documents()
                    .get(*index)
                    .map(|document| document.id);
                if let Some(document_id) = document_id {
                    select_view.update(cx, |this, cx| {
                        this.open_document(document_id, window, cx);
                    });
                }
            })
            .children(tabs)
            .suffix(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("create-document")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .on_click(move |_, window, cx| {
                                add_view.update(cx, |this, cx| {
                                    this.create_document(&CreateDocument, window, cx);
                                });
                            }),
                    )
                    .child(self.render_document_library_button(library_view)),
            )
            .into_any_element()
    }

    fn render_document_library_button(&self, view: Entity<Self>) -> gpui::AnyElement {
        let closed = self
            .documents
            .iter()
            .filter(|document| !document.is_open())
            .cloned()
            .collect::<Vec<_>>();
        Button::new("document-library")
            .ghost()
            .xsmall()
            .icon(IconName::FolderOpen)
            .dropdown_menu(move |menu, window, _| {
                if closed.is_empty() {
                    return menu.item(PopupMenuItem::new("Every document is open").disabled(true));
                }
                closed.iter().fold(menu, |menu, document| {
                    let view = view.clone();
                    let document_id = document.id;
                    menu.item(PopupMenuItem::new(document.title.clone()).on_click(
                        window.listener_for(&view, move |this, _, window, cx| {
                            this.open_document(document_id, window, cx);
                        }),
                    ))
                })
            })
            .into_any_element()
    }

    fn open_document(&mut self, document_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_to_document(document_id, true, window, cx);
    }

    fn switch_to_document(
        &mut self,
        document_id: i64,
        save_current: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if document_id == self.active_document_id {
            self.editor.focus_handle(cx).focus(window, cx);
            return;
        }
        if save_current {
            self.save_active_document();
        }
        match self
            .store
            .activate_document(document_id)
            .and_then(|_| self.store.load_document(document_id))
        {
            Ok(blocks) => {
                self.active_document_id = document_id;
                let next_tab_position = self
                    .documents
                    .iter()
                    .filter_map(|document| document.tab_position)
                    .max()
                    .map_or(0, |position| position + 1);
                if let Some(document) = self
                    .documents
                    .iter_mut()
                    .find(|document| document.id == document_id)
                    && document.tab_position.is_none()
                {
                    document.tab_position = Some(next_tab_position);
                }
                for document in &mut self.documents {
                    document.active = document.id == document_id;
                }
                self.replace_active_document(blocks, window, cx);
            }
            Err(error) => eprintln!("Could not open document: {error}"),
        }
    }

    fn close_document(&mut self, document_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if document_id == self.active_document_id {
            self.save_active_document();
        }
        if let Err(error) = self.store.close_document(document_id) {
            eprintln!("Could not close document: {error}");
            return;
        }
        if let Some(document) = self
            .documents
            .iter_mut()
            .find(|document| document.id == document_id)
        {
            document.tab_position = None;
            document.active = false;
        }
        if document_id != self.active_document_id {
            cx.notify();
            return;
        }

        if let Some(next_id) = self.open_documents().first().map(|document| document.id) {
            self.switch_to_document(next_id, false, window, cx);
        } else {
            self.create_document_internal(false, window, cx);
        }
    }

    fn open_rename_dialog(
        &mut self,
        document_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(document) = self
            .documents
            .iter()
            .find(|document| document.id == document_id)
        else {
            return;
        };
        let title = document.title.clone();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(title)
                .placeholder("Document name")
        });
        let view = cx.entity();
        let initialized = Rc::new(Cell::new(false));
        window.open_alert_dialog(cx, move |dialog, window, cx| {
            if !initialized.replace(true) {
                input.update(cx, |input, cx| {
                    input.focus(window, cx);
                    let len = input.value().len();
                    input.set_selected_range(0..len, cx);
                });
            }
            dialog
                .title("Rename document")
                .child(Input::new(&input))
                .confirm()
                .button_props(
                    DialogButtonProps::default()
                        .ok_text("Rename")
                        .show_cancel(true),
                )
                .on_ok({
                    let input = input.clone();
                    let view = view.clone();
                    move |_, _, cx| {
                        let title = input.read(cx).value().trim().to_owned();
                        if title.is_empty() {
                            return false;
                        }
                        view.update(cx, |this, cx| {
                            match this.store.rename_document(document_id, &title) {
                                Ok(()) => {
                                    if let Some(document) = this
                                        .documents
                                        .iter_mut()
                                        .find(|document| document.id == document_id)
                                    {
                                        document.title = title;
                                    }
                                    cx.notify();
                                }
                                Err(error) => eprintln!("Could not rename document: {error}"),
                            }
                        });
                        true
                    }
                })
        });
    }

    fn confirm_delete_document(
        &mut self,
        document_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(document) = self
            .documents
            .iter()
            .find(|document| document.id == document_id)
        else {
            return;
        };
        let title = document.title.clone();
        let view = cx.entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let delete_view = view.clone();
            dialog
                .title("Delete document?")
                .description(format!(
                    "“{title}” and all of its blocks will be permanently deleted."
                ))
                .confirm()
                .button_props(
                    DialogButtonProps::default()
                        .ok_text("Delete")
                        .show_cancel(true),
                )
                .on_ok(move |_, window, cx| {
                    delete_view.update(cx, |this, cx| {
                        this.delete_document(document_id, window, cx);
                    });
                    true
                })
        });
    }

    fn delete_document(&mut self, document_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let was_active = document_id == self.active_document_id;
        if was_active {
            self.save_task.take();
            self.dirty_since = None;
        }
        if let Err(error) = self.store.delete_document(document_id) {
            eprintln!("Could not delete document: {error}");
            return;
        }
        self.documents.retain(|document| document.id != document_id);

        if !was_active {
            cx.notify();
            return;
        }
        if let Some(next_id) = self.open_documents().first().map(|document| document.id) {
            self.switch_to_document(next_id, false, window, cx);
        } else if let Some(next_id) = self.documents.first().map(|document| document.id) {
            self.switch_to_document(next_id, false, window, cx);
        } else {
            self.create_document_internal(false, window, cx);
        }
    }

    fn replace_active_document(
        &mut self,
        mut blocks: Vec<Block>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if blocks.is_empty() {
            blocks.push(empty_block());
        }
        for block in &mut blocks {
            if !block.syntax_manually_selected {
                block.syntax = detect_syntax(&block.body).id.to_owned();
            }
        }
        let document = encode(&blocks);
        self.blocks = blocks;
        self.block_layouts = layouts(&document);
        self.syntax_styles = self
            .blocks
            .iter()
            .map(|block| Self::build_block_syntax_styles(block, cx))
            .collect();
        self.switching_document = true;
        self.editor.update(cx, |editor, cx| {
            editor.set_value(document, window, cx);
            editor.set_selected_range(0..0, cx);
            editor.focus(window, cx);
        });
        self.switching_document = false;
        self.pending_block_boundary_move = None;
        self.dirty_since = None;
        self.save_task.take();
        self.clear_calculations(cx);
        self.refresh_syntax_decorations(cx);
        self.schedule_spellcheck(cx);
        self.schedule_calculations(window, cx);
        self.request_editor_layout_refresh();
        cx.notify();
    }

    fn save_active_document(&mut self) {
        self.save_task.take();
        if let Err(error) = self
            .store
            .save_document(self.active_document_id, &self.blocks)
        {
            eprintln!("Scratchpad save failed: {error}");
        } else {
            self.dirty_since = None;
        }
    }

    fn open_documents(&self) -> Vec<&Document> {
        let mut documents = self
            .documents
            .iter()
            .filter(|document| document.is_open())
            .collect::<Vec<_>>();
        documents.sort_by_key(|document| document.tab_position);
        documents
    }
}

fn empty_block() -> Block {
    Block {
        id: None,
        body: String::new(),
        syntax: "text".to_owned(),
        syntax_manually_selected: false,
    }
}
