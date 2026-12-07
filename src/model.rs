use std::ops::Range;

const BLOCK_MARKER: char = '\u{2063}';
pub(crate) const BLOCK_SEPARATOR: &str = "\n\u{2063}";

pub(crate) fn contains_block_marker(text: &str) -> bool {
    text.contains(BLOCK_MARKER)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub id: Option<i64>,
    pub kind: BlockKind,
    pub body: String,
    pub syntax: String,
    pub syntax_manually_selected: bool,
}

impl Block {
    pub fn empty_text() -> Self {
        Self {
            id: None,
            kind: BlockKind::Text,
            body: String::new(),
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BlockKind {
    #[default]
    Text,
    Whiteboard,
}

impl BlockKind {
    pub const fn storage_key(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Whiteboard => "whiteboard",
        }
    }

    pub fn from_storage_key(value: &str) -> Self {
        match value {
            "whiteboard" => Self::Whiteboard,
            _ => Self::Text,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockLayout {
    pub range: Range<usize>,
    pub start_row: usize,
    pub row_count: usize,
}

pub struct SyncedBlocks {
    pub blocks: Vec<Block>,
    pub layouts: Vec<BlockLayout>,
    pub changed: Vec<bool>,
}

pub fn encode(blocks: &[Block]) -> String {
    encode_for_editor(blocks, 1)
}

pub fn encode_for_editor(blocks: &[Block], whiteboard_rows: usize) -> String {
    encode_with_options(blocks, whiteboard_rows.max(1), 0)
}

pub fn encode_with_spare_capacity(blocks: &[Block], spare_capacity: usize) -> String {
    encode_with_options(blocks, 1, spare_capacity)
}

fn encode_with_options(blocks: &[Block], whiteboard_rows: usize, spare_capacity: usize) -> String {
    let capacity = blocks
        .iter()
        .map(|block| match block.kind {
            BlockKind::Text => block.body.len(),
            BlockKind::Whiteboard => whiteboard_rows.saturating_sub(1),
        })
        .sum::<usize>()
        .saturating_add(
            BLOCK_SEPARATOR
                .len()
                .saturating_mul(blocks.len().saturating_sub(1)),
        )
        .saturating_add(spare_capacity);
    let mut encoded = String::with_capacity(capacity);
    for (index, block) in blocks.iter().enumerate() {
        if index > 0 {
            encoded.push_str(BLOCK_SEPARATOR);
        }
        match block.kind {
            BlockKind::Text => encoded.push_str(&block.body),
            BlockKind::Whiteboard => {
                encoded.extend(std::iter::repeat_n('\n', whiteboard_rows.saturating_sub(1)));
            }
        }
    }
    encoded
}

#[cfg(test)]
pub fn decode(value: &str, previous: &[Block]) -> Vec<Block> {
    sync_blocks(value, previous.to_vec()).blocks
}

pub fn sync_blocks(value: &str, previous: Vec<Block>) -> SyncedBlocks {
    let ranges = block_ranges(value);
    let bodies = ranges
        .iter()
        .map(|range| &value[range.clone()])
        .collect::<Vec<_>>();
    let alignment = align_blocks(&previous, &bodies);
    let mut blocks = Vec::with_capacity(ranges.len());
    let mut layouts = Vec::with_capacity(ranges.len());
    let mut changed = Vec::with_capacity(ranges.len());
    let mut previous = previous.into_iter().map(Some).collect::<Vec<_>>();
    let mut start_row = 0;

    for ((range, body), previous_index) in ranges.into_iter().zip(bodies).zip(alignment) {
        let row_count = body.bytes().filter(|byte| *byte == b'\n').count() + 1;
        layouts.push(BlockLayout {
            range: range.clone(),
            start_row,
            row_count,
        });
        start_row += row_count.saturating_sub(1)
            + usize::from(value.as_bytes().get(range.end) == Some(&b'\n'));

        if let Some(mut block) = previous_index.and_then(|index| previous[index].take()) {
            let body_changed = block.kind == BlockKind::Text && block.body != body;
            if body_changed {
                block.body.clear();
                block.body.push_str(body);
            }
            blocks.push(block);
            changed.push(body_changed);
        } else {
            blocks.push(Block {
                id: None,
                kind: BlockKind::Text,
                body: body.to_owned(),
                syntax: "text".to_owned(),
                syntax_manually_selected: false,
            });
            changed.push(true);
        }
    }

    SyncedBlocks {
        blocks,
        layouts,
        changed,
    }
}

const ALIGNMENT_GAP_COST: usize = 2;
const ALIGNMENT_UNAVAILABLE: usize = usize::MAX / 4;

fn align_blocks(previous: &[Block], bodies: &[&str]) -> Vec<Option<usize>> {
    let rows = previous.len() + 1;
    let columns = bodies.len() + 1;
    let mut costs = vec![vec![0; columns]; rows];
    for (index, row) in costs.iter_mut().enumerate().skip(1) {
        row[0] = index * ALIGNMENT_GAP_COST;
    }
    for (index, cost) in costs[0].iter_mut().enumerate().skip(1) {
        *cost = index * ALIGNMENT_GAP_COST;
    }

    for previous_count in 1..rows {
        for body_count in 1..columns {
            let deletion = costs[previous_count - 1][body_count] + ALIGNMENT_GAP_COST;
            let insertion = costs[previous_count][body_count - 1] + ALIGNMENT_GAP_COST;
            let substitution =
                block_match_cost(&previous[previous_count - 1], bodies[body_count - 1])
                    .map_or(ALIGNMENT_UNAVAILABLE, |cost| {
                        costs[previous_count - 1][body_count - 1] + cost
                    });
            costs[previous_count][body_count] = deletion.min(insertion).min(substitution);
        }
    }

    let mut alignment = vec![None; bodies.len()];
    let (mut previous_count, mut body_count) = (previous.len(), bodies.len());
    while previous_count > 0 || body_count > 0 {
        if previous_count > 0
            && body_count > 0
            && block_match_cost(&previous[previous_count - 1], bodies[body_count - 1]).is_some_and(
                |cost| {
                    costs[previous_count][body_count]
                        == costs[previous_count - 1][body_count - 1] + cost
                },
            )
        {
            alignment[body_count - 1] = Some(previous_count - 1);
            previous_count -= 1;
            body_count -= 1;
        } else if previous_count > 0
            && costs[previous_count][body_count]
                == costs[previous_count - 1][body_count] + ALIGNMENT_GAP_COST
        {
            previous_count -= 1;
        } else {
            body_count -= 1;
        }
    }
    alignment
}

fn block_match_cost(block: &Block, body: &str) -> Option<usize> {
    match block.kind {
        BlockKind::Text => Some(usize::from(block.body != body)),
        BlockKind::Whiteboard => body.bytes().all(|byte| byte == b'\n').then_some(0),
    }
}

pub fn layouts(value: &str) -> Vec<BlockLayout> {
    let mut start_row = 0;

    block_ranges(value)
        .into_iter()
        .map(|range| {
            let body = &value[range.clone()];
            let row_count = body.bytes().filter(|byte| *byte == b'\n').count() + 1;
            let layout = BlockLayout {
                range: range.clone(),
                start_row,
                row_count,
            };

            start_row += row_count.saturating_sub(1)
                + usize::from(value.as_bytes().get(range.end) == Some(&b'\n'));
            layout
        })
        .collect()
}

pub(crate) fn layouts_after_edit(
    value: &str,
    range: &Range<usize>,
    replacement: &str,
) -> Vec<BlockLayout> {
    let mut text = String::with_capacity(value.len() - range.len() + replacement.len());
    text.push_str(&value[..range.start]);
    text.push_str(replacement);
    text.push_str(&value[range.end..]);
    layouts(&text)
}

fn block_ranges(value: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut segment_start = 0;

    for (marker_start, _) in value.match_indices(BLOCK_MARKER) {
        ranges.push(trim_trailing_boundary_newline(
            value,
            segment_start,
            marker_start,
        ));
        segment_start = marker_start + BLOCK_MARKER.len_utf8();
    }

    ranges.push(segment_start..value.len());
    ranges
}

fn trim_trailing_boundary_newline(
    value: &str,
    segment_start: usize,
    segment_end: usize,
) -> Range<usize> {
    let mut end = segment_end;

    if end > segment_start && value.as_bytes().get(end - 1) == Some(&b'\n') {
        end -= 1;
    }

    segment_start..end
}

pub fn block_index_at(layouts: &[BlockLayout], cursor: usize) -> Option<usize> {
    layouts
        .iter()
        .position(|layout| cursor <= layout.range.end)
        .or_else(|| layouts.len().checked_sub(1))
}

pub fn text_for_selection(
    value: &str,
    blocks: &[Block],
    layouts: &[BlockLayout],
    selection: Range<usize>,
) -> String {
    let selection = selection.start.min(value.len())..selection.end.min(value.len());
    let mut selected = String::new();
    let mut has_text_block = false;

    for (block, layout) in blocks.iter().zip(layouts) {
        if block.kind != BlockKind::Text
            || selection.end <= layout.range.start
            || selection.start >= layout.range.end
        {
            continue;
        }

        let start = selection.start.max(layout.range.start);
        let end = selection.end.min(layout.range.end);
        let Some(body) = value.get(start..end) else {
            continue;
        };
        if has_text_block {
            selected.push('\n');
        }
        selected.push_str(body);
        has_text_block = true;
    }

    selected
}

pub fn insert_block_at(blocks: &mut Vec<Block>, index: usize) -> usize {
    let new_index = index.min(blocks.len());
    blocks.insert(
        new_index,
        Block {
            id: None,
            kind: BlockKind::Text,
            body: String::new(),
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        },
    );
    new_index
}

pub fn split_block_at(blocks: &mut Vec<Block>, index: usize, offset: usize) -> Option<usize> {
    let block = blocks.get_mut(index)?;
    if block.kind != BlockKind::Text {
        return None;
    }
    if !block.body.is_char_boundary(offset) {
        return None;
    }

    let trailing_body = block.body.split_off(offset);
    let trailing_block = Block {
        id: None,
        kind: BlockKind::Text,
        body: trailing_body,
        syntax: block.syntax.clone(),
        syntax_manually_selected: block.syntax_manually_selected,
    };
    let new_index = index + 1;
    blocks.insert(new_index, trailing_block);
    Some(new_index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(body: &str) -> Block {
        Block {
            id: None,
            kind: BlockKind::Text,
            body: body.to_owned(),
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        }
    }

    fn persisted_block(id: i64, body: &str) -> Block {
        Block {
            id: Some(id),
            ..block(body)
        }
    }

    fn persisted_whiteboard(id: i64) -> Block {
        Block {
            id: Some(id),
            kind: BlockKind::Whiteboard,
            body: format!(r#"{{"id":{id}}}"#),
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        }
    }

    #[test]
    fn encode_decode_should_preserve_multiline_block_text() {
        let blocks = vec![block("fn main() {\n}"), block("ideas\n\nmore ideas")];
        let encoded = encode(&blocks);

        assert_eq!(decode(&encoded, &blocks), blocks);
    }

    #[test]
    fn encode_decode_should_preserve_newlines_at_block_boundaries() {
        let blocks = vec![block("first\n"), block("\nsecond")];
        let encoded = encode(&blocks);

        assert_eq!(decode(&encoded, &blocks), blocks);
    }

    #[test]
    fn layouts_should_count_rows_and_exclude_separator() {
        let value = encode(&[block("one\ntwo"), block("three")]);

        assert_eq!(
            layouts(&value),
            vec![
                BlockLayout {
                    range: 0..7,
                    start_row: 0,
                    row_count: 2,
                },
                BlockLayout {
                    range: 11..16,
                    start_row: 2,
                    row_count: 1,
                },
            ]
        );
    }

    #[test]
    fn decode_should_keep_blocks_when_text_is_added_before_marker() {
        let value = format!("one\nbetween{BLOCK_MARKER}two");
        let previous = vec![block("one"), block("two")];

        assert_eq!(
            decode(&value, &previous),
            vec![block("one\nbetween"), block("two")]
        );
    }

    #[test]
    fn decode_should_keep_blocks_when_text_is_added_after_marker() {
        let value = format!("one\n{BLOCK_MARKER}between\ntwo");
        let previous = vec![block("one"), block("two")];

        assert_eq!(
            decode(&value, &previous),
            vec![block("one"), block("between\ntwo")]
        );
    }

    #[test]
    fn sync_blocks_should_reuse_unchanged_body_allocation() {
        let previous = vec![block("unchanged"), block("before")];
        let unchanged_body_pointer = previous[0].body.as_ptr();

        let synced = sync_blocks(&encode(&[block("unchanged"), block("after")]), previous);

        assert_eq!(synced.blocks[0].body.as_ptr(), unchanged_body_pointer);
    }

    #[test]
    fn sync_blocks_should_report_only_changed_blocks() {
        let previous = vec![block("unchanged"), block("before")];

        let synced = sync_blocks(&encode(&[block("unchanged"), block("after")]), previous);

        assert_eq!(synced.changed, vec![false, true]);
    }

    #[test]
    fn sync_blocks_should_reuse_changed_body_capacity() {
        let mut body = String::with_capacity(64);
        body.push_str("before");
        let body_pointer = body.as_ptr();
        let previous = vec![Block {
            id: None,
            kind: BlockKind::Text,
            body,
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        }];

        let synced = sync_blocks("after", previous);

        assert_eq!(synced.blocks[0].body.as_ptr(), body_pointer);
    }

    #[test]
    fn sync_blocks_should_return_document_layouts() {
        let value = encode(&[block("first\nline"), block("\nsecond")]);

        let synced = sync_blocks(&value, Vec::new());

        assert_eq!(synced.layouts, layouts(&value));
    }

    #[test]
    fn layouts_should_keep_blocks_when_separator_line_has_text() {
        let value = format!("one\nbetween{BLOCK_MARKER}two");

        assert_eq!(
            layouts(&value),
            vec![
                BlockLayout {
                    range: 0..11,
                    start_row: 0,
                    row_count: 2,
                },
                BlockLayout {
                    range: 14..17,
                    start_row: 1,
                    row_count: 1,
                },
            ]
        );
    }

    #[test]
    fn block_index_at_should_use_block_before_separator() {
        let value = encode(&[block("one"), block("two")]);
        let block_layouts = layouts(&value);

        assert_eq!(block_index_at(&block_layouts, 3), Some(0));
    }

    #[test]
    fn text_for_selection_should_omit_whiteboard_spacer_rows() {
        let blocks = vec![block("before"), persisted_whiteboard(2), block("after")];
        let value = encode_for_editor(&blocks, 40);
        let block_layouts = layouts(&value);

        let selected = text_for_selection(&value, &blocks, &block_layouts, 0..value.len());

        assert_eq!(selected, "before\nafter");
    }

    #[test]
    fn text_for_selection_should_preserve_selection_within_one_text_block() {
        let blocks = vec![block("before"), persisted_whiteboard(2), block("after")];
        let value = encode_for_editor(&blocks, 40);
        let block_layouts = layouts(&value);

        let selected = text_for_selection(&value, &blocks, &block_layouts, 1..5);

        assert_eq!(selected, "efor");
    }

    #[test]
    fn insert_block_at_should_place_block_at_requested_index() {
        let mut blocks = vec![block("first"), block("last")];

        let inserted = insert_block_at(&mut blocks, 1);

        assert_eq!(inserted, 1);
    }

    #[test]
    fn split_block_at_should_move_trailing_text_into_a_new_block() {
        let mut blocks = vec![block("beforeafter")];

        let inserted = split_block_at(&mut blocks, 0, 6);

        assert_eq!(inserted, Some(1));
        assert_eq!(blocks, vec![block("before"), block("after")]);
    }

    #[test]
    fn split_block_at_should_preserve_the_selected_syntax() {
        let mut source = block("let value = 1;");
        source.syntax = "rust".to_owned();
        source.syntax_manually_selected = true;
        let mut blocks = vec![source];

        let inserted = split_block_at(&mut blocks, 0, 4);

        assert!(inserted.is_some());
        assert_eq!(blocks[1].syntax, "rust");
        assert!(blocks[1].syntax_manually_selected);
    }

    #[test]
    fn split_block_at_should_reject_an_invalid_utf8_boundary() {
        let mut blocks = vec![block("aé")];

        let inserted = split_block_at(&mut blocks, 0, 2);

        assert_eq!(inserted, None);
    }

    #[test]
    fn encode_should_hide_whiteboard_scene_json_from_editor() {
        let mut whiteboard = block(r#"{"elements":[{"id":1}]}"#);
        whiteboard.kind = BlockKind::Whiteboard;

        assert_eq!(
            encode(&[block("before"), whiteboard, block("after")]),
            "before\n\u{2063}\n\u{2063}after"
        );
    }

    #[test]
    fn encode_for_editor_should_reserve_requested_whiteboard_rows() {
        let mut whiteboard = block("{}");
        whiteboard.kind = BlockKind::Whiteboard;

        let document = encode_for_editor(&[block("before"), whiteboard, block("after")], 4);
        let block_layouts = layouts(&document);

        assert_eq!(block_layouts[1].row_count, 4);
    }

    #[test]
    fn sync_blocks_should_preserve_whiteboard_scene_json() {
        let mut whiteboard = block(r#"{"elements":[{"id":1}]}"#);
        whiteboard.kind = BlockKind::Whiteboard;
        let previous = vec![block("before"), whiteboard.clone(), block("after")];

        let synced = sync_blocks(&encode(&previous), previous);

        assert_eq!(synced.blocks[1], whiteboard);
        assert!(!synced.changed[1]);
    }

    #[test]
    fn sync_blocks_should_preserve_whiteboard_when_preceding_block_is_deleted() {
        let whiteboard = persisted_whiteboard(2);
        let after = persisted_block(3, "after");
        let previous = vec![
            persisted_block(1, "before"),
            whiteboard.clone(),
            after.clone(),
        ];
        let value = encode_for_editor(&[whiteboard.clone(), after.clone()], 72);

        let synced = sync_blocks(&value, previous);

        assert_eq!(synced.blocks, vec![whiteboard, after]);
    }

    #[test]
    fn sync_blocks_should_preserve_following_text_when_whiteboard_is_deleted() {
        let before = persisted_block(1, "before");
        let after = persisted_block(3, "after");
        let previous = vec![before.clone(), persisted_whiteboard(2), after.clone()];
        let value = encode(&[before.clone(), after.clone()]);

        let synced = sync_blocks(&value, previous);

        assert_eq!(synced.blocks, vec![before, after]);
    }

    #[test]
    fn sync_blocks_should_preserve_whiteboard_when_block_is_inserted_before_it() {
        let before = persisted_block(1, "before");
        let inserted = block("inserted");
        let whiteboard = persisted_whiteboard(2);
        let previous = vec![before.clone(), whiteboard.clone()];
        let value = encode_for_editor(&[before.clone(), inserted.clone(), whiteboard.clone()], 72);

        let synced = sync_blocks(&value, previous);

        assert_eq!(synced.blocks, vec![before, inserted, whiteboard],);
    }

    #[test]
    fn split_block_at_should_reject_whiteboard_blocks() {
        let mut whiteboard = block("{}");
        whiteboard.kind = BlockKind::Whiteboard;
        let mut blocks = vec![whiteboard];

        assert_eq!(split_block_at(&mut blocks, 0, 0), None);
    }
}
