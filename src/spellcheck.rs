use std::{ops::Range, time::Duration};

use gpui::{App, BorrowAppContext as _, Context, Global, HighlightStyle, UnderlineStyle, px};
use gpui_component::{ActiveTheme as _, input::TextDecoration};
use os_spellcheck::SpellChecker;

use crate::{app::Scratchpad, language::PLAIN_TEXT_ID, model::BlockKind};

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

pub(crate) fn supports_spellcheck(syntax: &str) -> bool {
    matches!(syntax, PLAIN_TEXT_ID | MARKDOWN_ID)
}

#[derive(Default)]
pub(crate) struct SpellingExclusions(Vec<Range<usize>>);

impl SpellingExclusions {
    pub(crate) fn new(mut ranges: Vec<Range<usize>>) -> Self {
        ranges.sort_unstable_by_key(|range| range.start);
        ranges.dedup_by(|current, previous| {
            if current.start > previous.end {
                return false;
            }
            previous.end = previous.end.max(current.end);
            true
        });
        Self(ranges)
    }

    fn overlaps(&self, range: &Range<usize>) -> bool {
        let next = self.0.partition_point(|other| other.end <= range.start);
        self.0
            .get(next)
            .is_some_and(|other| other.start < range.end)
    }
}

// NSSpellChecker runs on the main thread in both the native app and the CLI.
pub(crate) fn misspellings<'a>(
    checker: &SpellChecker,
    body: &str,
    offset: usize,
    excluded: &'a SpellingExclusions,
) -> impl Iterator<Item = Range<usize>> + use<'a> {
    checker
        .check(body)
        .into_iter()
        .map(move |range| offset + range.start..offset + range.end)
        .filter(move |range| !excluded.overlaps(range))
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
        let calculation_ranges = SpellingExclusions::new(
            self.calculation_variables
                .iter()
                .cloned()
                .chain(
                    self.calculation_results
                        .iter()
                        .map(|result| result.output.clone()),
                )
                .collect(),
        );
        let misspellings = self
            .blocks
            .iter()
            .zip(&self.block_layouts)
            .filter(|(block, _)| {
                block.kind == BlockKind::Text && supports_spellcheck(&block.syntax)
            })
            .flat_map(|(block, layout)| {
                misspellings(
                    &checker,
                    &block.body,
                    layout.range.start,
                    &calculation_ranges,
                )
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
    fn overlapping_nested_exclusions_do_not_hide_adjacent_spellings() {
        let excluded = SpellingExclusions::new(vec![20..32, 21..25, 7..10, 28..40]);
        assert!(excluded.overlaps(&(26..27)));
        assert!(excluded.overlaps(&(9..12)));
        assert!(excluded.overlaps(&(31..41)));
        assert!(!excluded.overlaps(&(10..20)));
        assert!(!excluded.overlaps(&(40..45)));
    }
}
