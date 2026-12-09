mod base;
mod default;
pub(crate) mod history;

pub use base::{
    Completer, CompletionOrigin, CompletionResult, CompletionStatus, Edit, Opening, Span,
    Suggestion, SuggestionData, Suggestions,
};
pub use default::DefaultCompleter;
