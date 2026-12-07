use std::{cell::Cell, rc::Rc};

use gpui::{
    AppContext as _, Context, Focusable as _, InteractiveElement as _, IntoElement,
    ParentElement as _, Styled as _, Window, px,
};
use gpui_component::{
    ActiveTheme as _, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogButtonProps,
    h_flex,
    input::{Input, InputState},
    menu::{ContextMenuExt as _, PopupMenuItem},
    tab::{Tab, TabBar},
    v_flex,
};

use crate::{
    app::{SCRATCHPAD_TITLE_BAR_HOVER_GROUP, Scratchpad},
    keybinds::{CloseDocument, CreateDocument, DeleteDocument, OpenDocument, RenameDocument},
    language::detect_syntax,
    model::{Block, BlockKind, encode_for_editor, layouts},
    store::{LiveTabs, StoreError, TabTransition},
    workspace::{DeletionMode, DocumentDeletion, DocumentResponse, DocumentTab, TabAction},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Document {
    pub id: i64,
    pub public_id: i64,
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
    pub(crate) fn execute_document_deletion(
        &mut self,
        command: DocumentDeletion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DocumentResponse {
        let (id, mode) = match command.prepare() {
            Ok(prepared) => prepared,
            Err(message) => return DocumentResponse::error("invalid_input", message),
        };
        let removes_active = self
            .documents
            .iter()
            .any(|doc| doc.public_id == id && doc.id == self.active_document_id);
        if removes_active {
            match &mode {
                DeletionMode::Preview { .. }
                    if self.dirty_since.is_some()
                        || self.editor_interaction_pending(window, cx) =>
                {
                    return DocumentResponse::error(
                        "busy",
                        "finish the edit and wait for autosave before previewing deletion",
                    );
                }
                DeletionMode::Confirm { .. } => {
                    if window.has_active_dialog(cx) || self.editor_interaction_pending(window, cx) {
                        return DocumentResponse::error(
                            "busy",
                            "finish the current dialog or editor interaction and retry",
                        );
                    }
                    if let Err(error) = self.settle_active_document(cx) {
                        return DocumentResponse::error(
                            "workspace_error",
                            format!("could not settle pending edits: {error}"),
                        );
                    }
                }
                DeletionMode::Preview { .. } => {}
            }
        }
        match mode.execute(&self.store, id, true) {
            Ok((response, tabs)) => {
                if let Some(tabs) = tabs {
                    self.publish_live_tabs(tabs, window, cx);
                }
                response
            }
            Err(error) => DocumentResponse::error("workspace_error", format!("{error:#}")),
        }
    }

    pub(crate) fn execute_document_tab(
        &mut self,
        command: DocumentTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DocumentResponse {
        let (row, action) = match command.prepare(&self.documents) {
            Ok(target) => target,
            Err((code, message)) => return DocumentResponse::error(code, message),
        };
        let switches_editor = match &action {
            TabAction::Open => true,
            TabAction::Close => row == self.active_document_id,
            TabAction::Rename(_) => false,
        };
        if switches_editor
            && (window.has_active_dialog(cx) || self.editor_interaction_pending(window, cx))
        {
            return DocumentResponse::error(
                "busy",
                "finish the current dialog or editor interaction and retry",
            );
        }
        let result = match action {
            TabAction::Open => self.switch_to_document(row, true, window, cx),
            TabAction::Close => self.close_tab(row, window, cx),
            TabAction::Rename(title) => self.rename_tab(row, title, cx),
        };
        match result {
            Ok(()) => DocumentTab::response(&self.documents, row, Some(self.active_document_id)),
            Err(error) => DocumentResponse::error("workspace_error", format!("{error:#}")),
        }
    }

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
        if save_current && let Err(error) = self.settle_active_document(cx) {
            eprintln!("Could not save the current document: {error}");
            return;
        }
        match self.store.create_document() {
            Ok(document) => {
                self.documents.push(document.clone());
                self.active_document_id = document.id;
                self.replace_active_document(vec![Block::empty_text()], window, cx);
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
                    let public_id = document.public_id;
                    Button::new(format!("open-document-{public_id}"))
                        .ghost()
                        .label(document.title.clone())
                        .on_click(move |_, window, cx| {
                            view.update(cx, |this, cx| {
                                if let Some(row) = this.document_row(public_id) {
                                    this.open_document(row, window, cx);
                                }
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
                    .invisible()
                    .group_hover(SCRATCHPAD_TITLE_BAR_HOVER_GROUP, |actions| {
                        actions.visible()
                    })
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
                    ),
            )
            .into_any_element()
    }

    fn open_document(&mut self, document_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(error) = self.switch_to_document(document_id, true, window, cx) {
            eprintln!("Could not open document: {error}");
        }
    }

    fn switch_to_document(
        &mut self,
        document_id: i64,
        save_current: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), StoreError> {
        if document_id == self.active_document_id {
            self.editor.focus_handle(cx).focus(window, cx);
            return Ok(());
        }
        if save_current {
            self.settle_active_document(cx)?;
        }
        let tabs = self
            .store
            .transition_live_tab(TabTransition::Open(document_id))?;
        self.publish_live_tabs(tabs, window, cx);
        Ok(())
    }

    fn close_document(&mut self, document_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(error) = self.close_tab(document_id, window, cx) {
            eprintln!("Could not close document: {error}");
        }
    }

    fn close_tab(
        &mut self,
        document_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), StoreError> {
        let was_active = document_id == self.active_document_id;
        if was_active {
            self.settle_active_document(cx)?;
        }
        let tabs = self
            .store
            .transition_live_tab(TabTransition::Close(document_id))?;
        self.publish_live_tabs(tabs, window, cx);
        Ok(())
    }

    fn publish_live_tabs(&mut self, tabs: LiveTabs, window: &mut Window, cx: &mut Context<Self>) {
        self.documents = tabs.documents;
        if let Some((next, blocks)) = tabs.open_editor {
            self.active_document_id = next;
            self.replace_active_document(blocks, window, cx);
        } else {
            cx.notify();
        }
    }

    fn rename_tab(
        &mut self,
        document_id: i64,
        title: String,
        cx: &mut Context<Self>,
    ) -> Result<(), StoreError> {
        self.store.rename_document(document_id, &title)?;
        if let Some(document) = self
            .documents
            .iter_mut()
            .find(|document| document.id == document_id)
        {
            document.title = title;
        }
        cx.notify();
        Ok(())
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
        let public_id = document.public_id;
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
                            let Some(row) = this.document_row(public_id) else {
                                return true;
                            };
                            if let Err(error) = this.rename_tab(row, title, cx) {
                                eprintln!("Could not rename document: {error}");
                                return false;
                            }
                            true
                        })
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
        let public_id = document.public_id;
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
                        if let Some(row) = this.document_row(public_id) {
                            this.delete_document(row, window, cx);
                        }
                    });
                    true
                })
        });
    }

    fn document_row(&self, public_id: i64) -> Option<i64> {
        self.documents
            .iter()
            .find(|document| document.public_id == public_id)
            .map(|document| document.id)
    }

    fn delete_document(&mut self, document_id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let was_active = document_id == self.active_document_id;
        if was_active {
            self.save_task.take();
            self.dirty_since = None;
            self.dirty_block_ids.clear();
            self.settled_whiteboards.clear();
            self.settled_assignment_bounds.clear();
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
        let next = self
            .open_documents()
            .first()
            .map(|document| document.id)
            .or_else(|| self.documents.first().map(|document| document.id));
        if let Some(next) = next {
            if let Err(error) = self.switch_to_document(next, false, window, cx) {
                eprintln!("Could not open a different document: {error}");
            }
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
            blocks.push(Block::empty_text());
        }
        for block in &mut blocks {
            if block.kind == BlockKind::Text && !block.syntax_manually_selected {
                block.syntax = detect_syntax(&block.body).id.to_owned();
            }
        }
        let document: gpui::SharedString = encode_for_editor(&blocks, self.whiteboard_rows).into();
        self.blocks = blocks;
        self.editing_whiteboard = None;
        self.rebuild_whiteboards(cx);
        self.block_layouts = layouts(&document);
        self.editor_document = document.clone();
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
        self.dirty_block_ids.clear();
        self.settled_whiteboards.clear();
        self.settled_assignment_bounds.clear();
        self.save_task.take();
        self.clear_calculations(cx);
        self.refresh_syntax_decorations(cx);
        self.schedule_spellcheck(cx);
        self.schedule_calculations(window, cx);
        self.request_editor_layout_refresh();
        cx.notify();
    }

    pub(crate) fn settle_active_document(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<(), StoreError> {
        if self.dirty_since.is_none() {
            return Ok(());
        }
        self.save_task.take();
        self.serialize_dirty_whiteboards_now();
        let changed_block_count = self.changed_block_count();
        let saved = match self.store.save_document(
            self.active_document_id,
            self.blocks.clone(),
            changed_block_count,
            &self.settled_assignment_bounds,
        ) {
            Ok(saved) => saved,
            Err(error) => {
                self.mark_dirty_and_schedule_save(cx);
                return Err(error);
            }
        };
        self.blocks = saved;
        self.dirty_since = None;
        self.dirty_block_ids.clear();
        self.settled_whiteboards.clear();
        self.settled_assignment_bounds.clear();
        Ok(())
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
