use std::{ops::Range, time::Duration};

use gpui::{App, BorrowAppContext as _, Context, Global, HighlightStyle, UnderlineStyle, px};
use gpui_component::{ActiveTheme as _, input::TextDecoration};
use os_spellcheck::SpellChecker;

use crate::{
    app::Scratchpad,
    language::PLAIN_TEXT_ID,
    model::{BlockKind, BlockLayout},
};

const MARKDOWN_ID: &str = "markdown";
const SPELLCHECK_DEBOUNCE: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug)]
pub struct SpellcheckPreference {
    pub enabled: bool,
}

impl Global for SpellcheckPreference {}

pub fn install_spellcheck_preference(enabled: bool, cx: &mut App) {
    cx.set_global(SpellcheckPreference { enabled });
}

pub fn set_spellcheck_enabled(enabled: bool, cx: &mut App) {
    cx.update_global::<SpellcheckPreference, _>(|preference, _| {
        preference.enabled = enabled;
    });
}

fn supports_spellcheck(syntax: &str) -> bool {
    matches!(syntax, PLAIN_TEXT_ID | MARKDOWN_ID)
}

impl Scratchpad {
    pub(crate) fn schedule_spellcheck(&mut self, cx: &mut Context<Self>) {
        self.spellcheck_task.take();

        if !self.spellcheck_enabled {
            self.clear_spellcheck(cx);
            return;
        }

        self.spellcheck_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SPELLCHECK_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| this.refresh_spellcheck(cx));
        }));
    }

    pub(crate) fn refresh_spellcheck(&mut self, cx: &mut Context<Self>) {
        if !self.spellcheck_enabled {
            self.clear_spellcheck(cx);
            return;
        }

        // NSSpellChecker must be called from the main thread. This method runs
        // on GPUI's foreground executor after the debounce timer completes.
        let checker = SpellChecker::new();
        let calculation_ranges = self
            .calculation_variables
            .iter()
            .cloned()
            .chain(
                self.calculation_results
                    .iter()
                    .map(|result| result.output.clone()),
            )
            .collect::<Vec<_>>();
        let misspellings = self
            .blocks
            .iter()
            .zip(&self.block_layouts)
            .filter(|(block, _)| {
                block.kind == BlockKind::Text && supports_spellcheck(&block.syntax)
            })
            .flat_map(|(block, layout)| {
                checker
                    .check(&block.body)
                    .into_iter()
                    .map(move |range| offset_range(range, layout))
            })
            .filter(|range| {
                !calculation_ranges
                    .iter()
                    .any(|calculation| ranges_overlap(range, calculation))
            })
            .collect::<Vec<_>>();

        let underline = HighlightStyle {
            underline: Some(UnderlineStyle {
                color: Some(cx.theme().danger),
                thickness: px(0.5),
                wavy: true,
            }),
            ..Default::default()
        };
        self.spellcheck_decorations.set(
            misspellings
                .into_iter()
                .map(|range| TextDecoration::new(range, underline))
                .collect(),
            cx,
        );
    }

    pub(crate) fn clear_spellcheck(&mut self, cx: &mut Context<Self>) {
        self.spellcheck_decorations.clear(cx);
    }
}

fn offset_range(range: Range<usize>, layout: &BlockLayout) -> Range<usize> {
    layout.range.start + range.start..layout.range.start + range.end
}

fn ranges_overlap(left: &Range<usize>, right: &Range<usize>) -> bool {
    left.start < right.end && right.start < left.end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellcheck_should_only_apply_to_prose_syntaxes() {
        assert!(supports_spellcheck("text"));
        assert!(supports_spellcheck("markdown"));
        assert!(!supports_spellcheck("rust"));
        assert!(!supports_spellcheck("javascript"));
    }

    #[test]
    fn block_offsets_should_map_into_the_document() {
        let layout = BlockLayout {
            range: 20..40,
            start_row: 3,
            row_count: 2,
        };

        assert_eq!(offset_range(2..7, &layout), 22..27);
    }
}
