//! Commands that work on whole lines: comment, move, duplicate and delete.
//! Each acts on every line a selection touches, for all cursors at once, as
//! one undo step.

use crate::{EditorSurface, InputOutcome, InputRouter, InvalidationKind, SurfaceError};
use mockaco_core::{Affinity, Edit, Grouping, Selection, SelectionSet, Transaction};
use std::ops::RangeInclusive;

/// The lines the selections touch, as sorted blocks of neighboring lines. A
/// selection that ends at the very start of a line does not touch it.
fn line_blocks(surface: &EditorSurface) -> Vec<RangeInclusive<usize>> {
    let map = surface.editor.document().position_map();
    let mut ranges: Vec<(usize, usize)> = surface
        .editor
        .selections()
        .selections()
        .iter()
        .map(|selection| {
            let range = selection.ordered_range();
            let first = map.byte_to_line(range.start).unwrap_or(0);
            let mut last = map.byte_to_line(range.end).unwrap_or(first);
            if last > first && map.line_start(last).ok() == Some(range.end) {
                last -= 1;
            }
            (first, last)
        })
        .collect();
    ranges.sort_unstable();
    let mut blocks: Vec<(usize, usize)> = Vec::new();
    for (first, last) in ranges {
        match blocks.last_mut() {
            Some(block) if first <= block.1 + 1 => block.1 = block.1.max(last),
            _ => blocks.push((first, last)),
        }
    }
    blocks.into_iter().map(|(a, b)| a..=b).collect()
}

fn changed() -> InputOutcome {
    InputOutcome {
        document_changed: true,
        selection_changed: true,
        ..InputOutcome::handled()
    }
}

impl InputRouter {
    fn commit(
        &mut self,
        surface: &mut EditorSurface,
        edits: Vec<Edit>,
        selections: impl IntoIterator<Item = Selection>,
    ) -> Result<InputOutcome, SurfaceError> {
        surface.apply_transaction(&Transaction::from_edits(edits), Grouping::Separate)?;
        let len = surface.editor.document().text().len();
        let selections: Vec<_> = selections
            .into_iter()
            .map(|s| Selection::range(s.anchor.min(len), s.head.min(len)))
            .collect();
        surface.editor.set_selections(SelectionSet::new(selections));
        surface.invalidation.push(InvalidationKind::Selection, None);
        self.goal_column = None;
        Ok(changed())
    }

    /// Comments the touched lines with the language's line comment, or takes
    /// it away when every one of them that has text is commented. A language
    /// without a line comment does nothing.
    pub(crate) fn toggle_line_comment(
        &mut self,
        surface: &mut EditorSurface,
    ) -> Result<InputOutcome, SurfaceError> {
        let Some(marker) = surface.language().line_comment() else {
            return Ok(InputOutcome::handled());
        };
        let text = surface.editor.document().text();
        let map = surface.editor.document().position_map();
        let lines: Vec<(usize, String)> = line_blocks(surface)
            .into_iter()
            .flatten()
            .filter_map(|line| {
                let start = map.line_start(line).ok()?;
                let end = map.line_end(line).ok()?;
                Some((start, text.slice(start..end).into_owned()))
            })
            .collect();
        let blank = |line: &str| line.trim().is_empty();
        let all_blank = lines.iter().all(|(_, line)| blank(line));
        let targets: Vec<&(usize, String)> = lines
            .iter()
            .filter(|(_, line)| all_blank || !blank(line))
            .collect();
        let indent = |line: &str| line.len() - line.trim_start_matches([' ', '\t']).len();
        let uncomment = !all_blank
            && targets
                .iter()
                .all(|(_, line)| line[indent(line)..].starts_with(marker));
        let column = targets
            .iter()
            .map(|(_, line)| indent(line))
            .min()
            .unwrap_or(0);
        let edits: Vec<Edit> = targets
            .iter()
            .map(|(start, line)| {
                if uncomment {
                    let at = indent(line);
                    let mut len = marker.len();
                    if line[at + len..].starts_with(' ') {
                        len += 1;
                    }
                    Edit::delete(start + at..start + at + len)
                } else {
                    Edit::insert(start + column, format!("{marker} "))
                }
            })
            .collect();
        if edits.is_empty() {
            return Ok(InputOutcome::handled());
        }
        let before = surface.editor.selections().clone();
        let applied =
            surface.apply_transaction(&Transaction::from_edits(edits), Grouping::Separate)?;
        // A caret where the marker goes in moves behind it.
        let after: Vec<Selection> = before
            .selections()
            .iter()
            .map(|selection| {
                if selection.is_caret() {
                    Selection::caret(
                        applied
                            .change_map
                            .map_offset(selection.head, Affinity::After),
                    )
                } else {
                    selection.map(&applied.change_map)
                }
            })
            .collect();
        surface.editor.set_selections(SelectionSet::new(after));
        surface.invalidation.push(InvalidationKind::Selection, None);
        Ok(changed())
    }

    /// Swaps each touched block of lines with the line above or below it. A
    /// block at the edge of the document stays.
    pub(crate) fn move_lines(
        &mut self,
        surface: &mut EditorSurface,
        up: bool,
    ) -> Result<InputOutcome, SurfaceError> {
        let text = surface.editor.document().text();
        let map = surface.editor.document().position_map();
        let selections = surface.editor.selections().selections().to_vec();
        let mut edits = Vec::new();
        // `(first byte, last byte, shift)` of each block that moves.
        let mut shifts: Vec<(usize, usize, isize)> = Vec::new();
        for block in line_blocks(surface) {
            let (first, last) = (*block.start(), *block.end());
            if (up && first == 0) || (!up && last + 1 >= map.line_count()) {
                continue;
            }
            let (Ok(start), Ok(end)) = (map.line_start(first), map.line_end(last)) else {
                continue;
            };
            let lines = text.slice(start..end);
            let neighbor = if up { first - 1 } else { last + 1 };
            let (Ok(n_start), Ok(n_end)) = (map.line_start(neighbor), map.line_end(neighbor))
            else {
                continue;
            };
            let other = text.slice(n_start..n_end);
            // The line break between the two stays between them.
            let (range, replacement, shift) = if up {
                let eol = text.slice(n_end..start);
                (
                    n_start..end,
                    format!("{lines}{eol}{other}"),
                    -((other.len() + eol.len()) as isize),
                )
            } else {
                let eol = text.slice(end..n_start);
                (
                    start..n_end,
                    format!("{other}{eol}{lines}"),
                    (other.len() + eol.len()) as isize,
                )
            };
            // A selection ending at the next line's start moves along.
            let reach = map.line_start(last + 1).unwrap_or(end).max(end);
            shifts.push((start, reach, shift));
            edits.push(Edit::replace(range, replacement));
        }
        if edits.is_empty() {
            return Ok(InputOutcome::handled());
        }
        let shift = |offset: usize| {
            shifts
                .iter()
                .find(|(start, end, _)| (*start..=*end).contains(&offset))
                .map_or(offset, |(_, _, by)| offset.saturating_add_signed(*by))
        };
        let moved: Vec<_> = selections
            .iter()
            .map(|s| Selection::range(shift(s.anchor), shift(s.head)))
            .collect();
        self.commit(surface, edits, moved)
    }

    /// Copies each touched block of lines above or below itself. The
    /// selections end up in the upper or the lower copy.
    pub(crate) fn duplicate_lines(
        &mut self,
        surface: &mut EditorSurface,
        up: bool,
    ) -> Result<InputOutcome, SurfaceError> {
        let eol = surface.line_ending();
        let text = surface.editor.document().text();
        let map = surface.editor.document().position_map();
        let selections = surface.editor.selections().selections().to_vec();
        let mut edits = Vec::new();
        // `(first byte, last byte, shift)`: where selections of a block go.
        let mut shifts = Vec::new();
        let mut added = 0;
        for block in line_blocks(surface) {
            let (Ok(start), Ok(end)) = (map.line_start(*block.start()), map.line_end(*block.end()))
            else {
                continue;
            };
            let lines = text.slice(start..end);
            let length = lines.len() + eol.len();
            let reach = map.line_start(*block.end() + 1).unwrap_or(end).max(end);
            if up {
                edits.push(Edit::insert(start, format!("{lines}{eol}")));
                shifts.push((start, reach, added));
            } else {
                edits.push(Edit::insert(end, format!("{eol}{lines}")));
                shifts.push((start, reach, added + length));
            }
            added += length;
        }
        let shift = |offset: usize| {
            shifts
                .iter()
                .find(|(start, end, _)| (*start..=*end).contains(&offset))
                .map_or(offset, |(_, _, by)| offset + by)
        };
        let moved: Vec<_> = selections
            .iter()
            .map(|s| Selection::range(shift(s.anchor), shift(s.head)))
            .collect();
        self.commit(surface, edits, moved)
    }

    /// Removes the touched lines. Each cursor stays at its column on the line
    /// that takes their place.
    pub(crate) fn delete_lines(
        &mut self,
        surface: &mut EditorSurface,
    ) -> Result<InputOutcome, SurfaceError> {
        let text = surface.editor.document().text();
        let map = surface.editor.document().position_map();
        let selections = surface.editor.selections().selections().to_vec();
        let count = map.line_count();
        let mut edits = Vec::new();
        // `(line after the removal, column in characters)` of each caret.
        let mut carets = Vec::new();
        let mut removed = 0;
        for block in line_blocks(surface) {
            let (first, last) = (*block.start(), *block.end());
            let (Ok(start), Ok(end)) = (map.line_start(first), map.line_end(last)) else {
                continue;
            };
            let range = if last + 1 < count {
                start..map.line_start(last + 1).unwrap_or(end)
            } else if first > 0 {
                // The last line has no break of its own: the one before goes.
                map.line_end(first - 1).unwrap_or(start)..text.len()
            } else {
                0..text.len()
            };
            let column = selections
                .iter()
                .map(|s| s.head)
                .find(|head| (start..=end).contains(head))
                .map_or(0, |head| {
                    let line = map.byte_to_line(head).unwrap_or(first);
                    let from = map.line_start(line).unwrap_or(head);
                    text.slice(from..head).chars().count()
                });
            carets.push((first - removed, column));
            removed += last - first + 1;
            if !range.is_empty() {
                edits.push(Edit::delete(range));
            }
        }
        if edits.is_empty() {
            return Ok(InputOutcome::handled());
        }
        surface.apply_transaction(&Transaction::from_edits(edits), Grouping::Separate)?;
        let text = surface.editor.document().text();
        let map = surface.editor.document().position_map();
        let after: Vec<Selection> = carets
            .into_iter()
            .map(|(line, column)| {
                let line = line.min(map.line_count().saturating_sub(1));
                let start = map.line_start(line).unwrap_or(0);
                let end = map.line_end(line).unwrap_or(start);
                let offset = text
                    .slice(start..end)
                    .char_indices()
                    .nth(column)
                    .map_or(end, |(at, _)| start + at);
                Selection::caret(offset)
            })
            .collect();
        surface.editor.set_selections(SelectionSet::new(after));
        surface.invalidation.push(InvalidationKind::Selection, None);
        self.goal_column = None;
        Ok(changed())
    }
}

#[cfg(test)]
mod tests {
    use crate::{EditCommand, EditorSurface, InputEvent, InputRouter, Language, SurfaceGeometry};
    use mockaco_core::{Selection, SelectionSet};
    use mockaco_renderer::DisplayConfig;

    fn surface(text: &str, selections: &[(usize, usize)]) -> EditorSurface {
        let mut surface = EditorSurface::with_language(
            text,
            DisplayConfig::unwrapped(),
            SurfaceGeometry::default(),
            Language::Rust,
        );
        surface.editor_mut().set_selections(SelectionSet::new(
            selections.iter().map(|&(a, h)| Selection::range(a, h)),
        ));
        surface
    }

    fn run(surface: &mut EditorSurface, command: EditCommand) -> String {
        InputRouter::default()
            .route(surface, InputEvent::Command(command))
            .unwrap();
        surface.document().text().to_string()
    }

    fn selections(surface: &EditorSurface) -> Vec<(usize, usize)> {
        surface
            .editor()
            .selections()
            .selections()
            .iter()
            .map(|s| (s.anchor, s.head))
            .collect()
    }

    #[test]
    fn comments_at_the_least_indentation_and_back_in_one_step_each() {
        let text = "  a\n\n    b\nc\n";
        let mut surface = surface(text, &[(2, 2), (6, 10)]);
        let commented = run(&mut surface, EditCommand::ToggleLineComment);
        assert_eq!(commented, "  // a\n\n  //   b\nc\n");
        assert_eq!(selections(&surface)[0], (5, 5));
        assert_eq!(run(&mut surface, EditCommand::ToggleLineComment), text);
        assert!(surface.undo());
        assert_eq!(surface.document().text().to_string(), commented);
        assert!(surface.undo());
        assert_eq!(surface.document().text().to_string(), text);
    }

    #[test]
    fn a_language_without_a_marker_does_nothing() {
        let mut surface = surface("a\n", &[(0, 0)]);
        surface.set_language(Language::Plain);
        assert_eq!(run(&mut surface, EditCommand::ToggleLineComment), "a\n");
    }

    #[test]
    fn moves_blocks_and_keeps_line_breaks_and_selections() {
        let mut s = surface("one\r\ntwo\r\nthree", &[(11, 11)]);
        assert_eq!(run(&mut s, EditCommand::MoveLineUp), "one\r\nthree\r\ntwo");
        assert_eq!(selections(&s), [(6, 6)]);
        assert_eq!(
            run(&mut s, EditCommand::MoveLineDown),
            "one\r\ntwo\r\nthree"
        );
        assert_eq!(selections(&s), [(11, 11)]);
        // The last line stays where it is.
        assert_eq!(
            run(&mut s, EditCommand::MoveLineDown),
            "one\r\ntwo\r\nthree"
        );
        // Two cursors, one line apart.
        let mut s = surface("a\nb\nc\nd\n", &[(0, 0), (4, 4)]);
        assert_eq!(run(&mut s, EditCommand::MoveLineDown), "b\na\nd\nc\n");
        assert_eq!(selections(&s), [(2, 2), (6, 6)]);
        // A selection ending at the next line's start moves one line only.
        let mut s = surface("a\nb\nc", &[(0, 2)]);
        assert_eq!(run(&mut s, EditCommand::MoveLineDown), "b\na\nc");
        assert_eq!(selections(&s), [(2, 4)]);
    }

    #[test]
    fn duplicates_up_and_down() {
        let mut s = surface("a\nbb\nc", &[(0, 0), (6, 6)]);
        assert_eq!(run(&mut s, EditCommand::CopyLineDown), "a\na\nbb\nc\nc");
        assert_eq!(selections(&s), [(2, 2), (10, 10)]);
        let mut s = surface("a\nbb\nc", &[(3, 3)]);
        assert_eq!(run(&mut s, EditCommand::CopyLineUp), "a\nbb\nbb\nc");
        assert_eq!(selections(&s), [(3, 3)]);
        assert!(s.undo());
        assert_eq!(s.document().text().to_string(), "a\nbb\nc");
    }

    #[test]
    fn deletes_lines_and_keeps_the_column() {
        let mut s = surface("abc\ndef\nghi", &[(5, 5)]);
        assert_eq!(run(&mut s, EditCommand::DeleteLine), "abc\nghi");
        assert_eq!(selections(&s), [(5, 5)]);
        assert_eq!(run(&mut s, EditCommand::DeleteLine), "abc");
        assert_eq!(selections(&s), [(1, 1)]);
        assert_eq!(run(&mut s, EditCommand::DeleteLine), "");
        let mut s = surface("a\nb\nc\nd", &[(0, 0), (4, 4)]);
        assert_eq!(run(&mut s, EditCommand::DeleteLine), "b\nd");
        assert_eq!(selections(&s), [(0, 0), (2, 2)]);
    }
}
