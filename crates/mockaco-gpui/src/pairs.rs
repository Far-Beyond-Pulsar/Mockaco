//! Brackets and quotes: closing them as they are typed, and finding the
//! partner of the one at the caret. Which characters pair is the host's to
//! say, for each language ([`PairRules`]); without rules nothing happens.

use crate::{EditorSurface, InputOutcome, InputRouter, InvalidationKind, SurfaceError};
use mockaco_core::{Edit, Selection, SelectionSet, Transaction};

/// The pairs of one language.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PairRules {
    /// Highlighted with their partner, and a new line between them indents.
    pub brackets: Vec<(char, char)>,
    /// Closed as the opening character is typed. A quote has the same
    /// character on both sides.
    pub auto_close: Vec<(char, char)>,
}

/// How far, in characters, the partner of a bracket is looked for.
const PARTNER_SEARCH_LIMIT: usize = 50_000;
/// Closing characters remembered as inserted by the editor.
const MAX_AUTO_CLOSERS: usize = 256;

/// Characters a closing character may be inserted in front of.
fn closes_before(next: Option<char>) -> bool {
    next.is_none_or(|c| c.is_whitespace() || ")]}>,.;:=".contains(c))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Code,
    Text,
}

impl EditorSurface {
    /// The pairs of the document's language.
    pub fn set_pair_rules(&mut self, rules: PairRules) {
        self.pair_rules = rules;
        self.auto_closers.clear();
        self.bracket_match.set(None);
        self.invalidation.push(InvalidationKind::Decoration, None);
    }

    pub fn pair_rules(&self) -> &PairRules {
        &self.pair_rules
    }

    /// Whether typing an opening bracket or quote also inserts the closing
    /// one (on by default).
    pub fn set_auto_close(&mut self, auto_close: bool) {
        self.auto_close = auto_close;
        self.auto_closers.clear();
    }

    pub fn auto_close(&self) -> bool {
        self.auto_close
    }

    /// Whether the highlighter reads the character at `at` as part of a
    /// string or a comment. Text it has not seen counts as code.
    fn class_at(&self, at: usize) -> Class {
        let tokens = self.highlights.tokens_in_range(at..at.saturating_add(1));
        let text = tokens.iter().any(|token| {
            let kind = token.kind.as_str();
            kind.starts_with("string")
                || kind.starts_with("comment")
                || kind.starts_with("character")
        });
        if text {
            Class::Text
        } else {
            Class::Code
        }
    }

    /// Whether a character typed at `at` would land inside a string or a
    /// comment.
    fn typing_in_text(&self, at: usize) -> bool {
        let Some(before) = at.checked_sub(1) else {
            return false;
        };
        let tokens = self.highlights.tokens_in_range(before..at);
        let Some(token) = tokens.last() else {
            return false;
        };
        let kind = token.kind.as_str();
        let string = kind.starts_with("string") || kind.starts_with("character");
        let comment = kind.starts_with("comment");
        if !string && !comment {
            return false;
        }
        if at < token.range.end {
            return true;
        }
        let text = self.editor.document().text();
        // At the token's end: still inside a line comment, and inside a
        // string that has no closing quote yet.
        let at_line_end = matches!(text.char_at(at), None | Some('\n' | '\r'));
        if comment {
            return at_line_end;
        }
        let token_text = text.slice(token.range.clone());
        let quote = token_text.chars().find(|c| matches!(c, '"' | '\'' | '`'));
        at_line_end && quote.is_some_and(|quote| token_text.matches(quote).count() < 2)
    }

    /// The bracket at the primary caret (after it, else before it) and its
    /// partner, as byte offsets.
    pub fn matching_bracket(&self) -> Option<(usize, usize)> {
        let selection = self.editor.selections().primary()?;
        if !selection.is_caret() || self.pair_rules.brackets.is_empty() {
            return None;
        }
        let version = self.editor.document().version();
        let caret = selection.head;
        if let Some((v, c, found)) = self.bracket_match.get() {
            if v == version && c == caret {
                return found;
            }
        }
        let found = self.find_match(caret);
        self.bracket_match.set(Some((version, caret, found)));
        found
    }

    fn find_match(&self, caret: usize) -> Option<(usize, usize)> {
        let text = self.editor.document().text();
        let brackets = &self.pair_rules.brackets;
        let bracket_at = |at: usize| {
            let c = text.char_at(at)?;
            brackets
                .iter()
                .find(|(open, close)| c == *open || c == *close)
                .map(|&pair| (at, c, pair))
        };
        let (at, found, (open, close)) =
            bracket_at(caret).or_else(|| bracket_at(text.chars_before(caret).next()?.0))?;
        let class = self.class_at(at);
        let forward = found == open;
        let mut depth = 0usize;
        let mut scan = |(offset, c): (usize, char)| {
            if (c != open && c != close) || self.class_at(offset) != class {
                return None;
            }
            if c == found {
                depth += 1;
                None
            } else if depth == 0 {
                Some(offset)
            } else {
                depth -= 1;
                None
            }
        };
        let partner = if forward {
            text.chars_from(at + found.len_utf8())
                .take(PARTNER_SEARCH_LIMIT)
                .find_map(&mut scan)
        } else {
            text.chars_before(at)
                .take(PARTNER_SEARCH_LIMIT)
                .find_map(&mut scan)
        }?;
        Some((at, partner))
    }

    /// Carries the remembered closing characters through an edit.
    pub(crate) fn map_auto_closers(&mut self, changes: &mockaco_core::ChangeMap) {
        self.auto_closers.retain_mut(|at| {
            let removed = changes
                .edits()
                .iter()
                .any(|edit| edit.range.start <= *at && *at < edit.range.end);
            if !removed {
                *at = changes.map_offset(*at, mockaco_core::Affinity::After);
            }
            !removed
        });
    }

    /// Both offsets around an empty pair at `caret`, for Backspace.
    pub(crate) fn empty_pair_at(&self, caret: usize) -> Option<std::ops::Range<usize>> {
        if !self.auto_close {
            return None;
        }
        let text = self.editor.document().text();
        let (start, open) = text.chars_before(caret).next()?;
        let close = text.char_at(caret)?;
        self.pair_rules
            .auto_close
            .contains(&(open, close))
            .then(|| start..caret + close.len_utf8())
    }
}

enum Action {
    /// Insert the text over the selection.
    Plain,
    /// Insert both characters, the caret between them.
    Pair,
    /// Move past the closing character that is already there.
    Over,
    /// Put the pair around the selection.
    Wrap,
}

impl InputRouter {
    /// A character typed at every cursor, closing pairs as the rules say.
    /// `None` when the rules have nothing to do with it.
    pub(crate) fn type_pair(
        &mut self,
        surface: &mut EditorSurface,
        typed: &str,
    ) -> Result<Option<InputOutcome>, SurfaceError> {
        let mut chars = typed.chars();
        let (Some(c), None) = (chars.next(), chars.next()) else {
            return Ok(None);
        };
        if !surface.auto_close {
            return Ok(None);
        }
        let pairs = &surface.pair_rules.auto_close;
        let opens = pairs.iter().find(|(open, _)| *open == c).copied();
        let closes = pairs.iter().any(|(_, close)| *close == c);
        if opens.is_none() && !closes {
            return Ok(None);
        }
        let text = surface.editor.document().text();
        let selections = surface.editor.selections().selections().to_vec();
        let actions: Vec<Action> = selections
            .iter()
            .map(|selection| {
                if !selection.is_caret() {
                    return if opens.is_some() {
                        Action::Wrap
                    } else {
                        Action::Plain
                    };
                }
                let at = selection.head;
                if closes && text.char_at(at) == Some(c) && surface.auto_closers.contains(&at) {
                    return Action::Over;
                }
                let Some((open, close)) = opens else {
                    return Action::Plain;
                };
                let quote = open == close;
                let after_word = text
                    .chars_before(at)
                    .next()
                    .is_some_and(|(_, c)| c.is_alphanumeric() || c == '_' || c == open);
                if !closes_before(text.char_at(at))
                    || (quote && after_word)
                    || surface.typing_in_text(at)
                {
                    Action::Plain
                } else {
                    Action::Pair
                }
            })
            .collect();

        let close = opens.map_or(c, |(_, close)| close);
        let mut edits = Vec::new();
        let mut after = Vec::new();
        let mut inserted = Vec::new();
        let mut over = Vec::new();
        let mut delta = 0isize;
        for (selection, action) in selections.iter().zip(actions) {
            let range = selection.ordered_range();
            let shifted = |offset: usize| offset.saturating_add_signed(delta);
            match action {
                Action::Plain => {
                    let caret = shifted(range.start) + c.len_utf8();
                    after.push(Selection::caret(caret));
                    delta += c.len_utf8() as isize - range.len() as isize;
                    edits.push(Edit::replace(range, typed));
                }
                Action::Pair => {
                    let caret = shifted(range.start) + c.len_utf8();
                    after.push(Selection::caret(caret));
                    inserted.push(caret);
                    delta += (c.len_utf8() + close.len_utf8()) as isize;
                    edits.push(Edit::insert(range.start, format!("{c}{close}")));
                }
                Action::Over => {
                    after.push(Selection::caret(shifted(range.start) + c.len_utf8()));
                    over.push(range.start);
                }
                Action::Wrap => {
                    let start = shifted(range.start) + c.len_utf8();
                    let end = start + range.len();
                    after.push(if selection.is_forward() {
                        Selection::range(start, end)
                    } else {
                        Selection::range(end, start)
                    });
                    delta += (c.len_utf8() + close.len_utf8()) as isize;
                    edits.push(Edit::insert(range.start, c.to_string()));
                    edits.push(Edit::insert(range.end, close.to_string()));
                }
            }
        }
        surface.auto_closers.retain(|at| !over.contains(at));
        let document_changed = !edits.is_empty();
        if document_changed {
            surface.apply_transaction(&Transaction::from_edits(edits), self.grouping())?;
        }
        surface.auto_closers.extend(inserted);
        let excess = surface.auto_closers.len().saturating_sub(MAX_AUTO_CLOSERS);
        surface.auto_closers.drain(..excess);
        surface.editor.set_selections(SelectionSet::new(after));
        surface.invalidation.push(InvalidationKind::Selection, None);
        self.goal_column = None;
        Ok(Some(InputOutcome {
            document_changed,
            selection_changed: true,
            ..InputOutcome::handled()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::PairRules;
    use crate::{
        EditorSurface, InputEvent, InputRouter, Key, KeyEvent, KeyModifiers, Language,
        SurfaceGeometry,
    };
    use mockaco_core::{Selection, SelectionSet};
    use mockaco_renderer::DisplayConfig;

    fn rules() -> PairRules {
        let brackets = vec![('(', ')'), ('[', ']'), ('{', '}')];
        let mut auto_close = brackets.clone();
        auto_close.push(('"', '"'));
        PairRules {
            brackets,
            auto_close,
        }
    }

    fn surface(text: &str, caret: usize) -> EditorSurface {
        let mut surface = EditorSurface::with_language(
            text,
            DisplayConfig::unwrapped(),
            SurfaceGeometry::default(),
            Language::Rust,
        );
        surface.set_pair_rules(rules());
        surface.flush_language();
        put(&mut surface, caret);
        surface
    }

    fn put(surface: &mut EditorSurface, caret: usize) {
        surface
            .editor_mut()
            .set_selections(SelectionSet::caret(caret));
    }

    fn type_text(router: &mut InputRouter, surface: &mut EditorSurface, text: &str) -> String {
        for c in text.chars() {
            router
                .route(surface, InputEvent::Text(c.to_string()))
                .unwrap();
            surface.flush_language();
        }
        surface.document().text().to_string()
    }

    fn backspace(router: &mut InputRouter, surface: &mut EditorSurface) -> String {
        let event = KeyEvent {
            key: Key::Backspace,
            modifiers: KeyModifiers::default(),
        };
        router.route(surface, InputEvent::Key(event)).unwrap();
        surface.document().text().to_string()
    }

    fn head(surface: &EditorSurface) -> usize {
        surface.editor().selections().primary().unwrap().head
    }

    #[test]
    fn closes_steps_over_and_deletes_the_empty_pair() {
        let mut router = InputRouter::default();
        let mut s = surface("", 0);
        assert_eq!(type_text(&mut router, &mut s, "f([{"), "f([{}])");
        assert_eq!(type_text(&mut router, &mut s, "}]"), "f([{}])");
        assert_eq!(head(&s), 6);
        assert_eq!(type_text(&mut router, &mut s, ")"), "f([{}])");
        // A closing character that was not inserted here is typed as usual.
        put(&mut s, 6);
        assert_eq!(type_text(&mut router, &mut s, ")"), "f([{}]))");
        put(&mut s, 4);
        assert_eq!(backspace(&mut router, &mut s), "f([]))");
    }

    #[test]
    fn wraps_a_selection() {
        let mut router = InputRouter::default();
        let mut s = surface("ab cd", 0);
        s.editor_mut().set_selections(SelectionSet::new([
            Selection::range(0, 2),
            Selection::range(5, 3),
        ]));
        assert_eq!(type_text(&mut router, &mut s, "("), "(ab) (cd)");
        let selections: Vec<_> = s
            .editor()
            .selections()
            .selections()
            .iter()
            .map(|s| (s.anchor, s.head))
            .collect();
        assert_eq!(selections, [(1, 3), (8, 6)]);
    }

    #[test]
    fn leaves_words_strings_and_comments_alone() {
        let mut router = InputRouter::default();
        let mut s = surface("word", 0);
        assert_eq!(type_text(&mut router, &mut s, "("), "(word");
        let mut s = surface("x // note", 9);
        assert_eq!(type_text(&mut router, &mut s, "("), "x // note(");
        let mut s = surface("let a = \"hi\";", 11);
        assert_eq!(type_text(&mut router, &mut s, "["), "let a = \"hi[\";");
        let mut s = surface("ab", 2);
        assert_eq!(type_text(&mut router, &mut s, "\""), "ab\"");
    }

    #[test]
    fn off_means_plain_typing() {
        let mut router = InputRouter::default();
        let mut s = surface("", 0);
        s.set_auto_close(false);
        assert_eq!(type_text(&mut router, &mut s, "("), "(");
    }

    #[test]
    fn finds_the_partner_skipping_strings() {
        let text = "fn a() { let s = \"}\"; }";
        let mut s = surface(text, 7);
        let open = text.find('{').unwrap();
        let close = text.rfind('}').unwrap();
        assert_eq!(s.matching_bracket(), Some((open, close)));
        // The caret just after the closing one.
        put(&mut s, close + 1);
        assert_eq!(s.matching_bracket(), Some((close, open)));
        assert_eq!(s.render_frame().bracket_matches.len(), 2);
        put(&mut s, 1);
        assert_eq!(s.matching_bracket(), None);
    }
}
