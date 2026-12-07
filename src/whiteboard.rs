use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use gpui::{
    App, AppContext as _, ClipboardEntry, ClipboardItem, Context, Entity, EntityId, Focusable as _,
    Image, ImageFormat, ImageSource, InteractiveElement as _, IntoElement, KeyDownEvent, Keystroke,
    MouseButton, ParentElement as _, PathPromptOptions, Pixels, StyleRefinement, Styled as _,
    Window, div,
};
use gpui_component::input::{Copy, Cut, InputState, Paste, Redo, Undo};
use gpui_component::{
    ActiveTheme as _, RopeExt as _, Theme, WindowExt as _, dialog::DialogButtonProps, input::Input,
};
use gpui_whiteboard::{
    BoardThumbnailView, LocalThumbnailSnapshot, RunStyle, Scene, StyleSpan, Template, Tool,
    WhiteboardCommand, WhiteboardStyle, WhiteboardStyleFn, WhiteboardView, merge_style_layers,
};
use os_spellcheck::SpellChecker;

use crate::{
    app::{SCRATCHPAD_TITLE_BAR_HEIGHT, Scratchpad},
    calculation::{
        calculation_snapshot, whiteboard_calculation_completion, whiteboard_calculation_ranges,
    },
    keybinds::{
        BindingId, OpenSelectedWhiteboard, WhiteboardAction, WhiteboardBinding,
        binding_matches_keystroke,
    },
    language::{PLAIN_TEXT_ID, detect_syntax},
    model::{Block, BlockKind, BlockLayout},
    store::StoreError,
    whiteboard_apply::{
        ApplyCommand, ApplyRequest, GuardedApply, PublishedBoard, PublishedOrder, ScopeFence,
    },
    whiteboard_revert::HistoryRequest,
    workspace::DocumentResponse,
};

static IMAGE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn visible_whiteboard_anchor(
    start_row: usize,
    row_count: usize,
    visible_rows: std::ops::Range<usize>,
) -> Option<(usize, usize)> {
    let block_end = start_row.saturating_add(row_count);
    let anchor_row = start_row.max(visible_rows.start);
    (anchor_row < block_end.min(visible_rows.end))
        .then_some((anchor_row, anchor_row.saturating_sub(start_row)))
}

fn whiteboard_overlay_geometry(
    editor: &InputState,
    layout: &BlockLayout,
    line_height: Pixels,
) -> Option<(Pixels, Pixels)> {
    let visible_rows = editor.visible_row_range()?;
    let (anchor_row, rows_above_anchor) =
        visible_whiteboard_anchor(layout.start_row, layout.row_count, visible_rows)?;
    let line_start = editor.text().line_start_offset(anchor_row);
    let line_end = editor.text().line_end_offset(anchor_row);
    let bounds = editor.range_to_bounds(&(line_start..line_end))?;
    let top =
        bounds.origin.y - SCRATCHPAD_TITLE_BAR_HEIGHT - line_height * rows_above_anchor as f32;
    let height = line_height * layout.row_count as f32;
    Some((top, height))
}

fn remove_block_and_keep_document_nonempty(blocks: &mut Vec<Block>, index: usize) -> bool {
    if index >= blocks.len() {
        return false;
    }
    blocks.remove(index);
    if blocks.is_empty() {
        blocks.push(Block::empty_text());
    }
    true
}

fn whiteboard_text_features(content: &str, cx: &mut App) -> Vec<StyleSpan> {
    let syntax = detect_syntax(content);
    let block = Block {
        id: None,
        kind: BlockKind::Text,
        body: content.to_owned(),
        syntax: syntax.id.to_owned(),
        syntax_manually_selected: false,
    };
    let mut styles = Scratchpad::build_block_syntax_styles(&block, cx)
        .into_iter()
        .filter_map(|decoration| {
            let color = decoration.style.color?;
            Some(StyleSpan {
                start: decoration.range.start,
                end: decoration.range.end,
                style: RunStyle {
                    color: Some(u32::from(color.to_rgb())),
                    ..RunStyle::default()
                },
            })
        })
        .collect::<Vec<_>>();

    let (calculations_enabled, rates) = calculation_snapshot(cx);
    let (results, variables) =
        if calculations_enabled && matches!(syntax.id, PLAIN_TEXT_ID | "markdown") {
            whiteboard_calculation_ranges(content, rates)
        } else {
            (Vec::new(), Vec::new())
        };
    let calculation_ranges = variables
        .iter()
        .cloned()
        .chain(results.iter().map(|result| result.output.clone()))
        .collect::<Vec<_>>();
    let mut calculation_styles = variables
        .into_iter()
        .map(|range| StyleSpan {
            start: range.start,
            end: range.end,
            style: RunStyle {
                highlight: Some(u32::from(cx.theme().primary.opacity(0.10).to_rgb())),
                ..RunStyle::default()
            },
        })
        .collect::<Vec<_>>();
    calculation_styles.extend(results.into_iter().map(|result| StyleSpan {
        start: result.output.start,
        end: result.output.end,
        style: RunStyle {
            highlight: Some(u32::from(cx.theme().success.opacity(0.14).to_rgb())),
            ..RunStyle::default()
        },
    }));
    styles = merge_style_layers(&styles, &calculation_styles);

    let spellcheck_enabled = cx
        .global::<crate::spellcheck::SpellcheckPreference>()
        .enabled;
    if spellcheck_enabled && matches!(syntax.id, PLAIN_TEXT_ID | "markdown") {
        let spell_styles = SpellChecker::new()
            .check(content)
            .into_iter()
            .filter(|range| {
                !calculation_ranges.iter().any(|calculation| {
                    range.start < calculation.end && calculation.start < range.end
                })
            })
            .map(|range| StyleSpan {
                start: range.start,
                end: range.end,
                style: RunStyle {
                    underline: true,
                    highlight: Some(u32::from(cx.theme().danger.opacity(0.08).to_rgb())),
                    ..RunStyle::default()
                },
            })
            .collect::<Vec<_>>();
        styles = merge_style_layers(&styles, &spell_styles);
    }
    styles
}

struct ImportedImage {
    src: String,
    width: f32,
    height: f32,
}

fn import_image_file(path: &Path, images_dir: &Path) -> Option<ImportedImage> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let (width, height) = if extension == "svg" {
        (512, 512)
    } else {
        image::image_dimensions(path).ok()?
    };
    let destination = unique_image_path(images_dir, &extension);
    fs::copy(path, &destination).ok()?;
    Some(ImportedImage {
        src: destination.to_string_lossy().into_owned(),
        width: width as f32,
        height: height as f32,
    })
}

fn import_clipboard_image(image: &Image, images_dir: &Path) -> Option<ImportedImage> {
    let extension = match image.format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpg",
        ImageFormat::Webp => "webp",
        ImageFormat::Gif => "gif",
        ImageFormat::Svg => "svg",
        ImageFormat::Bmp => "bmp",
        ImageFormat::Tiff => "tiff",
        ImageFormat::Ico => "ico",
        ImageFormat::Pnm => "pnm",
    };
    let destination = unique_image_path(images_dir, extension);
    fs::write(&destination, &image.bytes).ok()?;
    let (width, height) = if image.format == ImageFormat::Svg {
        (512, 512)
    } else {
        image::image_dimensions(&destination).ok()?
    };
    Some(ImportedImage {
        src: destination.to_string_lossy().into_owned(),
        width: width as f32,
        height: height as f32,
    })
}

fn unique_image_path(images_dir: &Path, extension: &str) -> PathBuf {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let sequence = IMAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    images_dir.join(format!("{timestamp}-{sequence}.{extension}"))
}

fn whiteboard_image_source(
    src: &str,
    rotation: f32,
    cache: &RefCell<HashMap<(String, i32), ImageSource>>,
) -> Option<ImageSource> {
    let quarter_turn = (rotation / std::f32::consts::FRAC_PI_2).round() as i32;
    let quarter_turn = quarter_turn.rem_euclid(4);
    let path = PathBuf::from(src);
    if !path.is_file() {
        return None;
    }
    if quarter_turn == 0 {
        return Some(path.into());
    }
    let key = (src.to_owned(), quarter_turn);
    if let Some(source) = cache.borrow().get(&key) {
        return Some(source.clone());
    }
    let decoded = image::open(&path).ok()?;
    let rotated = match quarter_turn {
        1 => decoded.rotate90(),
        2 => decoded.rotate180(),
        3 => decoded.rotate270(),
        _ => decoded,
    };
    let mut encoded = Cursor::new(Vec::new());
    rotated
        .write_to(&mut encoded, image::ImageFormat::Png)
        .ok()?;
    let source = ImageSource::from(Arc::new(Image {
        format: ImageFormat::Png,
        bytes: encoded.into_inner(),
        id: IMAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed),
    }));
    cache.borrow_mut().insert(key, source.clone());
    Some(source)
}

fn add_imported_images<'a>(
    board: &mut WhiteboardView,
    paths: impl Iterator<Item = &'a PathBuf>,
    images_dir: &Path,
    x: f32,
    y: f32,
    cx: &mut Context<WhiteboardView>,
) -> bool {
    let mut offset = 0.0;
    for path in paths {
        if let Some(image) = import_image_file(path, images_dir) {
            board.add_image_at(
                image.src,
                image.width,
                image.height,
                x + offset,
                y + offset,
                cx,
            );
            offset += 24.0;
        }
    }
    offset > 0.0
}

fn place_imported_images<'a>(
    board: &Entity<WhiteboardView>,
    paths: impl Iterator<Item = &'a PathBuf>,
    images_dir: &Path,
    x: f32,
    y: f32,
    window: &mut Window,
    cx: &mut App,
) {
    board.update(cx, |board, cx| {
        if add_imported_images(board, paths, images_dir, x, y, cx) {
            board.notify_scene_changed(window, cx);
        }
    });
}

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
        self.selected_whiteboard = None;
        self.whiteboards.clear();
        self.whiteboard_thumbnails.clear();
        self.whiteboards.resize_with(self.blocks.len(), || None);
        self.whiteboard_thumbnails
            .resize_with(self.blocks.len(), || None);
        self.mount_whiteboard_slots(0..self.blocks.len(), cx);
    }

    pub(crate) fn mount_whiteboard_slots(
        &mut self,
        slots: std::ops::Range<usize>,
        cx: &mut Context<Self>,
    ) {
        if self.blocks[slots.clone()]
            .iter()
            .all(|block| block.kind != BlockKind::Whiteboard)
        {
            return;
        }
        let parent = cx.entity().downgrade();
        let style = self.whiteboard_style_fn();
        let preview_size = self.whiteboard_preview_size();
        let images_dir = self.store.whiteboard_images_dir().ok();
        let templates = self.load_whiteboard_templates();
        let temporary_pan_keystroke = Keystroke::parse(
            self.settings
                .read(cx)
                .keybinding(BindingId::Whiteboard(WhiteboardBinding::Pan)),
        )
        .ok();

        for index in slots {
            let block = &self.blocks[index];
            if block.kind != BlockKind::Whiteboard {
                continue;
            }

            let scene = Scene::from_json(&block.body);
            let board_style = style.clone();
            let board = cx.new(|cx| WhiteboardView::new(scene, board_style, cx));
            let board_id = board.entity_id();
            let board_for_callbacks = board.clone();
            let callback_images_dir = images_dir.clone();
            let picker_parent = parent.clone();
            let save_template_parent = parent.clone();
            let delete_template_parent = parent.clone();
            let board_templates = templates.clone();
            let image_cache = Rc::new(RefCell::new(HashMap::new()));
            let thumbnail_image_cache = image_cache.clone();
            let annotations = block
                .id
                .and_then(|row| self.store.assignment_markers(row).ok())
                .unwrap_or_default();
            board.update(cx, |board, cx| {
                board.set_native_shortcuts_enabled(false);
                if let Some(keystroke) = temporary_pan_keystroke.clone() {
                    board.set_temporary_pan_keystroke(keystroke, cx);
                }
                board.set_templates(board_templates, cx);
                board.set_annotations(annotations, cx);
                let parent = parent.clone();
                board.set_on_change(Rc::new(move |settled, _, cx| {
                    let parent = parent.clone();
                    let settled = Arc::new(settled.clone());
                    cx.defer(move |cx| {
                        let _ = parent.update(cx, |scratchpad, cx| {
                            scratchpad.whiteboard_changed(board_id, settled, cx);
                        });
                    });
                }));
                board.set_on_copy(Rc::new(|elements_json, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(elements_json));
                }));
                board.set_on_paste(Rc::new(|_, cx| {
                    cx.read_from_clipboard().and_then(|item| item.text())
                }));
                board.set_on_text_features(Rc::new(whiteboard_text_features));
                board.set_on_inline_text_completion(Rc::new(|content, offset, cx| {
                    let (enabled, rates) = calculation_snapshot(cx);
                    enabled
                        .then(|| whiteboard_calculation_completion(content, offset, rates))
                        .flatten()
                }));
                board.set_on_save_template(Rc::new(move |elements_json, window, cx| {
                    let parent = save_template_parent.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = parent.update(cx, |scratchpad, cx| {
                            scratchpad.open_save_whiteboard_template_dialog(
                                elements_json,
                                window,
                                cx,
                            );
                        });
                    });
                }));
                board.set_on_delete_template(Rc::new(move |template_id, window, cx| {
                    let parent = delete_template_parent.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = parent.update(cx, |scratchpad, cx| {
                            scratchpad.confirm_delete_whiteboard_template(template_id, window, cx);
                        });
                    });
                }));
                board.set_on_image(Rc::new(move |src, rotation, _, _| {
                    whiteboard_image_source(src, rotation, &image_cache)
                }));
                if let Some(images_dir) = callback_images_dir {
                    let dropped_board = board_for_callbacks.clone();
                    let dropped_dir = images_dir.clone();
                    board.set_on_drop_files(Rc::new(move |paths, x, y, window, cx| {
                        let dropped_board = dropped_board.clone();
                        let dropped_dir = dropped_dir.clone();
                        window.defer(cx, move |window, cx| {
                            place_imported_images(
                                &dropped_board,
                                paths.iter(),
                                &dropped_dir,
                                x,
                                y,
                                window,
                                cx,
                            );
                        });
                    }));

                    let picked_board = board_for_callbacks.clone();
                    board.set_on_place_image(Rc::new(move |x, y, window, cx| {
                        let receiver = cx.prompt_for_paths(PathPromptOptions {
                            files: true,
                            directories: false,
                            multiple: true,
                            prompt: Some("Add Images".into()),
                        });
                        let picked_board = picked_board.clone();
                        let images_dir = images_dir.clone();
                        let picker_parent = picker_parent.clone();
                        window
                            .spawn(cx, async move |cx| {
                                let paths = match receiver.await {
                                    Ok(Ok(Some(paths))) => paths,
                                    _ => return,
                                };
                                let changed = picked_board.update(cx, |board, cx| {
                                    add_imported_images(board, paths.iter(), &images_dir, x, y, cx)
                                });
                                if changed {
                                    let _ = picker_parent.update(cx, |scratchpad, cx| {
                                        let settled =
                                            Arc::new(picked_board.read(cx).scene().clone());
                                        scratchpad.whiteboard_changed(board_id, settled, cx);
                                    });
                                }
                            })
                            .detach();
                    }));
                }
            });

            let spec = board
                .read(cx)
                .local_thumbnail_spec_for_mode(
                    gpui_whiteboard::LocalThumbnailMode::AllContent,
                    preview_size.0,
                    preview_size.1,
                )
                .unwrap_or_else(|| {
                    LocalThumbnailSnapshot::for_scene_all_content(
                        Scene::default(),
                        preview_size.0,
                        preview_size.1,
                    )
                    .spec
                });
            let thumbnail_style = style.clone();
            let thumbnail = cx.new(|_| {
                let mut thumbnail =
                    BoardThumbnailView::new_live(board.clone(), spec, thumbnail_style);
                thumbnail.set_on_image(Rc::new(move |src, rotation, _, _| {
                    whiteboard_image_source(src, rotation, &thumbnail_image_cache)
                }));
                thumbnail
            });
            self.whiteboards[index] = Some(board);
            self.whiteboard_thumbnails[index] = Some(thumbnail);
        }
    }

    fn load_whiteboard_templates(&self) -> Vec<Template> {
        match self.store.load_whiteboard_templates() {
            Ok(templates) => templates
                .into_iter()
                .map(|template| {
                    Template::from_json(template.id, template.name, &template.elements_json)
                })
                .collect(),
            Err(error) => {
                eprintln!("Could not load Whiteboard templates: {error}");
                Vec::new()
            }
        }
    }

    fn refresh_whiteboard_templates(&self, cx: &mut Context<Self>) {
        let templates = self.load_whiteboard_templates();
        for board in self.whiteboards.iter().flatten() {
            board.update(cx, |board, cx| {
                board.set_templates(templates.clone(), cx);
            });
        }
    }

    pub(crate) fn set_whiteboard_temporary_pan_binding(
        &self,
        binding: &str,
        cx: &mut Context<Self>,
    ) {
        let Ok(keystroke) = Keystroke::parse(binding) else {
            return;
        };
        for board in self.whiteboards.iter().flatten() {
            board.update(cx, |board, cx| {
                board.set_temporary_pan_keystroke(keystroke.clone(), cx);
            });
        }
    }

    fn open_save_whiteboard_template_dialog(
        &mut self,
        elements_json: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Template name")
                .default_value("")
        });
        let initialized = Rc::new(Cell::new(false));
        let view = cx.entity();
        window.open_alert_dialog(cx, move |dialog, window, cx| {
            if !initialized.replace(true) {
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            dialog
                .title("Save as template")
                .child(Input::new(&input))
                .confirm()
                .button_props(
                    DialogButtonProps::default()
                        .ok_text("Save")
                        .show_cancel(true),
                )
                .on_ok({
                    let input = input.clone();
                    let elements_json = elements_json.clone();
                    let view = view.clone();
                    move |_, _, cx| {
                        let name = input.read(cx).value().trim().to_owned();
                        let name = if name.is_empty() {
                            "Untitled template".to_owned()
                        } else {
                            name
                        };
                        view.update(cx, |scratchpad, cx| {
                            match scratchpad
                                .store
                                .create_whiteboard_template(&name, &elements_json)
                            {
                                Ok(_) => scratchpad.refresh_whiteboard_templates(cx),
                                Err(error) => {
                                    eprintln!("Could not save Whiteboard template: {error}");
                                }
                            }
                        });
                        true
                    }
                })
        });
    }

    fn confirm_delete_whiteboard_template(
        &mut self,
        template_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self
            .store
            .load_whiteboard_templates()
            .ok()
            .and_then(|templates| {
                templates
                    .into_iter()
                    .find(|template| template.id == template_id)
            })
            .map_or_else(|| "this template".to_owned(), |template| template.name);
        let view = cx.entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let delete_view = view.clone();
            dialog
                .title("Delete template?")
                .description(format!(
                    "“{name}” will be permanently deleted. This cannot be undone."
                ))
                .confirm()
                .button_props(
                    DialogButtonProps::default()
                        .ok_text("Delete")
                        .show_cancel(true),
                )
                .on_ok(move |_, _, cx| {
                    delete_view.update(cx, |scratchpad, cx| {
                        match scratchpad.store.delete_whiteboard_template(template_id) {
                            Ok(()) => scratchpad.refresh_whiteboard_templates(cx),
                            Err(error) => {
                                eprintln!("Could not delete Whiteboard template: {error}");
                            }
                        }
                    });
                    true
                })
        });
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
            let spec = board
                .read(cx)
                .local_thumbnail_spec_for_mode(
                    gpui_whiteboard::LocalThumbnailMode::AllContent,
                    width,
                    height,
                )
                .unwrap_or_else(|| {
                    LocalThumbnailSnapshot::for_scene_all_content(Scene::default(), width, height)
                        .spec
                });
            thumbnail.update(cx, |thumbnail, cx| {
                thumbnail.set_live_spec(spec);
                cx.notify();
            });
        }
    }

    pub(crate) fn invalidate_whiteboard_text_features(&self, cx: &mut Context<Self>) {
        for board in self.whiteboards.iter().flatten() {
            board.update(cx, |board, cx| board.invalidate_text_features(cx));
        }
    }

    pub(crate) fn defer_whiteboard_digest(&self, board_row: i64, cx: &App) -> bool {
        let Some(active) = self.active_whiteboard() else {
            return false;
        };
        if !active.read(cx).has_pending_content_change() {
            return false;
        }
        self.whiteboards
            .iter()
            .zip(&self.blocks)
            .any(|(board, block)| {
                block.id == Some(board_row)
                    && board
                        .as_ref()
                        .is_some_and(|board| board.entity_id() == active.entity_id())
            })
    }

    pub(crate) fn execute_whiteboard_apply_command(
        &mut self,
        command: ApplyCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DocumentResponse {
        match command.prepare() {
            Ok(request) => self.execute_prepared_whiteboard_apply(request, window, cx),
            Err(message) => DocumentResponse::error("invalid_input", message),
        }
    }

    pub(crate) fn try_session_whiteboard_apply(
        &mut self,
        request: GuardedApply<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<DocumentResponse> {
        match self.store.try_whiteboard_apply_receipt(&request) {
            Ok(Some(receipt)) => return Some(receipt),
            Ok(None) => {}
            Err(error) if error.is_writer_busy() => return None,
            Err(error) => {
                return Some(DocumentResponse::error(
                    "workspace_error",
                    format!("{error:#}"),
                ));
            }
        }
        // Never block the owner on a save or replace a live interaction. The background
        // saver can finish before the next attempt; it must then satisfy the revision.
        if self
            .documents
            .iter()
            .any(|doc| doc.id == self.active_document_id && doc.public_id == request.document)
            && (self.dirty_since.is_some() || self.content_edit_pending(window, cx))
        {
            return None;
        }
        let result = self.store.try_apply_whiteboard(request);
        if result.as_ref().is_err_and(StoreError::is_writer_busy) {
            return None;
        }
        Some(self.publish_whiteboard_transaction(result, cx))
    }

    pub(crate) fn execute_scoped_whiteboard_apply(
        &mut self,
        command: ApplyRequest,
        scope: Option<ScopeFence>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DocumentResponse {
        let mut request = match command.prepare() {
            Ok(request) => request,
            Err(message) => return DocumentResponse::error("invalid_input", message),
        };
        request.scope = scope;
        self.execute_prepared_whiteboard_apply(request, window, cx)
    }

    fn execute_prepared_whiteboard_apply(
        &mut self,
        request: GuardedApply<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DocumentResponse {
        match self.store.whiteboard_apply_receipt(&request) {
            Ok(Some(receipt)) => return receipt,
            Ok(None) => {}
            Err(error) => return DocumentResponse::error("workspace_error", format!("{error:#}")),
        }
        if request.key.is_none() {
            if self
                .documents
                .iter()
                .any(|doc| doc.id == self.active_document_id && doc.public_id == request.document)
                && (self.dirty_since.is_some() || self.content_edit_pending(window, cx))
            {
                return DocumentResponse::error(
                    "busy",
                    "wait for the current document edit to save, then read its revision again",
                );
            }
        } else if let Some(error) =
            self.settle_content_read(|active| active == request.document, window, cx)
        {
            return error;
        }
        let result = self.store.apply_whiteboard(request);
        self.publish_whiteboard_transaction(result, cx)
    }

    pub(crate) fn execute_whiteboard_revert(
        &mut self,
        command: HistoryRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DocumentResponse {
        let request = match command.prepare() {
            Ok(request) => request,
            Err(message) => return DocumentResponse::error("invalid_input", message),
        };
        match self.store.whiteboard_revert_receipt(&request) {
            Ok(Some(receipt)) => return receipt,
            Err(error) => return DocumentResponse::error("workspace_error", format!("{error:#}")),
            Ok(None) => {}
        }
        let target = match self.store.whiteboard_revert_target(request.change) {
            Ok(target) => target,
            Err(error) => return DocumentResponse::error("workspace_error", format!("{error:#}")),
        };
        if request.key.is_some()
            && let Some((_, document)) = target
            && let Some(error) = self.settle_content_read(|active| active == document, window, cx)
        {
            return error;
        }
        let live = if request.key.is_none() {
            target.and_then(|(row, _)| {
                self.blocks
                    .iter()
                    .zip(&self.whiteboards)
                    .find_map(|(block, board)| {
                        (block.id == Some(row)).then_some(board.as_ref()).flatten()
                    })
                    .map(|board| (row, board.read(cx)))
            })
        } else {
            None
        };
        if live.is_some_and(|(_, board)| board.has_pending_content_change()) {
            return DocumentResponse::error(
                "busy",
                "finish the current Whiteboard edit before previewing the inverse",
            );
        }
        let result = self
            .store
            .revert_whiteboard(request, live.map(|(row, board)| (row, board.scene())));
        self.publish_whiteboard_transaction(result, cx)
    }

    fn publish_whiteboard_transaction(
        &mut self,
        result: Result<(DocumentResponse, Option<PublishedBoard>), StoreError>,
        cx: &mut Context<Self>,
    ) -> DocumentResponse {
        match result {
            Ok((
                response,
                Some(PublishedBoard {
                    row,
                    scene,
                    body,
                    order,
                }),
            )) => {
                if let Some(index) = self.blocks.iter().position(|block| block.id == Some(row)) {
                    self.blocks[index].body = body;
                    if let Some(board) = &self.whiteboards[index] {
                        board.update(cx, |board, cx| match order {
                            PublishedOrder::Relative(placements) => {
                                board.publish_external_scene(scene, &placements, cx)
                            }
                            PublishedOrder::Restored(order) => board
                                .publish_external_scene_projected(
                                    scene,
                                    |elements| order.project(elements),
                                    cx,
                                ),
                        });
                    }
                    self.refresh_whiteboard_thumbnails(cx);
                    cx.notify();
                }
                response
            }
            Ok((response, None)) => response,
            Err(error) => DocumentResponse::error("workspace_error", format!("{error:#}")),
        }
    }

    pub(crate) fn settle_content_read(
        &mut self,
        reads_document: impl FnOnce(i64) -> bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<DocumentResponse> {
        let active = self
            .documents
            .iter()
            .find(|document| document.id == self.active_document_id)?;
        if !reads_document(active.public_id) {
            return None;
        }
        if self.content_edit_pending(window, cx) {
            return Some(DocumentResponse::error(
                "busy",
                "finish the current content edit before reading this document",
            ));
        }
        self.settle_active_document(cx).err().map(|error| {
            DocumentResponse::error(
                "workspace_error",
                format!("could not settle pending edits: {error}"),
            )
        })
    }

    fn content_edit_pending(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(board) = self.active_whiteboard() {
            board.read(cx).has_pending_content_change()
        } else {
            self.editor.focus_handle(cx).is_focused(window)
                && self.editor_text_composing(window, cx)
        }
    }

    fn whiteboard_changed(
        &mut self,
        board_id: EntityId,
        settled: Arc<Scene>,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.whiteboards.iter().position(|candidate| {
            candidate
                .as_ref()
                .is_some_and(|board| board.entity_id() == board_id)
        }) else {
            return;
        };
        let Some(block) = self.blocks.get(index) else {
            return;
        };
        if let Some(id) = block.id {
            self.dirty_block_ids.insert(id);
            if let Some(board) = &self.whiteboards[index] {
                self.settled_assignment_bounds
                    .retain(|fallback| fallback.board != id);
                self.settled_assignment_bounds
                    .extend(
                        board
                            .read(cx)
                            .annotation_fallbacks()
                            .map(|(annotation, bounds)| {
                                crate::collaboration::assignments::Fallback {
                                    board: id,
                                    id: annotation,
                                    bounds,
                                }
                            }),
                    );
            }
        }
        self.settled_whiteboards.insert(board_id, settled);
        self.mark_dirty_and_schedule_save(cx);
        cx.notify();
    }

    pub(crate) fn dirty_whiteboard_snapshots(&self) -> Vec<(usize, Arc<Scene>)> {
        self.whiteboards
            .iter()
            .enumerate()
            .filter_map(|(index, board)| {
                let board = board.as_ref()?;
                self.settled_whiteboards
                    .get(&board.entity_id())
                    .map(|scene| (index, Arc::clone(scene)))
            })
            .collect()
    }

    pub(crate) fn apply_serialized_whiteboards(&mut self, serialized: Vec<(usize, String)>) {
        for (index, scene_json) in serialized {
            let Some(block) = self.blocks.get_mut(index) else {
                continue;
            };
            if block.kind == BlockKind::Whiteboard {
                block.body = scene_json;
            }
        }
    }

    pub(crate) fn serialize_dirty_whiteboards_now(&mut self) {
        let serialized = self
            .dirty_whiteboard_snapshots()
            .into_iter()
            .map(|(index, scene)| (index, scene.to_json()))
            .collect();
        self.apply_serialized_whiteboards(serialized);
    }

    pub(crate) fn render_whiteboard_previews(&self, cx: &App) -> Vec<gpui::AnyElement> {
        let editor = self.editor.read(cx);
        let line_height = editor.line_height().unwrap_or(Pixels::from(18.0));
        let mut previews = Vec::new();

        for (index, ((block, layout), thumbnail)) in self
            .blocks
            .iter()
            .zip(&self.block_layouts)
            .zip(&self.whiteboard_thumbnails)
            .enumerate()
        {
            if block.kind != BlockKind::Whiteboard {
                continue;
            }
            let Some(thumbnail) = thumbnail else {
                continue;
            };
            let Some((top, height)) = whiteboard_overlay_geometry(editor, layout, line_height)
            else {
                continue;
            };
            let selected = self
                .whiteboards
                .get(index)
                .and_then(Option::as_ref)
                .is_some_and(|board| Some(board.entity_id()) == self.selected_whiteboard);
            let preview = div()
                .absolute()
                .left_0()
                .right_0()
                .top(top)
                .h(height)
                .overflow_hidden()
                .border_y_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().background);
            let preview = preview.child(
                thumbnail
                    .clone()
                    .cached(StyleRefinement::default().size_full()),
            );
            let preview = if selected {
                preview.child(
                    div()
                        .absolute()
                        .inset_0()
                        .border_2()
                        .border_color(cx.theme().primary),
                )
            } else {
                preview
            };
            previews.push(preview.into_any_element());
        }
        previews
    }

    pub(crate) fn render_whiteboard_hit_areas(
        &self,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let editor = self.editor.read(cx);
        let line_height = editor.line_height().unwrap_or(Pixels::from(18.0));
        let parent = cx.entity().downgrade();
        let mut hit_areas = Vec::new();

        for (index, (block, layout)) in self.blocks.iter().zip(&self.block_layouts).enumerate() {
            if block.kind != BlockKind::Whiteboard {
                continue;
            }
            let Some((top, height)) = whiteboard_overlay_geometry(editor, layout, line_height)
            else {
                continue;
            };
            let selected = self
                .whiteboards
                .get(index)
                .and_then(Option::as_ref)
                .is_some_and(|board| Some(board.entity_id()) == self.selected_whiteboard);
            let select_parent = parent.clone();
            let mut hit_area = div()
                .id(("whiteboard-preview-hit-area", index))
                .debug_selector(|| format!("whiteboard-preview-hit-area-{index}"))
                .absolute()
                .left_0()
                .right_0()
                .top(top)
                .h(height)
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                    let _ = select_parent.update(cx, |scratchpad, cx| {
                        if event.click_count >= 2 {
                            scratchpad.enter_whiteboard_edit_mode(index, window, cx);
                        } else {
                            scratchpad.select_whiteboard(index, window, cx);
                        }
                    });
                    cx.stop_propagation();
                });
            if selected {
                let outside_parent = parent.clone();
                hit_area = hit_area.on_mouse_down_out(move |event, _, cx| {
                    if event.button == MouseButton::Left {
                        let _ = outside_parent.update(cx, |scratchpad, cx| {
                            scratchpad.clear_selected_whiteboard(cx);
                        });
                    }
                });
            }
            hit_areas.push(hit_area.into_any_element());
        }
        hit_areas
    }

    fn select_whiteboard(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(board) = self.whiteboards.get(index).and_then(Option::as_ref) else {
            return;
        };
        self.selected_whiteboard = Some(board.entity_id());
        self.whiteboard_preview_focus.focus(window, cx);
        cx.notify();
    }

    fn clear_selected_whiteboard(&mut self, cx: &mut Context<Self>) {
        if self.selected_whiteboard.take().is_some() {
            cx.notify();
        }
    }

    pub(crate) fn open_selected_whiteboard(
        &mut self,
        _: &OpenSelectedWhiteboard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selected) = self.selected_whiteboard else {
            return;
        };
        let Some(index) = self.whiteboards.iter().position(|board| {
            board
                .as_ref()
                .is_some_and(|board| board.entity_id() == selected)
        }) else {
            self.clear_selected_whiteboard(cx);
            return;
        };
        self.enter_whiteboard_edit_mode(index, window, cx);
    }

    fn enter_whiteboard_edit_mode(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .blocks
            .get(index)
            .is_none_or(|block| block.kind != BlockKind::Whiteboard)
        {
            return;
        }
        let Some(board) = self.whiteboards.get(index).and_then(Option::as_ref) else {
            return;
        };
        self.selected_whiteboard = None;
        self.editing_whiteboard = Some(board.entity_id());
        board.update(cx, |board, cx| board.focus(window, cx));
        let board = board.clone();
        cx.on_next_frame(window, move |_, window, cx| {
            board.update(cx, |board, cx| board.focus(window, cx));
        });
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
        if let Some(board) = self.active_whiteboard() {
            board.update(cx, |board, cx| {
                board.execute_command(WhiteboardCommand::Deselect, window, cx);
            });
        }
        self.editing_whiteboard = None;
        self.refresh_whiteboard_thumbnails(cx);
        self.editor.focus_handle(cx).focus(window, cx);
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn capture_selected_whiteboard_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_whiteboard.is_none() {
            return;
        }
        let (open, backspace, forward_delete) = {
            let settings = self.settings.read(cx);
            (
                settings
                    .keybinding(BindingId::OpenSelectedWhiteboard)
                    .to_owned(),
                settings
                    .keybinding(BindingId::Whiteboard(WhiteboardBinding::DeleteSelection))
                    .to_owned(),
                settings
                    .keybinding(BindingId::Whiteboard(WhiteboardBinding::DeleteBlock))
                    .to_owned(),
            )
        };
        if binding_matches_keystroke(&open, &event.keystroke) {
            self.open_selected_whiteboard(&OpenSelectedWhiteboard, window, cx);
            cx.stop_propagation();
        } else if binding_matches_keystroke(&backspace, &event.keystroke)
            || binding_matches_keystroke(&forward_delete, &event.keystroke)
        {
            self.confirm_delete_selected_whiteboard(window, cx);
            cx.stop_propagation();
        }
    }

    pub(crate) fn active_whiteboard(&self) -> Option<Entity<WhiteboardView>> {
        let editing = self.editing_whiteboard?;
        self.whiteboards
            .iter()
            .flatten()
            .find(|board| board.entity_id() == editing)
            .cloned()
    }

    pub(crate) fn run_whiteboard_action(
        &mut self,
        action: &WhiteboardAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_whiteboard.is_some()
            && matches!(
                action.0,
                WhiteboardBinding::DeleteSelection | WhiteboardBinding::DeleteBlock
            )
        {
            self.confirm_delete_selected_whiteboard(window, cx);
            cx.stop_propagation();
            return;
        }
        let Some(board) = self.active_whiteboard() else {
            return;
        };
        let handled = board.update(cx, |board, cx| {
            if let Some(tool) = whiteboard_tool(action.0) {
                if board.is_editing_text() {
                    return false;
                }
                board.set_tool(tool, cx);
                true
            } else if let Some(command) = whiteboard_command(action.0) {
                board.execute_command(command, window, cx);
                true
            } else {
                false
            }
        });
        if handled {
            cx.stop_propagation();
        } else {
            cx.propagate();
        }
    }

    fn confirm_delete_selected_whiteboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selected) = self.selected_whiteboard else {
            return;
        };
        let view = cx.entity();
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let delete_view = view.clone();
            dialog
                .title("Delete Whiteboard Block?")
                .description(
                    "This Whiteboard Block and all of its contents will be permanently deleted. \
                     This cannot be undone.",
                )
                .confirm()
                .button_props(
                    DialogButtonProps::default()
                        .ok_text("Delete")
                        .show_cancel(true),
                )
                .on_ok(move |_, window, cx| {
                    delete_view.update(cx, |scratchpad, cx| {
                        scratchpad.delete_whiteboard(selected, window, cx);
                    });
                    true
                })
        });
    }

    fn delete_whiteboard(
        &mut self,
        board_id: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.whiteboards.iter().position(|board| {
            board
                .as_ref()
                .is_some_and(|board| board.entity_id() == board_id)
        }) else {
            return;
        };
        if self
            .blocks
            .get(index)
            .is_none_or(|block| block.kind != BlockKind::Whiteboard)
        {
            return;
        }

        self.serialize_dirty_whiteboards_now();
        if !remove_block_and_keep_document_nonempty(&mut self.blocks, index) {
            return;
        }
        if index < self.syntax_styles.len() {
            self.syntax_styles.remove(index);
        }
        if self.syntax_styles.is_empty() {
            self.syntax_styles.push(Vec::new());
        }
        self.selected_whiteboard = None;
        self.editing_whiteboard = None;
        self.settled_whiteboards.clear();
        self.rebuild_whiteboards(cx);
        let target = index.min(self.blocks.len().saturating_sub(1));
        self.apply_block_structure_change(target, 0, window, cx);
    }

    pub(crate) fn whiteboard_undo(
        &mut self,
        _: &Undo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_standard_whiteboard_command(WhiteboardCommand::Undo, window, cx);
    }

    pub(crate) fn whiteboard_redo(
        &mut self,
        _: &Redo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_standard_whiteboard_command(WhiteboardCommand::Redo, window, cx);
    }

    pub(crate) fn whiteboard_cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        self.run_standard_whiteboard_command(WhiteboardCommand::Cut, window, cx);
    }

    pub(crate) fn whiteboard_copy(
        &mut self,
        _: &Copy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_standard_whiteboard_command(WhiteboardCommand::Copy, window, cx);
    }

    pub(crate) fn whiteboard_paste(
        &mut self,
        _: &Paste,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(board) = self.active_whiteboard() else {
            return;
        };
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let Some(images_dir) = self.store.whiteboard_images_dir().ok() else {
            self.run_standard_whiteboard_command(WhiteboardCommand::Paste, window, cx);
            return;
        };
        let mut clipboard_images = Vec::new();
        let mut external_paths = Vec::new();
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => {
                    if let Some(image) = import_clipboard_image(image, &images_dir) {
                        clipboard_images.push(image);
                    }
                }
                ClipboardEntry::ExternalPaths(paths) => {
                    external_paths.extend_from_slice(paths.paths());
                }
                ClipboardEntry::String(_) => {}
            }
        }
        if clipboard_images.is_empty() && external_paths.is_empty() {
            self.run_standard_whiteboard_command(WhiteboardCommand::Paste, window, cx);
            return;
        }
        board.update(cx, |board, cx| {
            let (x, y) = board.viewport_center_world();
            let mut offset = 0.0;
            for image in clipboard_images {
                board.add_image_at(
                    image.src,
                    image.width,
                    image.height,
                    x + offset,
                    y + offset,
                    cx,
                );
                offset += 24.0;
            }
            let changed_from_paths =
                add_imported_images(board, external_paths.iter(), &images_dir, x + offset, y, cx);
            if offset > 0.0 || changed_from_paths {
                board.notify_scene_changed(window, cx);
            }
        });
        cx.stop_propagation();
    }

    pub(crate) fn run_standard_whiteboard_command(
        &mut self,
        command: WhiteboardCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(board) = self.active_whiteboard() else {
            return;
        };
        board.update(cx, |board, cx| {
            board.execute_command(command, window, cx);
        });
        cx.stop_propagation();
    }
}

fn whiteboard_tool(binding: WhiteboardBinding) -> Option<Tool> {
    Some(match binding {
        WhiteboardBinding::Pan => Tool::Pan,
        WhiteboardBinding::Select => Tool::Select,
        WhiteboardBinding::Pen => Tool::Pen,
        WhiteboardBinding::Rectangle => Tool::Rect,
        WhiteboardBinding::Ellipse => Tool::Ellipse,
        WhiteboardBinding::Diamond => Tool::Diamond,
        WhiteboardBinding::Triangle => Tool::Triangle,
        WhiteboardBinding::RoundedRectangle => Tool::RoundRect,
        WhiteboardBinding::Star => Tool::Star,
        WhiteboardBinding::Hexagon => Tool::Hexagon,
        WhiteboardBinding::Line => Tool::Line,
        WhiteboardBinding::Arrow => Tool::Arrow,
        WhiteboardBinding::DashedArrow => Tool::DashedArrow,
        WhiteboardBinding::Text => Tool::Text,
        WhiteboardBinding::MindMap => Tool::MindMap,
        WhiteboardBinding::Flowchart => Tool::Flowchart,
        WhiteboardBinding::Image => Tool::Image,
        _ => return None,
    })
}

fn whiteboard_command(binding: WhiteboardBinding) -> Option<WhiteboardCommand> {
    Some(match binding {
        WhiteboardBinding::AcceptInlineCompletion => WhiteboardCommand::AcceptInlineCompletion,
        WhiteboardBinding::DeleteSelection => WhiteboardCommand::DeleteSelection,
        WhiteboardBinding::BringForward => WhiteboardCommand::BringForward,
        WhiteboardBinding::BringToFront => WhiteboardCommand::BringToFront,
        WhiteboardBinding::SendBackward => WhiteboardCommand::SendBackward,
        WhiteboardBinding::SendToBack => WhiteboardCommand::SendToBack,
        WhiteboardBinding::Bold => WhiteboardCommand::Bold,
        WhiteboardBinding::Italic => WhiteboardCommand::Italic,
        WhiteboardBinding::Underline => WhiteboardCommand::Underline,
        WhiteboardBinding::Strikethrough => WhiteboardCommand::Strikethrough,
        WhiteboardBinding::Highlight => WhiteboardCommand::Highlight,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::{remove_block_and_keep_document_nonempty, visible_whiteboard_anchor};
    use crate::model::{Block, BlockKind};

    fn text_block(body: &str) -> Block {
        Block {
            body: body.to_owned(),
            ..Block::empty_text()
        }
    }

    #[test]
    fn visible_anchor_should_use_block_start_before_scrolling_past_it() {
        assert_eq!(visible_whiteboard_anchor(10, 40, 0..20), Some((10, 0)));
    }

    #[test]
    fn visible_anchor_should_preserve_offset_after_block_start_scrolls_out() {
        assert_eq!(visible_whiteboard_anchor(10, 40, 25..50), Some((25, 15)));
    }

    #[test]
    fn visible_anchor_should_hide_fully_scrolled_past_block() {
        assert_eq!(visible_whiteboard_anchor(10, 40, 50..60), None);
    }

    #[test]
    fn removing_a_block_should_preserve_the_remaining_block_order() {
        let mut blocks = vec![
            text_block("before"),
            text_block("remove"),
            text_block("after"),
        ];

        remove_block_and_keep_document_nonempty(&mut blocks, 1);

        assert_eq!(
            blocks
                .iter()
                .map(|block| block.body.as_str())
                .collect::<Vec<_>>(),
            ["before", "after"]
        );
    }

    #[test]
    fn removing_the_last_block_should_create_an_empty_text_block() {
        let mut blocks = vec![Block {
            kind: BlockKind::Whiteboard,
            ..Block::empty_text()
        }];

        remove_block_and_keep_document_nonempty(&mut blocks, 0);

        assert_eq!(blocks, [Block::empty_text()]);
    }
}
