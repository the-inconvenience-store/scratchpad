use std::rc::Rc;

use gpui::{
    App, AppContext as _, ClipboardItem, Context, Entity, EntityId, Focusable as _, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, ParentElement as _, Pixels, Styled as _, Window,
    div,
};
use gpui_component::{ActiveTheme as _, RopeExt as _, Theme};
use gpui_whiteboard::{
    BoardThumbnailView, LocalThumbnailSnapshot, Scene, WhiteboardStyle, WhiteboardStyleFn,
    WhiteboardView,
};

use crate::{
    app::{SCRATCHPAD_TITLE_BAR_HEIGHT, Scratchpad},
    model::BlockKind,
};

pub(crate) const WHITEBOARD_CONTEXT: &str = "Whiteboard";

pub(crate) fn style_from_theme(theme: &Theme) -> WhiteboardStyle {
    WhiteboardStyle {
        bg: theme.background,
        grid: theme.border.opacity(0.55),
        text: theme.muted_foreground,
        ink: theme.foreground,
        panel: theme.popover.opacity(0.94),
        panel_strong: theme.popover,
        accent: theme.primary,
        selection: theme.primary,
        swatches: vec![
            theme.foreground,
            theme.primary,
            theme.success,
            theme.warning,
            theme.danger,
        ],
    }
}

impl Scratchpad {
    pub(crate) fn rebuild_whiteboards(&mut self, cx: &mut Context<Self>) {
        let parent = cx.entity().downgrade();
        let style = self.whiteboard_style_fn();
        let preview_size = self.whiteboard_preview_size();
        self.whiteboards.clear();
        self.whiteboard_thumbnails.clear();

        for block in &self.blocks {
            if block.kind != BlockKind::Whiteboard {
                self.whiteboards.push(None);
                self.whiteboard_thumbnails.push(None);
                continue;
            }

            let scene = Scene::from_json(&block.body);
            let board_style = style.clone();
            let board = cx.new(|cx| WhiteboardView::new(scene.clone(), board_style, cx));
            let board_id = board.entity_id();
            board.update(cx, |board, _| {
                let parent = parent.clone();
                board.set_on_change(Rc::new(move |scene_json, _, cx| {
                    let _ = parent.update(cx, |scratchpad, cx| {
                        scratchpad.whiteboard_changed(board_id, scene_json, cx);
                    });
                }));
                board.set_on_copy(Rc::new(|elements_json, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(elements_json));
                }));
                board.set_on_paste(Rc::new(|_, cx| {
                    cx.read_from_clipboard().and_then(|item| item.text())
                }));
            });

            let snapshot = LocalThumbnailSnapshot::for_scene_all_content(
                scene,
                preview_size.0,
                preview_size.1,
            );
            let thumbnail_style = style.clone();
            let thumbnail = cx.new(|_| BoardThumbnailView::new(snapshot, thumbnail_style));
            self.whiteboards.push(Some(board));
            self.whiteboard_thumbnails.push(Some(thumbnail));
        }
    }

    fn whiteboard_style_fn(&self) -> WhiteboardStyleFn {
        let style = self.whiteboard_style.clone();
        Rc::new(move || style.borrow().clone())
    }

    fn whiteboard_preview_size(&self) -> (f32, f32) {
        (
            self.last_viewport_width.map_or(860.0, f32::from),
            self.last_viewport_height.map_or(648.0, |height| {
                f32::from(height - SCRATCHPAD_TITLE_BAR_HEIGHT)
            }),
        )
    }

    pub(crate) fn refresh_whiteboard_thumbnails(&self, cx: &mut Context<Self>) {
        let (width, height) = self.whiteboard_preview_size();
        for ((block, board), thumbnail) in self
            .blocks
            .iter()
            .zip(&self.whiteboards)
            .zip(&self.whiteboard_thumbnails)
        {
            let (Some(board), Some(thumbnail)) = (board, thumbnail) else {
                continue;
            };
            if block.kind != BlockKind::Whiteboard {
                continue;
            }
            let snapshot = LocalThumbnailSnapshot::for_scene_all_content(
                board.read(cx).scene().clone(),
                width,
                height,
            );
            thumbnail.update(cx, |thumbnail, cx| {
                thumbnail.set_snapshot(snapshot);
                cx.notify();
            });
        }
    }

    fn whiteboard_changed(
        &mut self,
        board_id: EntityId,
        scene_json: String,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.whiteboards.iter().position(|candidate| {
            candidate
                .as_ref()
                .is_some_and(|board| board.entity_id() == board_id)
        }) else {
            return;
        };
        let Some(block) = self.blocks.get_mut(index) else {
            return;
        };
        if block.body == scene_json {
            return;
        }
        block.body = scene_json;
        if let Some(id) = block.id {
            self.dirty_block_ids.insert(id);
        }
        self.refresh_whiteboard_thumbnails(cx);
        self.mark_dirty_and_schedule_save(cx);
        cx.notify();
    }

    pub(crate) fn render_whiteboard_previews(&self, cx: &App) -> Vec<gpui::AnyElement> {
        let editor = self.editor.read(cx);
        let line_height = editor.line_height().unwrap_or(Pixels::from(18.0));
        let mut previews = Vec::new();

        for ((block, layout), thumbnail) in self
            .blocks
            .iter()
            .zip(&self.block_layouts)
            .zip(&self.whiteboard_thumbnails)
        {
            if block.kind != BlockKind::Whiteboard {
                continue;
            }
            let Some(thumbnail) = thumbnail else {
                continue;
            };
            let line_start = editor.text().line_start_offset(layout.start_row);
            let line_end = editor.text().line_end_offset(layout.start_row);
            let Some(bounds) = editor.range_to_bounds(&(line_start..line_end)) else {
                continue;
            };
            previews.push(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(bounds.origin.y - SCRATCHPAD_TITLE_BAR_HEIGHT)
                    .h(line_height * layout.row_count as f32)
                    .overflow_hidden()
                    .border_y_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().background)
                    .child(thumbnail.clone())
                    .into_any_element(),
            );
        }
        previews
    }

    pub(crate) fn enter_whiteboard_from_double_click(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left || event.click_count != 2 {
            return;
        }
        let editor = self.editor.read(cx);
        let Some(index) =
            self.blocks
                .iter()
                .zip(&self.block_layouts)
                .position(|(block, layout)| {
                    if block.kind != BlockKind::Whiteboard {
                        return false;
                    }
                    let start = editor.text().line_start_offset(layout.start_row);
                    let end_row = layout.start_row + layout.row_count.saturating_sub(1);
                    let end = editor.text().line_end_offset(end_row);
                    editor.range_to_bounds(&(start..end)).is_some_and(|bounds| {
                        event.position.y >= bounds.origin.y && event.position.y <= bounds.bottom()
                    })
                })
        else {
            return;
        };
        let Some(board) = self.whiteboards.get(index).and_then(Option::as_ref) else {
            return;
        };
        self.editing_whiteboard = Some(board.entity_id());
        board.update(cx, |board, cx| board.focus(window, cx));
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn capture_whiteboard_escape(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editing_whiteboard.is_none() || event.keystroke.key != "escape" {
            return;
        }
        self.editing_whiteboard = None;
        self.editor.focus_handle(cx).focus(window, cx);
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn active_whiteboard(&self) -> Option<Entity<WhiteboardView>> {
        let editing = self.editing_whiteboard?;
        self.whiteboards
            .iter()
            .flatten()
            .find(|board| board.entity_id() == editing)
            .cloned()
    }
}
