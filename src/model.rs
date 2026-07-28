use std::ops::Range;

const NOTE_MARKER: char = '\u{2063}';
const NOTE_SEPARATOR: &str = "\n\u{2063}";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub id: Option<i64>,
    pub body: String,
    pub syntax: String,
    pub syntax_manually_selected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteLayout {
    pub range: Range<usize>,
    pub start_row: usize,
    pub row_count: usize,
}

pub fn encode(notes: &[Note]) -> String {
    notes
        .iter()
        .map(|note| note.body.as_str())
        .collect::<Vec<_>>()
        .join(NOTE_SEPARATOR)
}

pub fn decode(value: &str, previous: &[Note]) -> Vec<Note> {
    note_ranges(value)
        .into_iter()
        .enumerate()
        .map(|(index, range)| Note {
            id: previous.get(index).and_then(|note| note.id),
            body: value[range].to_owned(),
            syntax: previous
                .get(index)
                .map_or_else(|| "text".to_owned(), |note| note.syntax.clone()),
            syntax_manually_selected: previous
                .get(index)
                .is_some_and(|note| note.syntax_manually_selected),
        })
        .collect()
}

pub fn layouts(value: &str) -> Vec<NoteLayout> {
    let mut scanned_to = 0;
    let mut start_row = 0;

    note_ranges(value)
        .into_iter()
        .map(|range| {
            start_row += value[scanned_to..range.start]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count();
            let body = &value[range.clone()];
            let row_count = body.bytes().filter(|byte| *byte == b'\n').count() + 1;
            let layout = NoteLayout {
                range: range.clone(),
                start_row,
                row_count,
            };

            scanned_to = range.start;
            layout
        })
        .collect()
}

fn note_ranges(value: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut segment_start = 0;

    for (marker_start, _) in value.match_indices(NOTE_MARKER) {
        ranges.push(trim_trailing_boundary_newline(
            value,
            segment_start,
            marker_start,
        ));
        segment_start = marker_start + NOTE_MARKER.len_utf8();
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

pub fn note_index_at(layouts: &[NoteLayout], cursor: usize) -> Option<usize> {
    layouts
        .iter()
        .position(|layout| cursor <= layout.range.end)
        .or_else(|| layouts.len().checked_sub(1))
}

pub fn insert_note_after(notes: &mut Vec<Note>, index: usize) -> usize {
    let new_index = (index + 1).min(notes.len());
    notes.insert(
        new_index,
        Note {
            id: None,
            body: String::new(),
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        },
    );
    new_index
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(body: &str) -> Note {
        Note {
            id: None,
            body: body.to_owned(),
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        }
    }

    #[test]
    fn encode_decode_should_preserve_multiline_note_text() {
        let notes = vec![note("fn main() {\n}"), note("ideas\n\nmore ideas")];
        let encoded = encode(&notes);

        assert_eq!(decode(&encoded, &notes), notes);
    }

    #[test]
    fn encode_decode_should_preserve_newlines_at_note_boundaries() {
        let notes = vec![note("first\n"), note("\nsecond")];
        let encoded = encode(&notes);

        assert_eq!(decode(&encoded, &notes), notes);
    }

    #[test]
    fn layouts_should_count_rows_and_exclude_separator() {
        let value = encode(&[note("one\ntwo"), note("three")]);

        assert_eq!(
            layouts(&value),
            vec![
                NoteLayout {
                    range: 0..7,
                    start_row: 0,
                    row_count: 2,
                },
                NoteLayout {
                    range: 11..16,
                    start_row: 2,
                    row_count: 1,
                },
            ]
        );
    }

    #[test]
    fn decode_should_keep_blocks_when_text_is_added_before_marker() {
        let value = format!("one\nbetween{NOTE_MARKER}two");
        let previous = vec![note("one"), note("two")];

        assert_eq!(
            decode(&value, &previous),
            vec![note("one\nbetween"), note("two")]
        );
    }

    #[test]
    fn decode_should_keep_blocks_when_text_is_added_after_marker() {
        let value = format!("one\n{NOTE_MARKER}between\ntwo");
        let previous = vec![note("one"), note("two")];

        assert_eq!(
            decode(&value, &previous),
            vec![note("one"), note("between\ntwo")]
        );
    }

    #[test]
    fn layouts_should_keep_blocks_when_separator_line_has_text() {
        let value = format!("one\nbetween{NOTE_MARKER}two");

        assert_eq!(layouts(&value).len(), 2);
    }

    #[test]
    fn note_index_at_should_use_note_before_separator() {
        let value = encode(&[note("one"), note("two")]);
        let note_layouts = layouts(&value);

        assert_eq!(note_index_at(&note_layouts, 3), Some(0));
    }

    #[test]
    fn insert_note_after_should_place_note_below_active_note() {
        let mut notes = vec![note("first"), note("last")];

        let inserted = insert_note_after(&mut notes, 0);

        assert_eq!(inserted, 1);
    }
}
