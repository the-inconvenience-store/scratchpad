use std::time::Duration;

use chrono::{Local, Timelike as _};
use gpui::{
    App, Context, InteractiveElement as _, IntoElement, ParentElement as _, Styled as _, div, px,
};
use gpui_component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
};

use crate::{app::Scratchpad, editor_preferences::EditorPreferenceId};

pub(crate) fn formatted_local_time() -> String {
    Local::now().format("%a, %m/%d, %H:%M").to_string()
}

impl Scratchpad {
    pub(crate) fn start_footer_clock(&mut self, cx: &mut Context<Self>) {
        self.footer_clock_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let seconds_until_next_minute =
                    u64::from(60_u32.saturating_sub(Local::now().second())).max(1);
                cx.background_executor()
                    .timer(Duration::from_secs(seconds_until_next_minute))
                    .await;

                if this
                    .update(cx, |this, cx| {
                        this.footer_timestamp = formatted_local_time();
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    pub(crate) fn render_footer(
        &self,
        active_block_index: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (line, column) = self.block_cursor_position(active_block_index, cx);
        let calculations_enabled = self.calculations_enabled;
        let spellcheck_enabled = self.spellcheck_enabled;
        let settings = self.settings.clone();
        let smart_menu = Button::new("smart-selector")
            .xsmall()
            .ghost()
            .label("Smart")
            .dropdown_menu(move |menu, window, menu_cx| {
                let calculation_settings = settings.clone();
                let spellcheck_settings = settings.clone();

                menu.item(
                    PopupMenuItem::new("Inline calculations")
                        .icon(smart_status_icon(calculations_enabled, menu_cx))
                        .checked(calculations_enabled)
                        .on_click(window.listener_for(
                            &calculation_settings,
                            move |settings, _, window, cx| {
                                settings.set_editor_bool(
                                    EditorPreferenceId::Calculations,
                                    !calculations_enabled,
                                    window,
                                    cx,
                                );
                            },
                        )),
                )
                .item(
                    PopupMenuItem::new("Spell check")
                        .icon(smart_status_icon(spellcheck_enabled, menu_cx))
                        .checked(spellcheck_enabled)
                        .on_click(window.listener_for(
                            &spellcheck_settings,
                            move |settings, _, window, cx| {
                                settings.set_editor_bool(
                                    EditorPreferenceId::Spellcheck,
                                    !spellcheck_enabled,
                                    window,
                                    cx,
                                );
                            },
                        )),
                )
            });

        h_flex()
            .id("editor-footer")
            .absolute()
            .right_0()
            .bottom_0()
            .h(px(26.0))
            .px_2()
            .gap_1()
            .items_center()
            .rounded_tl(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(format!("Ln {line} Col {column}"))
            .child(separator())
            .child(smart_menu)
            .child(separator())
            .child(self.render_syntax_selector(active_block_index, cx))
            .child(separator())
            .child(self.footer_timestamp.clone())
            .into_any_element()
    }

    fn block_cursor_position(
        &self,
        active_block_index: usize,
        cx: &Context<Self>,
    ) -> (usize, usize) {
        let Some(block) = self.blocks.get(active_block_index) else {
            return (1, 1);
        };
        let Some(layout) = self.block_layouts.get(active_block_index) else {
            return (1, 1);
        };
        let cursor = self.editor.read(cx).cursor();
        let local_offset = cursor
            .saturating_sub(layout.range.start)
            .min(block.body.len());
        line_and_column(&block.body, local_offset)
    }
}

fn separator() -> impl IntoElement {
    div().child("•")
}

fn smart_status_icon(enabled: bool, cx: &App) -> Icon {
    if enabled {
        Icon::new(IconName::CircleCheck).text_color(cx.theme().success)
    } else {
        Icon::new(IconName::CircleX).text_color(cx.theme().muted_foreground)
    }
}

fn line_and_column(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let offset = if text.is_char_boundary(offset) {
        offset
    } else {
        text.floor_char_boundary(offset)
    };
    let preceding = &text[..offset];
    let line = preceding.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let column = preceding
        .rsplit_once('\n')
        .map_or(preceding, |(_, current_line)| current_line)
        .chars()
        .count()
        + 1;
    (line, column)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_position_should_be_one_based_and_block_local() {
        assert_eq!(line_and_column("hello\nworld", 0), (1, 1));
        assert_eq!(line_and_column("hello\nworld", 6), (2, 1));
        assert_eq!(line_and_column("hello\nworld", 11), (2, 6));
    }

    #[test]
    fn cursor_column_should_count_characters_instead_of_utf8_bytes() {
        assert_eq!(line_and_column("aé🙂", "aé🙂".len()), (1, 4));
    }
}
