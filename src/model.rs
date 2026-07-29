use std::ops::Range;

const BLOCK_MARKER: char = '\u{2063}';
const BLOCK_SEPARATOR: &str = "\n\u{2063}";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub id: Option<i64>,
    pub body: String,
    pub syntax: String,
    pub syntax_manually_selected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockLayout {
    pub range: Range<usize>,
    pub start_row: usize,
    pub row_count: usize,
}

pub fn encode(blocks: &[Block]) -> String {
    blocks
        .iter()
        .map(|block| block.body.as_str())
        .collect::<Vec<_>>()
        .join(BLOCK_SEPARATOR)
}

pub fn decode(value: &str, previous: &[Block]) -> Vec<Block> {
    block_ranges(value)
        .into_iter()
        .enumerate()
        .map(|(index, range)| Block {
            id: previous.get(index).and_then(|block| block.id),
            body: value[range].to_owned(),
            syntax: previous
                .get(index)
                .map_or_else(|| "text".to_owned(), |block| block.syntax.clone()),
            syntax_manually_selected: previous
                .get(index)
                .is_some_and(|block| block.syntax_manually_selected),
        })
        .collect()
}

pub fn layouts(value: &str) -> Vec<BlockLayout> {
    let mut scanned_to = 0;
    let mut start_row = 0;

    block_ranges(value)
        .into_iter()
        .map(|range| {
            start_row += value[scanned_to..range.start]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count();
            let body = &value[range.clone()];
            let row_count = body.bytes().filter(|byte| *byte == b'\n').count() + 1;
            let layout = BlockLayout {
                range: range.clone(),
                start_row,
                row_count,
            };

            scanned_to = range.start;
            layout
        })
        .collect()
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

pub fn insert_block_at(blocks: &mut Vec<Block>, index: usize) -> usize {
    let new_index = index.min(blocks.len());
    blocks.insert(
        new_index,
        Block {
            id: None,
            body: String::new(),
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        },
    );
    new_index
}

pub fn split_block_at(blocks: &mut Vec<Block>, index: usize, offset: usize) -> Option<usize> {
    let block = blocks.get_mut(index)?;
    if !block.body.is_char_boundary(offset) {
        return None;
    }

    let trailing_body = block.body.split_off(offset);
    let trailing_block = Block {
        id: None,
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
            body: body.to_owned(),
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
    fn layouts_should_keep_blocks_when_separator_line_has_text() {
        let value = format!("one\nbetween{BLOCK_MARKER}two");

        assert_eq!(layouts(&value).len(), 2);
    }

    #[test]
    fn block_index_at_should_use_block_before_separator() {
        let value = encode(&[block("one"), block("two")]);
        let block_layouts = layouts(&value);

        assert_eq!(block_index_at(&block_layouts, 3), Some(0));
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
}
