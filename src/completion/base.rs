use nu_ansi_term::Style;
use std::ops::Range;
use std::sync::Arc;

/// A span of source code, with positions in bytes
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Ord, PartialOrd, Hash)]
pub struct Span {
    /// The starting position of the span, in bytes
    pub start: usize,

    /// The ending position of the span, in bytes
    pub end: usize,
}

/// A shared, immutable list of completion suggestions.
///
/// Held behind an [`Arc`] so a completer that caches results can hand the same
/// list to reedline on every keystroke, without massive penalty
pub type Suggestions = Arc<[Suggestion]>;

impl Span {
    /// Creates a new `Span` from start and end inputs.
    /// The end parameter must be greater than or equal to the start parameter.
    ///
    /// # Panics
    /// If `end < start`
    pub fn new(start: usize, end: usize) -> Span {
        assert!(
            end >= start,
            "Can't create a Span whose end < start, start={start}, end={end}"
        );

        Span { start, end }
    }
}

/// Buffer text and cursor position the completion was computed against.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompletionOrigin {
    pub(crate) buffer: String,
    pub(crate) insertion_point: usize,
}

impl CompletionOrigin {
    /// Buffer/cursor for stale results.
    pub fn new(buffer: impl Into<String>, insertion_point: usize) -> Self {
        Self {
            buffer: buffer.into(),
            insertion_point,
        }
    }

    /// Whether `buffer` and `insertion_point` are still exactly what this was
    /// stamped for. Anything else means the line moved on and results computed
    /// against this origin no longer describe it.
    pub fn matches(&self, buffer: &str, insertion_point: usize) -> bool {
        // Cursor first: it rules out most drift without comparing the line.
        self.insertion_point == insertion_point && self.buffer == buffer
    }
}

/// A replacement of part of the line: what taking a [`Suggestion`] does to it, and what a
/// completer writes for the part that all of its suggestions share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    /// The bytes of the line that are replaced.
    pub span: Span,
    /// What replaces them.
    pub text: String,
}

impl Edit {
    /// Where a cursor that was at `position` is once the edit is made: where it was when it was
    /// before what is replaced, after the new text when it was inside, and as far from the end
    /// of the line as it was when it was after.
    pub fn carry(&self, position: usize) -> usize {
        if position < self.span.start {
            position
        } else {
            self.span.start + self.text.len() + position.saturating_sub(self.span.end)
        }
    }

    /// `line` with the edit made, or `None` when the span is not a part of it.
    pub fn on(&self, line: &str) -> Option<String> {
        let (before, after) = (line.get(..self.span.start)?, line.get(self.span.end..)?);
        Some([before, &self.text, after].concat())
    }
}

/// Outcome of a [`Completer::complete`] request.
#[derive(Debug, Clone)]
pub enum CompletionResult {
    /// Authoritative results.
    Fresh {
        /// The suggestions.
        suggestions: Suggestions,
        /// What all of the suggestions share, when the completer says so itself.
        partial: Option<Edit>,
    },
    /// Best-effort results while computation is in flight.
    Stale {
        /// The suggestions.
        suggestions: Suggestions,
        /// Buffer/cursor these were computed against.
        origin: CompletionOrigin,
        /// What all of the suggestions share, when the completer says so itself.
        partial: Option<Edit>,
    },
    /// No results yet; computation in progress.
    Pending,
}

impl CompletionResult {
    /// Wrap authoritative results with no partial.
    pub fn fresh(suggestions: impl Into<Suggestions>) -> Self {
        CompletionResult::Fresh {
            suggestions: suggestions.into(),
            partial: None,
        }
    }

    /// Stale result if there is something to show, else Pending.
    pub fn stale_or_pending(fallback: Suggestions, origin: CompletionOrigin) -> Self {
        if fallback.is_empty() {
            CompletionResult::Pending
        } else {
            CompletionResult::Stale {
                suggestions: fallback,
                origin,
                partial: None,
            }
        }
    }

    /// Attach a partial completion prefix.
    pub fn with_partial(mut self, partial: Option<Edit>) -> Self {
        match &mut self {
            Self::Fresh { partial: slot, .. } | Self::Stale { partial: slot, .. } => {
                *slot = partial;
            }
            Self::Pending => {}
        }
        self
    }

    /// Borrow the suggestions this result carries (empty for [`Pending`](Self::Pending)).
    pub fn suggestions(&self) -> &[Suggestion] {
        match self {
            CompletionResult::Fresh { suggestions, .. }
            | CompletionResult::Stale { suggestions, .. } => suggestions,
            CompletionResult::Pending => &[],
        }
    }

    /// The completer-supplied partial completion, if any.
    pub fn partial(&self) -> Option<&Edit> {
        match self {
            CompletionResult::Fresh { partial, .. } | CompletionResult::Stale { partial, .. } => {
                partial.as_ref()
            }
            CompletionResult::Pending => None,
        }
    }

    /// Move the shared suggestion list out without copying.
    pub fn into_shared(self) -> Option<Suggestions> {
        match self {
            CompletionResult::Fresh { suggestions, .. }
            | CompletionResult::Stale { suggestions, .. } => Some(suggestions),
            CompletionResult::Pending => None,
        }
    }

    /// Whether there is nothing to show yet because a computation is in flight.
    /// When `true`, callers should preserve any results already displayed.
    pub fn is_pending(&self) -> bool {
        matches!(self, CompletionResult::Pending)
    }

    /// Whether a later result may still supersede this one: either nothing has
    /// arrived yet, or what arrived was computed against a different line.
    pub fn is_provisional(&self) -> bool {
        !matches!(self, CompletionResult::Fresh { .. })
    }
}

/// Vitality of a completer's background work, grabbed by the engine once per
/// event-loop iteration. It tells the engine how to wait for input meanwhile
/// and when a finished result is ready to display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionStatus {
    /// No background completion is in flight.... the engine may block on input.
    Idle,
    /// A background completion is still running, and nothing says when it
    /// ends: the engine asks again every
    /// [poll interval](crate::Reedline::with_poll_interval).
    Pending,
    /// A background completion is still running, and the completer wakes the
    /// editor through a [`Wake`](crate::Wake) (see
    /// [`Reedline::wake`](crate::Reedline::wake)) when it has something to
    /// show: the engine sleeps until then.
    WillWake,
    /// The latest background completion just finished! Its results are now
    /// available and any active menu should be refreshed.
    Ready,
}

/// A trait that defines how to convert some text and a position to a list of potential completions in that position.
/// The text could be a part of the whole line, and the position is the index of the end of the text in the original line.
pub trait Completer {
    /// the action that will take the line and position and convert it to a vector of completions, which include the
    /// span to replace and the contents of that replacement
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult;

    /// same as [`Completer::complete`] but it will also return a vector of ranges
    /// of the strings the suggestions are based on
    fn complete_with_base_ranges(
        &mut self,
        line: &str,
        pos: usize,
    ) -> (CompletionResult, Vec<Range<usize>>) {
        let result = self.complete(line, pos);
        let mut ranges = vec![];
        for suggestion in result.suggestions() {
            ranges.push(suggestion.span.start..suggestion.span.end);
        }
        ranges.dedup();
        (result, ranges)
    }

    /// action that will return a partial section of available completions
    /// this command comes handy when trying to avoid to pull all the data at once
    /// from the completer
    #[deprecated(note = "no menu calls this anymore, override `paged_completions` instead")]
    fn partial_complete(
        &mut self,
        line: &str,
        pos: usize,
        start: usize,
        offset: usize,
    ) -> Suggestions {
        self.paged_completions(line, pos, start, offset).1
    }

    /// number of available completions
    #[deprecated(note = "no menu calls this anymore, override `paged_completions` instead")]
    fn total_completions(&mut self, line: &str, pos: usize) -> usize {
        self.paged_completions(line, pos, 0, 0).0
    }

    /// Total number of completions and a page of them, in one request.
    ///
    /// Paging menus need both numbers on every refresh. Asking for them
    /// separately runs a completer that only implements
    /// [`Completer::complete`] twice per refresh, which a host feels as a
    /// doubled menu `source` evaluation or external command. The default
    /// performs a single `complete` call and slices the requested page out
    /// of its suggestions; completers with a cheaper total can still
    /// override this.
    fn paged_completions(
        &mut self,
        line: &str,
        pos: usize,
        start: usize,
        count: usize,
    ) -> (usize, Suggestions) {
        let result = self.complete(line, pos);
        let suggestions = result.suggestions();
        let page = suggestions
            .iter()
            .skip(start)
            .take(count)
            .cloned()
            .collect();
        (suggestions.len(), page)
    }

    /// Poll the completer's background work.
    ///
    /// Called once per event-loop iteration by the engine. Synchronous
    /// completers use the default, which always reports
    /// [`CompletionStatus::Idle`].
    fn poll_completion(&mut self) -> CompletionStatus {
        CompletionStatus::Idle
    }
}

/// Host-supplied typed UI metadata attached to an individual [`Suggestion`].
///
/// Wraps `Arc<dyn Any + Send + Sync>` so [`Suggestion`] preserves per-item host
/// metadata across escaping and optimistic keystroke narrowing without adding
/// generic type parameters or restricting stored payloads to [`PartialEq`].
///
/// Metadata rides along with a suggestion and never tells two apart: the same offer computed
/// again is equal to the one before, though what is attached to it was made anew, and so is one
/// that has none.
#[derive(Clone, Default)]
pub struct SuggestionData(Option<Arc<dyn std::any::Any + Send + Sync>>);

impl SuggestionData {
    /// Wrap a typed metadata value in [`SuggestionData`].
    pub fn new<T: std::any::Any + Send + Sync>(value: T) -> Self {
        Self(Some(Arc::new(value)))
    }

    /// Downcast the stored metadata to `T`, if there is some and it has that type.
    pub fn downcast_ref<T: std::any::Any>(&self) -> Option<&T> {
        self.0.as_deref()?.downcast_ref::<T>()
    }
}

impl std::fmt::Debug for SuggestionData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "SuggestionData(..)"
        } else {
            "SuggestionData"
        })
    }
}

impl PartialEq for SuggestionData {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for SuggestionData {}

/// Text a taken [`Suggestion`] goes on with, which the cursor is left inside: the `{  }` of a
/// command that takes a closure.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Opening {
    /// The text, written after the value.
    pub text: String,
    /// Where the cursor is left, as a byte offset into `text`.
    pub cursor: usize,
}

/// Suggestion returned by the Completer
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// String replacement that will be introduced to the the buffer
    pub value: String,
    /// If given, overrides `value` as text displayed to user
    pub display_override: Option<String>,
    /// Optional description for the replacement
    pub description: Option<String>,
    /// Optional style for the replacement
    pub style: Option<Style>,
    /// Optional vector of strings in the suggestion. These can be used to
    /// represent examples coming from a suggestion
    pub extra: Option<Vec<String>>,
    /// Replacement span in the buffer
    pub span: Span,
    /// Whether to append a space after selecting this suggestion.
    /// This helps to avoid that a completer repeats the complete suggestion.
    pub append_whitespace: bool,
    /// What selecting this suggestion writes after `value`, in place of that space, and where
    /// it leaves the cursor.
    pub opening: Option<Opening>,
    /// Indices of the graphemes in the suggestion that matched the typed text.
    /// Useful if using fuzzy matching.
    pub match_indices: Option<Vec<usize>>,
    /// The section the suggestion belongs to, which a [`PanelMenu`](crate::PanelMenu) shows: a
    /// header with this text comes before the first suggestion of each run that names the same
    /// section. Other menus ignore it.
    pub group: Option<String>,
    /// Dim columns a [`PanelMenu`](crate::PanelMenu) shows right of the value (a type, a field,
    /// a mark), each aligned with the same column of the other rows. Other menus ignore them.
    pub details: Vec<String>,
    /// Why the suggestion cannot be accepted. A [`PanelMenu`](crate::PanelMenu) draws a
    /// suggestion with a reason dim with the reason beside it, skips it when the selection
    /// moves, and refuses it on `<Enter>`. Other menus ignore it.
    pub disabled: Option<String>,
    /// Optional host-supplied typed metadata for custom menu rendering and previews.
    pub data: SuggestionData,
}

impl Suggestion {
    /// Get value to display to user for this suggestion
    pub fn display_value(&self) -> &str {
        self.display_override.as_ref().unwrap_or(&self.value)
    }

    /// Attach typed metadata to this suggestion.
    #[must_use]
    pub fn with_data<T: std::any::Any + Send + Sync>(mut self, data: T) -> Self {
        self.data = SuggestionData::new(data);
        self
    }

    /// Borrow typed metadata attached to this suggestion, if it has type `T`.
    pub fn data_ref<T: std::any::Any>(&self) -> Option<&T> {
        self.data.downcast_ref::<T>()
    }
}
