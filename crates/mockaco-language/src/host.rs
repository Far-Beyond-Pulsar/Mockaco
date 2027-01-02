//! Languages that the host describes: the editor names none of them.

use crate::{
    FoldingProvider, IndentFoldingProvider, LanguageConfig, SyntaxHighlightProvider,
    TextMateGrammars,
};
use std::fmt;
use std::sync::Arc;

/// What analyses one open document. Made anew for each, because providers
/// keep state about the text they have seen.
#[derive(Clone)]
pub struct LanguageProviders {
    pub highlighter: Arc<dyn SyntaxHighlightProvider>,
    pub folder: Option<Arc<dyn FoldingProvider>>,
}

type Open = dyn Fn() -> Option<LanguageProviders> + Send + Sync;

/// One language of the host: its settings and its providers.
pub struct HostLanguage {
    /// The id, and the comment markers and brackets, which a grammar does not
    /// contain.
    pub config: LanguageConfig,
    open: Box<Open>,
}

impl HostLanguage {
    /// `open` returns `None` when the document is to be shown as plain text.
    pub fn new(
        config: LanguageConfig,
        open: impl Fn() -> Option<LanguageProviders> + Send + Sync + 'static,
    ) -> Self {
        Self {
            config,
            open: Box::new(open),
        }
    }

    /// A language coloured by the grammar `grammar` of `grammars`, folding by
    /// indentation.
    pub fn textmate(
        config: LanguageConfig,
        grammars: Arc<TextMateGrammars>,
        grammar: impl Into<String>,
    ) -> Self {
        let grammar = grammar.into();
        Self::new(config, move || {
            Some(LanguageProviders {
                highlighter: Arc::new(grammars.provider(&grammar).ok()?),
                folder: Some(Arc::new(IndentFoldingProvider::default())),
            })
        })
    }

    pub fn providers(&self) -> Option<LanguageProviders> {
        (self.open)()
    }
}

impl fmt::Debug for HostLanguage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HostLanguage")
            .field("id", &self.config.id)
            .finish_non_exhaustive()
    }
}
