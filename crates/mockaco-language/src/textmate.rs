//! Highlighting with TextMate grammars (`.tmLanguage.json`) that the host
//! brings.
//!
//! A TextMate grammar reads a text line by line from the top, each line
//! starting in the state the one above ended in. The provider keeps that state
//! per line. An edit makes it redo only the lines from the change down to the
//! first one whose state comes out as before. The first request far down a
//! long file has to read every line above it, so providers run off the UI
//! thread.

use crate::generic::indent_folds;
use crate::{
    clamp_range, ChangeMap, DocumentSnapshot, FoldRange, FoldingProvider, HighlightResult,
    LanguageError, SyntaxHighlightProvider, SyntaxToken,
};
use irosashi::{Highlighter, HighlighterBuilder, Session, StateStack, TokenizeOptions};
use std::collections::HashMap;
use std::fmt;
use std::ops::Range;
use std::sync::Mutex;

/// Longer lines are left plain: some patterns take very long on them.
const MAX_LINE_BYTES: usize = 20_000;

/// The grammars a host has loaded. A grammar can include another by its scope
/// name, so load related grammars into one set.
pub struct TextMateGrammars {
    highlighter: Highlighter,
}

impl TextMateGrammars {
    pub fn new() -> Result<Self, LanguageError> {
        HighlighterBuilder::without_bundled_assets()
            .build()
            .map(|highlighter| Self { highlighter })
            .map_err(provider_error)
    }

    /// Loads the grammar in `json` as `name`, replacing one of that name. An
    /// error leaves the set as it was; the host reports it.
    pub fn add(&self, name: &str, json: &str) -> Result<(), LanguageError> {
        self.highlighter
            .load_language(&name.to_ascii_lowercase(), json.as_bytes().to_vec())
            .map_err(provider_error)
    }

    /// A provider for one document in the language of the grammar `name`.
    pub fn provider(&self, name: &str) -> Result<TextMateProvider, LanguageError> {
        let session = self.highlighter.session(name).map_err(provider_error)?;
        Ok(TextMateProvider {
            lines: Mutex::new(Lines {
                session,
                version: None,
                states: Vec::new(),
                valid: 0,
                dirty_until: 0,
                kinds: HashMap::new(),
                tokenized: 0,
            }),
        })
    }
}

impl fmt::Debug for TextMateGrammars {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TextMateGrammars")
            .finish_non_exhaustive()
    }
}

fn provider_error(error: irosashi::Error) -> LanguageError {
    LanguageError::Provider(error.to_string())
}

/// [`SyntaxHighlightProvider`] for one document.
pub struct TextMateProvider {
    lines: Mutex<Lines>,
}

impl fmt::Debug for TextMateProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TextMateProvider")
            .finish_non_exhaustive()
    }
}

struct Lines {
    session: Session,
    /// The document version the states belong to.
    version: Option<u64>,
    /// The state at the end of each line read so far.
    states: Vec<StateStack>,
    /// How many of `states`, from the top, are correct. The rest are from
    /// before an edit.
    valid: usize,
    /// The first line whose old state can show that the lines below it are
    /// still correct.
    dirty_until: usize,
    /// The token kind of each scope stack seen.
    kinds: HashMap<irosashi::ScopeListId, Option<&'static str>>,
    /// Lines tokenized since the provider was made.
    tokenized: usize,
}

impl Lines {
    fn reset(&mut self, version: u64) {
        self.version = Some(version);
        self.states.clear();
        self.valid = 0;
        self.dirty_until = 0;
    }

    /// Tokenizes line `index`, which is at most `valid`, and records its
    /// state. Appends its tokens to `tokens`, shifted by `offset`.
    fn line(&mut self, index: usize, text: &str, tokens: Option<(&mut Vec<SyntaxToken>, usize)>) {
        let before = match index.checked_sub(1) {
            Some(above) => self.states[above].clone(),
            None => self.session.initial_state(),
        };
        let options = TokenizeOptions {
            max_line_length: Some(MAX_LINE_BYTES),
        };
        let result = self
            .session
            .tokenize_line(text, &before, index == 0, options);
        self.tokenized += 1;
        if let Some((tokens, offset)) = tokens {
            for token in &result.tokens {
                let scopes = token.scopes;
                let session = &self.session;
                let kind = *self
                    .kinds
                    .entry(scopes)
                    .or_insert_with(|| token_kind(&session.scope_names(scopes)));
                let Some(kind) = kind else { continue };
                let range = offset + token.start..offset + token.end;
                match tokens.last_mut() {
                    Some(last) if last.range.end == range.start && last.kind.as_str() == kind => {
                        last.range.end = range.end;
                    }
                    _ => tokens.push(SyntaxToken::new(range, kind)),
                }
            }
        }
        if index < self.valid {
            return;
        }
        // Most lines end as the one above did: share that state.
        let state = if result.state == before {
            before
        } else {
            result.state
        };
        if index >= self.states.len() {
            self.states.push(state);
            self.valid = index + 1;
        } else if index >= self.dirty_until && self.states[index] == state {
            self.valid = self.states.len();
        } else {
            self.states[index] = state;
            self.valid = index + 1;
        }
    }
}

impl SyntaxHighlightProvider for TextMateProvider {
    fn highlight(
        &self,
        snapshot: &DocumentSnapshot,
        range: Range<usize>,
    ) -> Result<HighlightResult, LanguageError> {
        let text = snapshot.text();
        let range = clamp_range(text, range);
        let map = snapshot.position_map();
        let first = map.byte_to_line(range.start).unwrap_or(0);
        let last = map.byte_to_line(range.end).unwrap_or(first);
        let mut lines = self
            .lines
            .lock()
            .map_err(|_| LanguageError::Provider("tokenizer lock poisoned".into()))?;
        if lines.version != Some(snapshot.version()) {
            lines.reset(snapshot.version());
        }
        while lines.valid < first {
            let index = lines.valid;
            let line = text.line(index).unwrap_or_default();
            lines.line(index, &line, None);
        }
        let mut tokens = Vec::new();
        for index in first..=last {
            let line = text.line(index).unwrap_or_default();
            let offset = map.line_start(index).unwrap_or(text.len());
            lines.line(index, &line, Some((&mut tokens, offset)));
        }
        let start = map.line_start(first).unwrap_or(0);
        let end = map.line_end(last).unwrap_or(text.len());
        Ok(HighlightResult {
            version: snapshot.version(),
            range: start..end,
            tokens,
        })
    }

    fn edit(&self, before: &DocumentSnapshot, after: &DocumentSnapshot, changes: &ChangeMap) {
        let Ok(mut lines) = self.lines.lock() else {
            return;
        };
        let start = changes.edits().iter().map(|edit| edit.range.start).min();
        let end = changes.edits().iter().map(|edit| edit.range.end).max();
        let (Some(start), Some(end)) = (start, end) else {
            lines.version = Some(after.version());
            return;
        };
        if lines.version != Some(before.version()) {
            // An edit was missed: the next request starts over.
            lines.version = None;
            return;
        }
        lines.version = Some(after.version());
        // Text outside `start..end` is unchanged, so the end moves by the
        // difference in length.
        let new_end = (end + after.len_bytes()).saturating_sub(before.len_bytes());
        let line_of = |snapshot: &DocumentSnapshot, byte: usize| {
            snapshot.position_map().byte_to_line(byte).unwrap_or(0)
        };
        let first = line_of(before, start);
        let old_after = line_of(before, end) + 1;
        let new_after = line_of(after, new_end) + 1;
        let read = lines.states.len();
        if first >= read {
            return;
        }
        if old_after >= read {
            lines.states.truncate(first);
            lines.valid = lines.valid.min(first);
            lines.dirty_until = 0;
            return;
        }
        // Where an earlier edit has not been worked through yet, the old
        // states are only consistent below it.
        let pending = if lines.valid < read {
            lines.dirty_until.max(lines.valid)
        } else {
            0
        };
        let pending = (pending + new_after).saturating_sub(old_after);
        let filler = lines.session.initial_state();
        let replaced = std::iter::repeat_n(filler, new_after - first);
        lines.states.splice(first..old_after, replaced);
        lines.valid = lines.valid.min(first);
        lines.dirty_until = pending.max(new_after);
    }
}

/// Folds blocks of deeper indentation, as VS Code does when a language brings
/// no folding of its own.
#[derive(Debug, Default)]
pub struct IndentFoldingProvider {
    cache: Mutex<Option<(u64, Range<usize>, Vec<FoldRange>)>>,
}

/// Documents up to this size are folded whole.
const FULL_FOLD_BYTES: usize = 2 * 1024 * 1024;
/// Larger ones are folded in a window of this many lines around the request.
const FOLD_WINDOW_LINES: usize = 2000;

impl FoldingProvider for IndentFoldingProvider {
    fn fold_ranges(
        &self,
        snapshot: &DocumentSnapshot,
        range: Range<usize>,
    ) -> Result<Vec<FoldRange>, LanguageError> {
        let text = snapshot.text();
        let range = clamp_range(text, range);
        let map = snapshot.position_map();
        let first = map.byte_to_line(range.start).unwrap_or(0);
        let last = map.byte_to_line(range.end).unwrap_or(first);
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| LanguageError::Provider("fold cache lock poisoned".into()))?;
        let cached = cache.as_ref().is_some_and(|(version, lines, _)| {
            *version == snapshot.version() && lines.start <= first && lines.end > last
        });
        if !cached {
            let lines = if text.len() <= FULL_FOLD_BYTES {
                0..map.line_count()
            } else {
                first.saturating_sub(FOLD_WINDOW_LINES)
                    ..(last + FOLD_WINDOW_LINES).min(map.line_count())
            };
            let start = map.line_start(lines.start).unwrap_or(0);
            let end = map
                .line_end(lines.end.saturating_sub(1))
                .unwrap_or(text.len());
            let folds = indent_folds(&text.slice(start..end), lines.start, false);
            *cache = Some((snapshot.version(), lines, folds));
        }
        Ok(cache
            .iter()
            .flat_map(|(_, _, folds)| folds)
            .filter(|fold| fold.start_line <= last && fold.end_line > first)
            .cloned()
            .collect())
    }
}

/// The token kind for a scope stack, outermost first: that of the innermost
/// scope [`SCOPE_KINDS`] knows.
fn token_kind(scopes: &[&str]) -> Option<&'static str> {
    scopes.iter().rev().find_map(|scope| {
        SCOPE_KINDS
            .iter()
            .find(|(prefix, _)| {
                scope
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
            })
            .map(|(_, kind)| *kind)
    })
}

/// TextMate scope prefixes and the token kinds themes style. The first match
/// wins, so a longer prefix comes before a shorter one.
const SCOPE_KINDS: &[(&str, &str)] = &[
    ("comment.block.documentation", "comment.documentation"),
    ("comment.line.documentation", "comment.documentation"),
    ("comment", "comment"),
    ("constant.character.escape", "escape"),
    ("constant.character", "character"),
    ("constant.numeric", "number"),
    ("constant.language", "constant.builtin"),
    ("constant", "constant"),
    ("string", "string"),
    ("support.type.property-name", "property"),
    ("punctuation.support.type.property-name", "property"),
    ("meta.property-name", "property"),
    ("meta.object-literal.key", "property"),
    ("variable.other.property", "property"),
    ("variable.other.object.property", "property"),
    ("variable.parameter", "variable.parameter"),
    ("variable.language", "variable.builtin"),
    ("variable", "variable"),
    ("keyword.operator", "keyword.operator"),
    ("keyword", "keyword"),
    ("storage", "keyword"),
    ("entity.name.function.macro", "function.macro"),
    ("support.macro", "function.macro"),
    ("entity.name.function", "function"),
    ("support.function", "function"),
    ("entity.name.tag", "tag"),
    ("entity.name.section", "title"),
    ("entity.name.type", "type"),
    ("entity.name.class", "type"),
    ("entity.name.namespace", "type"),
    ("entity.other.inherited-class", "type"),
    ("entity.other.attribute-name", "attribute"),
    ("support.type", "type"),
    ("support.class", "type"),
    ("markup.heading", "title"),
    ("markup.bold", "emphasis.strong"),
    ("markup.italic", "emphasis"),
    ("markup.underline.link", "link_uri"),
    ("markup.inline.raw", "string"),
    ("punctuation.definition.list", "punctuation.list_marker"),
    ("punctuation.separator", "punctuation.delimiter"),
    ("punctuation.terminator", "punctuation.delimiter"),
    ("punctuation.section", "punctuation.bracket"),
    ("punctuation.definition.array", "punctuation.bracket"),
    ("punctuation.definition.dictionary", "punctuation.bracket"),
    ("meta.brace", "punctuation.bracket"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use mockaco_core::{Document, Transaction};

    const GRAMMAR: &str = r#"{
        "scopeName": "source.demo",
        "patterns": [
            { "name": "comment.block.demo", "begin": "/\\*", "end": "\\*/" },
            { "name": "string.quoted.demo", "match": "\"[^\"]*\"" },
            { "name": "constant.numeric.demo", "match": "\\b\\d+\\b" }
        ]
    }"#;

    fn provider() -> TextMateProvider {
        let grammars = TextMateGrammars::new().unwrap();
        grammars.add("demo", GRAMMAR).unwrap();
        grammars.provider("demo").unwrap()
    }

    fn kinds(provider: &TextMateProvider, document: &Document) -> Vec<(String, String)> {
        let snapshot = document.snapshot();
        let source = snapshot.text().slice(0..snapshot.len_bytes()).into_owned();
        provider
            .highlight(&snapshot, 0..source.len())
            .unwrap()
            .tokens
            .into_iter()
            .map(|t| (source[t.range].to_owned(), t.kind.as_str().to_owned()))
            .collect()
    }

    fn edit(provider: &TextMateProvider, document: &mut Document, transaction: Transaction) {
        let before = document.snapshot();
        let applied = document.apply(&transaction).unwrap();
        provider.edit(&before, &document.snapshot(), &applied.change_map);
    }

    fn tokenized(provider: &TextMateProvider) -> usize {
        provider.lines.lock().unwrap().tokenized
    }

    #[test]
    fn scopes_become_token_kinds_and_state_crosses_lines() {
        let document = Document::new("1 \"é\" /*\n2\n*/ 3");
        assert_eq!(
            kinds(&provider(), &document),
            [
                ("1", "number"),
                ("\"é\"", "string"),
                ("/*", "comment"),
                ("2", "comment"),
                ("*/", "comment"),
                ("3", "number"),
            ]
            .map(|(text, kind)| (text.to_owned(), kind.to_owned()))
        );
    }

    #[test]
    fn edits_give_what_a_fresh_read_gives_and_stop_once_the_state_matches() {
        let mut document = Document::new(&*"a 1\n".repeat(200));
        let kept = provider();
        kinds(&kept, &document);
        let line = |document: &Document, line| {
            document.snapshot().position_map().line_start(line).unwrap()
        };
        // Ask only for line 150, so nothing but the states is brought up to
        // date.
        let ask = |provider: &TextMateProvider, document: &Document| {
            let at = line(document, 150);
            provider
                .highlight(&document.snapshot(), at..at + 1)
                .unwrap()
        };

        let before = tokenized(&kept);
        let at = line(&document, 10);
        edit(
            &kept,
            &mut document,
            Transaction::new().insert(at, "7\n8\n"),
        );
        ask(&kept, &document);
        assert!(
            tokenized(&kept) - before <= 6,
            "{}",
            tokenized(&kept) - before
        );

        // Opening a comment changes every state below, closing it changes
        // them back; each in turn, and then two edits before one request.
        let at = line(&document, 20);
        edit(&kept, &mut document, Transaction::new().insert(at, "/*"));
        assert_eq!(kinds(&kept, &document), kinds(&provider(), &document));
        let at = line(&document, 60);
        edit(&kept, &mut document, Transaction::new().insert(at, "*/"));
        ask(&kept, &document);
        let at = line(&document, 5);
        edit(&kept, &mut document, Transaction::new().insert(at, "9 "));
        assert_eq!(kinds(&kept, &document), kinds(&provider(), &document));
        let at = line(&document, 20);
        edit(&kept, &mut document, Transaction::new().delete(at..at + 2));
        let at = line(&document, 3);
        edit(&kept, &mut document, Transaction::new().delete(at..at + 4));
        assert_eq!(kinds(&kept, &document), kinds(&provider(), &document));
    }

    #[test]
    fn a_broken_grammar_is_an_error_and_a_long_line_stays_plain() {
        let grammars = TextMateGrammars::new().unwrap();
        assert!(grammars.add("demo", "{ not json").is_err());
        assert!(grammars.provider("demo").is_err());
        let long = format!("{}\n1", "1 ".repeat(MAX_LINE_BYTES));
        let tokens = kinds(&provider(), &Document::new(&*long));
        assert_eq!(tokens, [("1".to_owned(), "number".to_owned())]);
    }
}
