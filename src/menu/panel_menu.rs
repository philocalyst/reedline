//! Framed completion panel anchored under the word being completed, with group
//! headers, detail columns, disabled rows, `!N` selectors, and a preview pane.

use std::{borrow::Cow, ops::Range};

use nu_ansi_term::{ansi::RESET, Color, Style};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{
    menu_functions::{
        available_lines, get_match_indices, shown_indices, style_suggestion, truncate_with_ansi,
        CommonPrefix, CompletionSession,
    },
    Menu, MenuBuilder, MenuEvent, MenuPlacement, MenuSettings, PreviewScroll,
};
use crate::{
    core_editor::Editor,
    painting::{escape_control, plain_menu_text, sgr_len, Painter},
    Completer, Suggestion,
};

const DEFAULT_MAX_ROWS: u16 = 12;
const BORDER_ROWS: u16 = 2;
const MIN_FRAMED_WIDTH: u16 = 10;
const MIN_LIST_INNER: usize = 8;
const MIN_PREVIEW_BESIDE: usize = 20;
/// The columns a preview is given before the descriptions of a list are.
const FAIR_PREVIEW: usize = 44;
const MIN_STACKED_ROWS: u16 = 6;
const MIN_DESCRIPTION: usize = 4;
const MAX_DETAIL_COL_WIDTH: usize = 24;
const SCROLLOFF: usize = 2;
const LOADING_TEXT: &str = "⟳ loading…";

/// Framed preview content shown beside (or below) the [`PanelMenu`] list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PanelPreview {
    /// Body lines of the preview. They may carry SGR styling, which is dropped
    /// where the menu is drawn without color.
    pub lines: Vec<String>,
    /// Optional title rendered in the preview frame's top border.
    pub title: Option<String>,
    /// Optional summary or footer rendered in the preview frame's bottom border.
    pub footer: Option<String>,
    /// The most rows of the body shown at once, where it should take fewer than there is room
    /// for. The others are scrolled to, as those are that there is no room for.
    pub max_rows: Option<usize>,
}

impl PanelPreview {
    /// Create a preview from body lines.
    pub fn new(lines: Vec<String>) -> Self {
        Self {
            lines,
            ..Self::default()
        }
    }

    /// Attach a title to the top border of the preview frame.
    #[must_use]
    pub fn with_title(self, title: impl Into<String>) -> Self {
        Self {
            title: Some(title.into()),
            ..self
        }
    }

    /// Attach a footer label to the bottom border of the preview frame.
    #[must_use]
    pub fn with_footer(self, footer: impl Into<String>) -> Self {
        Self {
            footer: Some(footer.into()),
            ..self
        }
    }

    /// Show at most `rows` rows of the body at once.
    #[must_use]
    pub fn with_max_rows(self, rows: usize) -> Self {
        Self {
            max_rows: Some(rows),
            ..self
        }
    }

    /// The rows of the body shown at once, at least one, where there is room for `room`.
    fn rows_in(&self, room: usize) -> usize {
        let wanted = self.max_rows.unwrap_or(usize::MAX).min(self.lines.len());
        wanted.min(room).max(1)
    }

    /// Whether the preview contains no lines to display.
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

impl From<Vec<String>> for PanelPreview {
    fn from(lines: Vec<String>) -> Self {
        Self::new(lines)
    }
}

/// A logical row rendered inside the [`PanelMenu`] list frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelRow {
    /// Non-selectable dim section header, shown where [`Suggestion::group`] changes.
    GroupHeader(String),
    /// A completion suggestion row at `index` in [`Menu::get_values`].
    Item {
        /// Index into [`Menu::get_values`].
        index: usize,
        /// Whether accepting this suggestion is blocked ([`Suggestion::disabled`]).
        disabled: bool,
    },
    /// Quiet placeholder row shown while an initial completion request is pending.
    Loading,
}

/// What a host adds to the suggestions a [`PanelMenu`] shows: a title for the list and a
/// preview of the selected one. What the panel shows of each suggestion beside its value,
/// its section, detail columns and disabled reason, the suggestion carries itself
/// ([`Suggestion::group`], [`Suggestion::details`], [`Suggestion::disabled`]).
pub trait PanelDelegate: Send {
    /// A title for the top border of the list, about the list as a whole.
    fn title(&self, _suggestions: &[Suggestion]) -> Option<String> {
        None
    }

    /// A preview of the selected suggestion, at most `cols` columns wide, for the pane beside
    /// or below the list, which shows at most `rows` lines of it at once and is scrolled to the
    /// others. Asked when the
    /// selection moves, and again when the list or the room for the pane
    /// changes; it is kept in between.
    fn preview(
        &mut self,
        _suggestion: &Suggestion,
        _cols: u16,
        _rows: u16,
    ) -> Option<PanelPreview> {
        None
    }
}

#[derive(Default)]
struct Block {
    body: Vec<String>,
    inner: usize,
    title: String,
    label: String,
}

/// What a row of the frame is of a framed block beside it.
#[derive(Clone, Copy)]
enum Edge {
    /// Its top border, which carries its title.
    Top,
    /// A row of its body.
    Body,
    /// Its bottom border, which carries its label.
    Bottom,
    /// Past its bottom: the block is shorter than the one beside it.
    Past,
}

#[derive(Clone, Copy, Default)]
enum PreviewLayout {
    #[default]
    None,
    Beside {
        inner: usize,
        rows: usize,
    },
    Stacked {
        inner: usize,
        rows: usize,
    },
}

#[derive(Clone, Default)]
struct Layout {
    framed: bool,
    left: usize,
    list_inner: usize,
    value_cols: usize,
    detail_widths: Vec<usize>,
    digits: usize,
    /// Where `visible` starts among the rows of the list.
    first_row: usize,
    visible: Vec<PanelRow>,
    hidden: usize,
    preview: PreviewLayout,
    /// The columns of text a preview has here, or none where it is not shown.
    preview_cols: usize,
}

impl Layout {
    fn list_width(&self) -> usize {
        self.list_inner + if self.framed { 2 } else { 0 }
    }

    fn total_width(&self) -> usize {
        match self.preview {
            PreviewLayout::Beside { inner, .. } => self.list_width() + 1 + inner,
            _ => self.list_width(),
        }
    }

    fn total_rows(&self) -> u16 {
        let h = self.visible.len().max(1) + if self.framed { 2 } else { 0 };
        coord(match self.preview {
            PreviewLayout::Beside { rows, .. } => h.max(rows + 2),
            PreviewLayout::Stacked { rows, .. } => h + rows + 2,
            PreviewLayout::None => h,
        })
    }
}

/// What changes while the menu is open.
#[derive(Default)]
struct State {
    active: bool,
    session: CompletionSession,
    /// The delegate's title for the list.
    title: Option<String>,
    selected: usize,
    row_offset: usize,
    pointed: bool,
    cursor_column: u16,
    /// The delegate's preview of the selected suggestion. Asked again only when the selection,
    /// the list or the room for it changes.
    preview: Option<Previewed>,
    reload: Option<bool>,
    nav_event: Option<MenuEvent>,
}

/// What the delegate previewed, and what it was asked for.
struct Previewed {
    asked: PreviewAsked,
    preview: Option<PanelPreview>,
    /// The first line of the body shown, as far as it was scrolled.
    top: usize,
}

/// The suggestion a preview is of, by its index, and the room it was asked to fit.
#[derive(Clone, Copy, PartialEq, Eq)]
struct PreviewAsked {
    index: usize,
    cols: u16,
    rows: u16,
}

/// Framed completion menu anchored under the word being completed, with the
/// group headers, detail columns and disabled rows its suggestions carry, a
/// [`PanelDelegate`] title and preview pane, `!N` row selectors, mouse click
/// support, and provisional loading indicators.
pub struct PanelMenu {
    settings: MenuSettings,
    state: State,
    available_rows: u16,
    max_rows: u16,
    width: u16,
    numbered: bool,
    inline_descriptions: bool,
    delegate: Option<Box<dyn PanelDelegate>>,
}

impl Default for PanelMenu {
    fn default() -> Self {
        let color = super::MenuTextStyle {
            text_style: Style::default(),
            description_style: Style::new().fg(Color::DarkGray),
            ..super::MenuTextStyle::default()
        };
        Self {
            settings: MenuSettings::default()
                .with_name("panel_menu")
                .with_color(color),
            state: State {
                session: CompletionSession::default()
                    .with_row_selectors()
                    .narrowing_while_pending(),
                ..State::default()
            },
            available_rows: DEFAULT_MAX_ROWS,
            max_rows: DEFAULT_MAX_ROWS,
            width: 80,
            numbered: false,
            inline_descriptions: true,
            delegate: None,
        }
    }
}

impl MenuBuilder for PanelMenu {
    fn settings_mut(&mut self) -> &mut MenuSettings {
        &mut self.settings
    }
}

impl PanelMenu {
    /// Maximum rows the panel list takes (borders included).
    #[must_use]
    pub fn with_max_rows(self, rows: u16) -> Self {
        let max_rows = rows.max(1);
        Self {
            max_rows,
            available_rows: self.available_rows.min(max_rows).max(1),
            ..self
        }
    }

    /// Show each suggestion's zero-based index before its value.
    #[must_use]
    pub fn with_numbers(self, numbered: bool) -> Self {
        Self { numbered, ..self }
    }

    /// Attach a [`PanelDelegate`] for the list's title and previews.
    #[must_use]
    pub fn with_delegate(self, delegate: Box<dyn PanelDelegate>) -> Self {
        Self {
            delegate: Some(delegate),
            ..self
        }
    }

    /// Display `Suggestion::description` inline when no detail columns exist (default `true`).
    #[must_use]
    pub fn with_inline_descriptions(self, enabled: bool) -> Self {
        Self {
            inline_descriptions: enabled,
            ..self
        }
    }

    /// Logical rows of the panel list in display order.
    pub fn rows_model(&self) -> Vec<PanelRow> {
        let values = self.get_values();
        if values.is_empty() {
            return if self.is_loading_empty() {
                vec![PanelRow::Loading]
            } else {
                Vec::new()
            };
        }
        let mut out = Vec::with_capacity(values.len() + 4);
        let mut last_group = None;
        for (index, suggestion) in values.iter().enumerate() {
            let group = suggestion.group.as_deref().filter(|g| !g.is_empty());
            if let Some(g) = group.filter(|&g| last_group != Some(g)) {
                out.push(PanelRow::GroupHeader(g.to_owned()));
            }
            last_group = group;
            out.push(PanelRow::Item {
                index,
                disabled: suggestion.disabled.is_some(),
            });
        }
        out
    }

    fn is_loading_empty(&self) -> bool {
        self.get_values().is_empty() && self.state.session.provisional()
    }

    /// Why the suggestion at `index` cannot be accepted, if it cannot.
    fn disabled_reason(&self, index: usize) -> Option<&str> {
        self.get_values().get(index)?.disabled.as_deref()
    }

    /// Asks the delegate for the title of the suggestions the session holds now.
    fn title_values(&mut self) {
        let values = self.state.session.suggestions();
        self.state.title = self
            .delegate
            .as_deref()
            .and_then(|delegate| delegate.title(values))
            .filter(|_| !values.is_empty());
        // A preview is of the suggestion at an index of the list it was asked about.
        self.state.preview = None;
    }

    /// The delegate's preview of the selected suggestion, when it gave one.
    fn preview(&self) -> Option<&PanelPreview> {
        if !self.settings.selection_shown {
            return None;
        }
        self.state.preview.as_ref()?.preview.as_ref()
    }

    /// The first line of the preview shown where `rows` of them are, and the last it could be.
    fn preview_top(&self, rows: usize) -> (usize, usize) {
        (self.state.preview.as_ref()).map_or((0, 0), |previewed| {
            let lines = previewed.preview.as_ref().map_or(0, |p| p.lines.len());
            let last = lines.saturating_sub(rows);
            (previewed.top.min(last), last)
        })
    }

    fn first_enabled_index(&self) -> Option<usize> {
        (0..self.get_values().len()).find(|&index| self.disabled_reason(index).is_none())
    }

    fn has_explicit_selector_row(&self) -> bool {
        self.state.session.selected_row().is_some()
    }

    fn nearest_enabled_index(&self, target: usize, prefer_forward: bool) -> usize {
        let len = self.get_values().len();
        if len == 0 {
            return 0;
        }
        let target = target.min(len - 1);
        let enabled = |&index: &usize| self.disabled_reason(index).is_none();
        if enabled(&target) {
            return target;
        }
        let forward = || (target + 1..len).find(enabled);
        let backward = || (0..target).rev().find(enabled);
        let found = if prefer_forward {
            forward().or_else(backward)
        } else {
            backward().or_else(forward)
        };
        found.unwrap_or(target)
    }

    fn body_budget(&self, width: u16, avail: u16) -> (bool, usize) {
        let cap = avail.min(self.max_rows).max(1);
        let framed = cap >= 3 && width >= MIN_FRAMED_WIDTH;
        let body = if framed {
            cap.saturating_sub(BORDER_ROWS).max(1)
        } else {
            cap
        };
        (framed, usize::from(body))
    }

    fn select(&mut self, index: usize, pointed: bool) {
        if index < self.get_values().len() {
            self.state.selected = index;
            self.state.pointed = pointed;
            self.sync_state();
        }
    }

    /// Advance selection forward (`steps > 0`) or backward (`steps < 0`),
    /// skipping disabled items whenever at least one enabled item exists and
    /// wrapping cleanly without infinite-looping when every item is disabled.
    fn step(&mut self, steps: isize) {
        let len = self.get_values().len();
        if len == 0 || steps == 0 {
            return;
        }
        let len_i = isize::try_from(len).unwrap_or(isize::MAX);
        let dir = if steps > 0 { 1 } else { -1 };
        let start = isize::try_from(self.state.selected).unwrap_or(0);
        let mut cursor = start;
        let mut chosen = None;
        for _ in 0..len {
            cursor = (cursor + dir).rem_euclid(len_i);
            let idx = usize::try_from(cursor).unwrap_or(0);
            if self.disabled_reason(idx).is_none() {
                chosen = Some(idx);
                break;
            }
        }
        let next =
            chosen.unwrap_or_else(|| usize::try_from((start + dir).rem_euclid(len_i)).unwrap_or(0));
        self.select(next, false);
    }

    fn page(&mut self, down: bool) {
        let len = self.get_values().len();
        if len > 0 {
            let (_, body) = self.body_budget(self.width, self.available_rows);
            let target = if down {
                self.state.selected.saturating_add(body).min(len - 1)
            } else {
                self.state.selected.saturating_sub(body)
            };
            let next = self.nearest_enabled_index(target, down);
            self.select(next, false);
        }
    }

    fn apply_nav(&mut self, event: MenuEvent) {
        if self.get_values().is_empty() {
            return;
        }
        match event {
            MenuEvent::NextElement | MenuEvent::MoveDown | MenuEvent::MoveRight => self.step(1),
            MenuEvent::PreviousElement | MenuEvent::MoveUp | MenuEvent::MoveLeft => self.step(-1),
            MenuEvent::NextPage => self.page(true),
            MenuEvent::PreviousPage => self.page(false),
            MenuEvent::Activate(_) | MenuEvent::Edit(_) | MenuEvent::Deactivate => {}
        }
    }

    #[cfg(test)]
    fn apply_event(
        &mut self,
        event: MenuEvent,
        editor: &mut Editor,
        completer: &mut dyn Completer,
    ) {
        match event {
            MenuEvent::Activate(updated) | MenuEvent::Edit(updated) => {
                self.reload(updated, editor, completer);
            }
            MenuEvent::Deactivate => {}
            other => self.apply_nav(other),
        }
    }

    /// The window of at most `budget` rows, starting at `from` where that keeps the selected row
    /// in it, with some rows around it unless the row was pointed at.
    fn window_range(&self, all_rows: &[PanelRow], budget: usize, from: usize) -> Range<usize> {
        let len = all_rows.len();
        let count = budget.min(len);
        let last = len - count;
        let mut first = from.min(last);
        if let Some(sel) = all_rows.iter().position(
            |r| matches!(r, PanelRow::Item { index, .. } if *index == self.state.selected),
        ) {
            let base_margin = if self.state.pointed { 0 } else { SCROLLOFF };
            let margin = base_margin.min(count.saturating_sub(1) / 2);
            first = first
                .min(sel.saturating_sub(margin))
                .max((sel + margin + 1).saturating_sub(count))
                .min(last);
        }
        first..first + count
    }

    fn sync_state(&mut self) {
        let len = self.get_values().len();
        if self.state.selected >= len {
            self.state.selected = self.first_enabled_index().unwrap_or(0);
            self.state.pointed = false;
        } else if !self.state.pointed
            && !self.has_explicit_selector_row()
            && self.disabled_reason(self.state.selected).is_some()
        {
            self.state.selected = self.first_enabled_index().unwrap_or(self.state.selected);
        }
        // With preselection off, opening a menu must not request a preview
        // for an entry the user hasn't chosen.
        if !self.settings.selection_shown {
            self.state.preview = None;
            self.state.row_offset = self.plan_layout(self.width, self.available_rows).first_row;
            return;
        }
        let asked = PreviewAsked {
            index: self.state.selected,
            cols: coord(
                self.plan_layout(self.width, self.available_rows)
                    .preview_cols,
            ),
            rows: self.available_rows.saturating_sub(BORDER_ROWS).max(1),
        };
        if self.state.preview.as_ref().is_none_or(|p| p.asked != asked) {
            let selected =
                (self.state.session.suggestions().get(asked.index)).filter(|_| asked.cols > 0);
            let preview = selected
                .zip(self.delegate.as_mut())
                .and_then(|(item, delegate)| delegate.preview(item, asked.cols, asked.rows))
                .filter(|preview| !preview.is_empty());
            // Another room for the same preview leaves it where it was read.
            let same = (self.state.preview.as_ref()).filter(|p| p.asked.index == asked.index);
            let top = same.map_or(0, |p| p.top);
            self.state.preview = Some(Previewed {
                asked,
                preview,
                top,
            });
        }
        self.state.row_offset = self.plan_layout(self.width, self.available_rows).first_row;
    }

    fn anchor_column(&self) -> usize {
        let base_width = cell_width(&self.state.session.display().shortest_base_string);
        usize::from(self.state.cursor_column)
            .saturating_sub(self.state.session.selector().map_or(0, |s| s.width))
            .saturating_sub(base_width)
    }

    /// How the list and its preview are laid out on a screen `terminal_columns` wide, in
    /// `available_lines` rows.
    fn plan_layout(&self, terminal_columns: u16, available_lines: u16) -> Layout {
        let (width, avail) = (terminal_columns.max(1), available_lines.max(1));
        let screen_cols = usize::from(width).saturating_sub(1).max(1);
        let (framed, budget) = self.body_budget(width, avail);
        let (all_rows, values) = (self.rows_model(), self.get_values());

        if values.is_empty() {
            let inner = if framed {
                (LOADING_TEXT.width() + 2)
                    .max(MIN_LIST_INNER)
                    .min(screen_cols.saturating_sub(2).max(1))
            } else {
                screen_cols
            };
            let left = if framed {
                self.anchor_column()
                    .min(screen_cols.saturating_sub(inner + 2))
            } else {
                0
            };
            return Layout {
                framed,
                left,
                list_inner: inner,
                value_cols: inner,
                visible: all_rows,
                ..Layout::default()
            };
        }

        let digits = if self.numbered {
            values.len().saturating_sub(1).to_string().len()
        } else {
            0
        };
        let longest_val = values
            .iter()
            .map(|item| cell_width(item.display_value()))
            .max()
            .unwrap_or(1)
            .max(1);
        let window = self.window_range(&all_rows, budget, self.state.row_offset);
        let shown_of = |window: &Range<usize>| {
            all_rows[window.clone()]
                .iter()
                .filter(|r| matches!(r, PanelRow::Item { .. }))
                .count()
        };
        if !framed {
            let value_cols = longest_val.min((screen_cols / 2).max(1)).max(1);
            let marker_cols = if screen_cols >= 3 { 2 } else { 1 };
            let left = self
                .anchor_column()
                .min(screen_cols.saturating_sub(value_cols + marker_cols));
            return Layout {
                left,
                list_inner: screen_cols.saturating_sub(left).max(1),
                value_cols,
                digits,
                first_row: window.start,
                hidden: values.len().saturating_sub(shown_of(&window)),
                visible: all_rows[window].to_vec(),
                ..Layout::default()
            };
        }

        let max_inner = screen_cols.saturating_sub(2).max(1);
        let sizing = &all_rows[window.clone()];
        let prefix_cols = 2 + if digits > 0 { digits + 1 } else { 0 };
        let max_val = (max_inner * 45 / 100)
            .max(20)
            .min(max_inner.saturating_sub(prefix_cols + 1).max(1));
        let raw_value_cols = longest_val.clamp(1, max_val);
        let item_base = prefix_cols + raw_value_cols + 1;
        let room_after = max_inner.saturating_sub(item_base);
        let detail_widths = self.detail_widths(sizing, room_after);
        let title_cols = self.state.title.as_deref().map_or(0, |t| cell_width(t) + 4);
        let base_cols = (self
            .row_need(sizing, &detail_widths, item_base, room_after)
            .max(item_base)
            .max(title_cols)
            .clamp(MIN_LIST_INNER.min(max_inner), max_inner)
            + 2)
        .min(screen_cols);

        // The descriptions of the list are cut before the preview is too narrow to read.
        let names_cols =
            (item_base + detail_widths.iter().map(|w| 2 + w).sum::<usize>()).max(title_cols) + 2;
        let squeezed = base_cols
            .min(names_cols.max(screen_cols.saturating_sub(FAIR_PREVIEW + 1)))
            .max(MIN_LIST_INNER + 2)
            .min(base_cols);
        let beside = screen_cols.saturating_sub(squeezed + 1);
        let preview_cols = if beside >= MIN_PREVIEW_BESIDE {
            beside - 2
        } else {
            max_inner.saturating_sub(2).max(1)
        };
        let (window, list_inner, preview) =
            self.place_preview(&all_rows, window, (squeezed, base_cols), screen_cols, avail);
        let mut layout = Layout {
            framed: true,
            left: 0,
            list_inner,
            value_cols: raw_value_cols.min(list_inner.saturating_sub(prefix_cols).max(1)),
            detail_widths,
            digits,
            first_row: window.start,
            hidden: values.len().saturating_sub(shown_of(&window)),
            visible: all_rows[window].to_vec(),
            preview,
            preview_cols,
        };
        layout.left = self
            .anchor_column()
            .min(screen_cols.saturating_sub(layout.total_width()));
        layout
    }

    /// The widths of the detail columns of the enabled items among `rows`, as many as fit in
    /// `room` beside the values, each at most [`MAX_DETAIL_COL_WIDTH`].
    fn detail_widths(&self, rows: &[PanelRow], room: usize) -> Vec<usize> {
        let values = self.get_values();
        let details: Vec<&[String]> = rows
            .iter()
            .filter_map(|r| match r {
                PanelRow::Item {
                    index,
                    disabled: false,
                } => values.get(*index).map(|item| item.details.as_slice()),
                _ => None,
            })
            .collect();
        let mut used = 0usize;
        (0..details.iter().map(|cols| cols.len()).max().unwrap_or(0))
            .map_while(|ci| {
                let cw = details
                    .iter()
                    .filter_map(|c| c.get(ci).map(|s| cell_width(s)))
                    .max()?
                    .min(MAX_DETAIL_COL_WIDTH);
                used += 2 + cw;
                (cw > 0 && used <= room).then_some(cw)
            })
            .collect()
    }

    /// The columns the widest of `rows` asks for: a header, a disabled item and its reason,
    /// an item and its description where there are no detail columns, or an item and its
    /// details. `item_base` is what every item takes, and `room` is what is left beside it.
    fn row_need(
        &self,
        rows: &[PanelRow],
        detail_widths: &[usize],
        item_base: usize,
        room: usize,
    ) -> usize {
        let details_total: usize = detail_widths.iter().map(|w| 2 + w).sum();
        let show_desc =
            detail_widths.is_empty() && self.inline_descriptions && room >= 2 + MIN_DESCRIPTION;
        let values = self.get_values();
        rows.iter()
            .map(|r| match r {
                PanelRow::GroupHeader(h) => cell_width(h) + 5,
                PanelRow::Item {
                    index,
                    disabled: true,
                } => {
                    let why = self
                        .disabled_reason(*index)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("blocked");
                    item_base + (2 + cell_width(why).min(MAX_DETAIL_COL_WIDTH)).min(room)
                }
                PanelRow::Item {
                    index,
                    disabled: false,
                } if show_desc => {
                    let dw = values
                        .get(*index)
                        .and_then(|item| item.description.as_deref())
                        .map_or(0, cell_width);
                    item_base
                        + if dw > 0 {
                            (2 + dw.min(32)).min(room)
                        } else {
                            0
                        }
                }
                PanelRow::Item { .. } => item_base + details_total,
                PanelRow::Loading => 0,
            })
            .max()
            .unwrap_or(0)
    }

    /// Where the preview goes for a framed list `base_cols` wide, showing the rows of `window`:
    /// beside the list, which gives it the columns it is wide down to `squeezed`, where there is
    /// room, otherwise below it, on a smaller window of rows, where there are rows enough. Returns
    /// the window shown, the inner width of the list, and where the preview goes.
    fn place_preview(
        &self,
        all_rows: &[PanelRow],
        window: Range<usize>,
        (squeezed, base_cols): (usize, usize),
        screen_cols: usize,
        avail: u16,
    ) -> (Range<usize>, usize, PreviewLayout) {
        let list_inner = base_cols - 2;
        let Some(preview) = self.preview().filter(|p| !p.is_empty()) else {
            return (window, list_inner, PreviewLayout::None);
        };
        let beside_room = screen_cols.saturating_sub(squeezed + 1);
        if beside_room >= MIN_PREVIEW_BESIDE {
            let rows = preview.rows_in(usize::from(avail.saturating_sub(BORDER_ROWS)));
            let inner = (preview_content_width(preview, rows) + 2).min(beside_room);
            let list_cols = base_cols.min(screen_cols - 1 - inner);
            return (window, list_cols - 2, PreviewLayout::Beside { inner, rows });
        }
        let max_inner = screen_cols.saturating_sub(2).max(1);
        let cap_avail = avail.min(self.max_rows);
        if cap_avail < MIN_STACKED_ROWS || max_inner < 10 {
            return (window, list_inner, PreviewLayout::None);
        }
        let cap = (cap_avail / 2).clamp(3, cap_avail.max(3));
        let stack_budget = usize::from(cap.saturating_sub(BORDER_ROWS).max(1));
        let window = self.window_range(all_rows, stack_budget, window.start);
        let list_height = window.len() + usize::from(BORDER_ROWS);
        if usize::from(avail).saturating_sub(list_height) < 3 {
            return (window, list_inner, PreviewLayout::None);
        }
        let rows = preview.rows_in(usize::from(avail) - list_height - 2);
        let shared = list_inner
            .max(preview_content_width(preview, rows) + 2)
            .min(max_inner);
        (
            window,
            shared,
            PreviewLayout::Stacked {
                inner: shared,
                rows,
            },
        )
    }

    fn border_line(&self, inner: usize, text: &str, align_right: bool, ansi: bool) -> String {
        let dim = ansi.then_some(self.settings.color.description_style);
        let (min_inner, reserve) = if align_right { (4, 3) } else { (6, 4) };
        if text.is_empty() || inner < min_inner {
            return paint(dim, &"─".repeat(inner));
        }
        let clipped = clip_text(text, inner - reserve, false);
        if clipped.width == 0 || clipped.width + 3 > inner {
            return paint(dim, &"─".repeat(inner));
        }
        let (left_dashes, right_dashes) = if align_right {
            (inner - clipped.width - 3, 1)
        } else {
            (1, inner - clipped.width - 3)
        };
        format!(
            "{}{}{}",
            paint(dim, &"─".repeat(left_dashes)),
            paint(dim, &format!(" {} ", clipped.text)),
            paint(dim, &"─".repeat(right_dashes))
        )
    }

    fn render_frame(
        &self,
        list: &Block,
        preview: Option<&Block>,
        left: usize,
        ansi: bool,
    ) -> Vec<String> {
        let dim = ansi.then_some(self.settings.color.description_style);
        let empty = Block::default();
        let right = preview.unwrap_or(&empty);
        let row_of = |b: &Block, r: usize| match r {
            _ if b.body.is_empty() || r > b.body.len() + 1 => (Edge::Past, String::new()),
            0 => (Edge::Top, self.border_line(b.inner, &b.title, false, ansi)),
            r if r <= b.body.len() => (Edge::Body, b.body[r - 1].clone()),
            _ => (
                Edge::Bottom,
                self.border_line(b.inner, &b.label, true, ansi),
            ),
        };
        let total_rows = list.body.len().max(right.body.len()) + 2;
        (0..total_rows)
            .map(|r| {
                let ((l_edge, l_text), (r_edge, r_text)) = (row_of(list, r), row_of(right, r));
                let l_cell = match l_edge {
                    Edge::Top => format!("{}{l_text}", paint(dim, "╭")),
                    Edge::Body => format!("{}{l_text}", paint(dim, "│")),
                    Edge::Bottom => format!("{}{l_text}", paint(dim, "╰")),
                    Edge::Past => " ".repeat(list.inner + 1),
                };
                let r_cell = match r_edge {
                    Edge::Top => format!("{r_text}{}", paint(dim, "╮")),
                    Edge::Body => format!("{r_text}{}", paint(dim, "│")),
                    Edge::Bottom => format!("{r_text}{}", paint(dim, "╯")),
                    Edge::Past => String::new(),
                };
                let seam = match (l_edge, r_edge) {
                    (Edge::Top, Edge::Past) => "╮",
                    (Edge::Top, _) => "┬",
                    (Edge::Body, Edge::Bottom) => "├",
                    (Edge::Bottom, Edge::Body) => "┤",
                    (Edge::Bottom, Edge::Bottom) => "┴",
                    (Edge::Bottom, Edge::Past) => "╯",
                    (Edge::Past, Edge::Bottom) => "╰",
                    _ => "│",
                };
                format!("{}{l_cell}{}{r_cell}", " ".repeat(left), paint(dim, seam))
            })
            .collect()
    }

    fn render_value(&self, item: &Suggestion, selected: bool, budget: usize, ansi: bool) -> String {
        let disabled = item.disabled.is_some();
        if budget == 0 {
            return String::new();
        }
        let raw = item.display_value();
        if disabled || !ansi {
            let dim = self.settings.color.description_style.dimmed();
            let style = disabled
                .then_some(if selected { dim.reverse() } else { dim })
                .filter(|_| ansi);
            return pad_cell_right(raw, budget, false, style);
        }

        let clipped = clip_text(raw, budget, true);
        let pad = " ".repeat(budget.saturating_sub(clipped.width));
        let base = self
            .state
            .session
            .display()
            .shortest_base_string
            .trim_start_matches(['`', '\'', '"']);
        let sanitized = sanitize_line(raw);
        let plain = plain_menu_text(&sanitized);
        let mut indices = match &item.match_indices {
            Some(inds) if matches!(&sanitized, Cow::Owned(_)) => {
                Cow::Owned(shown_indices(raw, inds, true, single_line))
            }
            existing => get_match_indices(&plain, existing, base),
        };
        if clipped.was_cut {
            let keep = plain_menu_text(&clipped.text)
                .graphemes(true)
                .count()
                .saturating_sub(budget.min(3));
            if indices.iter().any(|&i| i >= keep) {
                indices.to_mut().retain(|&i| i < keep);
            }
        }
        let c = &self.settings.color;
        let (text_st, match_st) = if selected {
            (&c.selected_text_style, &c.selected_match_style)
        } else {
            (item.style.as_ref().unwrap_or(&c.text_style), &c.match_style)
        };
        let styled = style_suggestion(&clipped.text, &indices, text_st, match_st, None);
        format!("{styled}{RESET}{pad}")
    }

    fn render_list_row(&self, row: &PanelRow, layout: &Layout, ansi: bool) -> String {
        let inner = layout.list_inner;
        let dim = self.settings.color.description_style;
        if inner == 0 {
            return String::new();
        }
        match row {
            PanelRow::Loading => quiet_row(LOADING_TEXT, inner, ansi.then_some(dim)),
            PanelRow::GroupHeader(header) => {
                if inner < 6 {
                    return pad_cell_right(header, inner, false, ansi.then_some(dim));
                }
                let clipped = clip_text(header, inner - 5, false);
                let fill = "─".repeat(inner - 5 - clipped.width);
                paint(ansi.then_some(dim), &format!(" ─ {} {fill} ", clipped.text))
            }
            PanelRow::Item { index, disabled } => {
                let item = &self.get_values()[*index];
                let selected = self.settings.selection_shown && *index == self.state.selected;
                let m_style = if *disabled {
                    Some(if selected {
                        dim.dimmed().reverse()
                    } else {
                        dim.dimmed()
                    })
                } else {
                    selected.then_some(self.settings.color.selected_text_style)
                };
                let (marker, mut used) = if inner >= 3 {
                    (if selected { "> " } else { "  " }, 2usize)
                } else {
                    (if selected { ">" } else { " " }, 1usize)
                };
                let mut out = paint(m_style.filter(|_| ansi), marker);
                if layout.digits > 0 && used + layout.digits + 1 < inner {
                    let n_style = if *disabled { dim.dimmed() } else { dim };
                    out.push_str(&paint(
                        ansi.then_some(n_style),
                        &format!("{index:>w$} ", w = layout.digits),
                    ));
                    used += layout.digits + 1;
                }
                let val_budget = layout.value_cols.min(inner.saturating_sub(used));
                out.push_str(&self.render_value(item, selected, val_budget, ansi));
                used += val_budget;

                let right_room = inner.saturating_sub(used + 1);
                let mut push_right = |s: &str, w: usize| {
                    out.push_str(&" ".repeat(inner.saturating_sub(used + w + 1)));
                    out.push_str(s);
                    out.push(' ');
                    used = inner;
                };
                match (*disabled, layout.detail_widths.is_empty()) {
                    (true, _) if right_room >= 4 => {
                        let why = item
                            .disabled
                            .as_deref()
                            .filter(|r| !r.is_empty())
                            .unwrap_or("blocked");
                        let clipped = clip_text(why, right_room - 2, false);
                        let styled = paint(ansi.then_some(dim.dimmed()), &clipped.text);
                        push_right(&styled, clipped.width);
                    }
                    (false, false) => {
                        let cells = layout
                            .detail_widths
                            .iter()
                            .enumerate()
                            .map(|(ci, &cw)| {
                                let raw_col = item.details.get(ci).map_or("", String::as_str);
                                pad_cell_left(raw_col, cw, ansi, ansi.then_some(dim))
                            })
                            .collect::<Vec<_>>()
                            .join("  ");
                        let cells_w = layout.detail_widths.iter().sum::<usize>()
                            + 2 * layout.detail_widths.len().saturating_sub(1);
                        if cells_w + 2 <= right_room {
                            push_right(&cells, cells_w);
                        }
                    }
                    (false, true)
                        if self.inline_descriptions && right_room >= 2 + MIN_DESCRIPTION =>
                    {
                        if let Some(clipped) = item
                            .description
                            .as_deref()
                            .map(|d| clip_text(d, right_room - 2, ansi))
                            .filter(|c| c.width > 0)
                        {
                            out.push_str("  ");
                            out.push_str(&paint(ansi.then_some(dim), &clipped.text));
                            used += 2 + clipped.width;
                        }
                    }
                    _ => {}
                }
                out.push_str(&" ".repeat(inner.saturating_sub(used)));
                out
            }
        }
    }

    fn build_preview_block(
        &self,
        preview: &PanelPreview,
        inner: usize,
        rows: usize,
        ansi: bool,
    ) -> Block {
        let (top, last) = self.preview_top(rows);
        let shown = preview.lines.iter().skip(top).take(rows);
        let body: Vec<String> = if inner < 2 {
            shown
                .map(|line| pad_cell_right(line, inner, ansi, None))
                .collect()
        } else {
            let cols = inner - 2;
            shown
                .map(|line| format!(" {} ", pad_cell_right(line, cols, ansi, None)))
                .collect()
        };
        // Which way there is more.
        let more = match (top, last) {
            (_, 0) => "",
            (0, _) => "↓",
            (top, last) if top == last => "↑",
            _ => "↕",
        };
        let label = match preview.footer.as_deref().unwrap_or_default() {
            "" if last > 0 => format!("+{last} {more}"),
            footer => format!("{footer} {more}").trim_end().to_owned(),
        };
        let body = if body.is_empty() {
            vec![" ".repeat(inner)]
        } else {
            body
        };
        Block {
            body,
            inner,
            title: preview.title.clone().unwrap_or_default(),
            label,
        }
    }
}

impl Menu for PanelMenu {
    fn settings(&self) -> &MenuSettings {
        &self.settings
    }
    fn is_active(&self) -> bool {
        self.state.active
    }
    fn set_active(&mut self, active: bool) {
        self.state.active = active;
    }
    fn get_values(&self) -> &[Suggestion] {
        self.state.session.suggestions()
    }
    fn results_are_provisional(&self) -> bool {
        self.state.session.provisional()
    }
    fn is_visible(&self) -> bool {
        self.is_active() && (!self.get_values().is_empty() || self.is_loading_empty())
    }
    fn set_cursor_pos(&mut self, pos: (u16, u16)) {
        self.state.cursor_column = pos.0;
    }
    fn set_selection_shown(&mut self, shown: bool) {
        self.settings.selection_shown = shown;
    }
    fn set_selection(&mut self, index: usize) {
        self.select(index, true);
    }
    fn min_rows(&self) -> u16 {
        if self.width >= MIN_FRAMED_WIDTH && self.max_rows >= 3 {
            3
        } else {
            1
        }
    }
    fn menu_required_lines(&self, cols: u16) -> u16 {
        self.plan_layout(cols, self.available_rows)
            .total_rows()
            .max(1)
    }
    fn can_quick_complete(&self) -> bool {
        self.get_values().len() != 1 || self.disabled_reason(0).is_none()
    }
    fn can_accept_selection(&self) -> bool {
        self.state.selected < self.get_values().len()
            && self.disabled_reason(self.state.selected).is_none()
    }
    fn selected_description(&self) -> Option<&str> {
        (self.state.active && self.settings.selection_shown)
            .then(|| self.get_values().get(self.state.selected))
            .flatten()?
            .description
            .as_deref()
            .filter(|d| !d.is_empty())
    }
    fn can_partially_complete(
        &mut self,
        values_updated: bool,
        editor: &mut Editor,
        completer: &mut dyn Completer,
    ) -> bool {
        if self.state.session.retains_prefix_for(editor) {
            return false;
        }
        if !values_updated {
            self.update_values(editor, completer);
        }
        // A disabled suggestion neither keeps the others from sharing a prefix nor puts its own.
        let enabled = |item: &Suggestion| item.disabled.is_none();
        match self.state.session.apply_common_prefix(editor, enabled) {
            CommonPrefix::Unchanged => return false,
            CommonPrefix::Inserted => self.update_values(editor, completer),
            // The choices were kept over the prefix, so the reload the menu waits for keeps them.
            CommonPrefix::Retained => {
                if let Some(updated) = &mut self.state.reload {
                    *updated = true;
                }
            }
        }
        true
    }
    fn clear_input(&mut self) {
        self.state.session.clear_input();
        self.state.preview = None;
    }
    fn on_activate(&mut self) {
        self.state.session.on_activate();
        self.title_values();
        self.state.selected = 0;
        self.state.row_offset = 0;
        self.state.pointed = false;
        self.state.reload = None;
        self.state.nav_event = None;
    }
    fn menu_event(&mut self, event: MenuEvent) {
        self.handle_menu_event(&event);
        match event {
            MenuEvent::Activate(updated) | MenuEvent::Edit(updated) => {
                self.state.reload = Some(updated);
                self.state.nav_event = None;
            }
            MenuEvent::Deactivate => {
                self.state.reload = None;
                self.state.nav_event = None;
            }
            nav if self.state.reload.is_none() => self.apply_nav(nav),
            nav => self.state.nav_event = Some(nav),
        }
    }
    fn reset_position(&mut self) {
        self.state.selected = self.first_enabled_index().unwrap_or(0);
        self.state.row_offset = 0;
        self.state.pointed = false;
    }
    fn reload(&mut self, updated: bool, editor: &mut Editor, completer: &mut dyn Completer) {
        if !updated {
            self.reset_position();
            self.update_values(editor, completer);
        } else if !self.has_explicit_selector_row() {
            self.reset_position();
        }
    }

    fn update_values(&mut self, editor: &mut Editor, completer: &mut dyn Completer) {
        if self.state.session.update(editor, completer, &self.settings) {
            self.title_values();
            self.reset_position();
        }
        if let Some(row) = self.state.session.selected_row() {
            self.state.selected = row;
            self.state.pointed = false;
        }
        self.sync_state();
    }

    fn update_working_details(
        &mut self,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        painter: &Painter,
    ) {
        self.width = painter.screen_width().max(1);
        let cap = painter
            .menu_room_below_status(self.min_rows())
            .unwrap_or(u16::MAX);
        self.available_rows = available_lines(painter, self.min_rows(), cap).max(1);
        if let Some(updated) = self.state.reload.take() {
            self.reload(updated, editor, completer);
        }
        if let Some(nav) = self.state.nav_event.take() {
            self.apply_nav(nav);
        }
        self.sync_state();
    }

    fn replace_in_buffer(&self, editor: &mut Editor) {
        if !self.can_accept_selection() {
            return;
        }
        self.state
            .session
            .accept(self.state.selected, editor, self.settings.output_mode);
    }

    fn menu_string(&self, available_lines: u16, use_ansi_coloring: bool) -> String {
        let layout = self.plan_layout(self.width, available_lines);
        let (values, dim) = (self.get_values(), self.settings.color.description_style);

        if !layout.framed {
            if values.is_empty() {
                let raw = if layout.list_inner > 3 {
                    Cow::Owned(format!("  {LOADING_TEXT}"))
                } else {
                    Cow::Borrowed(LOADING_TEXT)
                };
                let clipped = clip_text(&raw, layout.list_inner, false);
                return paint(use_ansi_coloring.then_some(dim), &clipped.text);
            }
            let indent = " ".repeat(layout.left);
            let badge = (layout.hidden > 0).then(|| format!(" +{}", layout.hidden));
            let last_idx = layout.visible.len().saturating_sub(1);
            let lines: Vec<String> = layout
                .visible
                .iter()
                .enumerate()
                .map(|(idx, r)| {
                    if let Some(b) = badge
                        .as_deref()
                        .filter(|b| idx == last_idx && layout.list_inner > b.len() + 2)
                    {
                        let mut sub = layout.clone();
                        sub.list_inner -= b.len();
                        sub.value_cols = sub.value_cols.min(sub.list_inner.max(1));
                        let row_str = self.render_list_row(r, &sub, use_ansi_coloring);
                        return format!(
                            "{indent}{}{}",
                            row_str.trim_end(),
                            paint(use_ansi_coloring.then_some(dim), b)
                        );
                    }
                    format!(
                        "{indent}{}",
                        self.render_list_row(r, &layout, use_ansi_coloring)
                            .trim_end()
                    )
                })
                .collect();
            return lines.join("\n");
        }

        let body: Vec<String> = layout
            .visible
            .iter()
            .map(|r| self.render_list_row(r, &layout, use_ansi_coloring))
            .collect();
        let label = match (
            layout.hidden > 0,
            !values.is_empty() && self.results_are_provisional(),
        ) {
            (true, true) => format!("+{} · …", layout.hidden),
            (true, false) => format!("+{}", layout.hidden),
            (false, true) => String::from("…"),
            (false, false) => String::new(),
        };
        let title = if values.is_empty() {
            String::new()
        } else {
            self.state.title.clone().unwrap_or_default()
        };
        let list_block = Block {
            body,
            inner: layout.list_inner,
            title,
            label,
        };
        let lines = match (&layout.preview, self.preview()) {
            (PreviewLayout::Beside { inner, rows }, Some(p)) => {
                let p_block = self.build_preview_block(p, *inner, *rows, use_ansi_coloring);
                self.render_frame(&list_block, Some(&p_block), layout.left, use_ansi_coloring)
            }
            (PreviewLayout::Stacked { inner, rows }, Some(p)) => {
                let p_block = self.build_preview_block(p, *inner, *rows, use_ansi_coloring);
                let mut out = self.render_frame(&list_block, None, layout.left, use_ansi_coloring);
                out.extend(self.render_frame(&p_block, None, layout.left, use_ansi_coloring));
                out
            }
            _ => self.render_frame(&list_block, None, layout.left, use_ansi_coloring),
        };
        lines
            .into_iter()
            .take(usize::from(available_lines.max(1)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn scroll_preview(&mut self, by: PreviewScroll) -> bool {
        let layout = self.plan_layout(self.width, self.available_rows);
        let rows = match layout.preview {
            PreviewLayout::Beside { rows, .. } | PreviewLayout::Stacked { rows, .. } => rows,
            PreviewLayout::None => return false,
        };
        let (top, last) = self.preview_top(rows);
        let lines = match by {
            PreviewScroll::Lines(lines) => lines,
            PreviewScroll::HalfPages(halves) => {
                halves * isize::try_from((rows / 2).max(1)).unwrap_or(isize::MAX)
            }
        };
        if let Some(previewed) = &mut self.state.preview {
            previewed.top = top.saturating_add_signed(lines).min(last);
        }
        last > 0
    }

    fn preview_at(
        &self,
        column: u16,
        menu_row: u16,
        terminal_columns: u16,
        available_lines: u16,
    ) -> bool {
        let layout = self.plan_layout(terminal_columns, available_lines);
        let (column, row) = (usize::from(column), usize::from(menu_row));
        let (columns, rows) = match layout.preview {
            PreviewLayout::Beside { inner, rows } => {
                let first = layout.left + layout.list_width();
                (first..first + inner + 1, 0..rows + 2)
            }
            PreviewLayout::Stacked { inner, rows } => {
                let first = layout.visible.len() + usize::from(BORDER_ROWS);
                (
                    layout.left..layout.left + inner + 2,
                    first..first + rows + 2,
                )
            }
            PreviewLayout::None => return false,
        };
        columns.contains(&column) && rows.contains(&row)
    }

    fn placement(&self, _use_ansi_coloring: bool) -> MenuPlacement {
        let layout = self.plan_layout(self.width, self.available_rows);
        if layout.framed {
            MenuPlacement::Anchored {
                column: coord(layout.left),
                width: coord(layout.total_width()),
            }
        } else {
            MenuPlacement::Block
        }
    }

    fn selection_at(
        &self,
        column: u16,
        menu_row: u16,
        terminal_columns: u16,
        available_lines: u16,
    ) -> Option<usize> {
        if menu_row >= available_lines.max(1) {
            return None;
        }
        let layout = self.plan_layout(terminal_columns, available_lines);
        let border = u16::from(layout.framed);
        let inner_start = coord(layout.left).saturating_add(border);
        let inner_end = inner_start.saturating_add(coord(layout.list_inner));
        if column < inner_start || column >= inner_end {
            return None;
        }
        let idx = usize::from(if layout.framed {
            menu_row.checked_sub(1)?
        } else {
            menu_row
        });
        match layout.visible.get(idx)? {
            PanelRow::Item { index, .. } => Some(*index),
            PanelRow::GroupHeader(_) | PanelRow::Loading => None,
        }
    }
}

struct ClippedText {
    text: String,
    width: usize,
    was_cut: bool,
}

fn pad_cell_right(text: &str, width: usize, keep_sgr: bool, style: Option<Style>) -> String {
    if width == 0 {
        return String::new();
    }
    let clipped = clip_text(text, width, keep_sgr);
    let pad = " ".repeat(width.saturating_sub(clipped.width));
    format!("{}{pad}", paint(style, &clipped.text))
}

fn pad_cell_left(text: &str, width: usize, keep_sgr: bool, style: Option<Style>) -> String {
    if width == 0 {
        return String::new();
    }
    let clipped = clip_text(text, width, keep_sgr);
    let pad = " ".repeat(width.saturating_sub(clipped.width));
    format!("{pad}{}", paint(style, &clipped.text))
}

fn quiet_row(text: &str, inner: usize, style: Option<Style>) -> String {
    if inner == 0 {
        return String::new();
    }
    let clipped = clip_text(text, inner.saturating_sub(2), false);
    let pad = " ".repeat(inner.saturating_sub(1 + clipped.width));
    format!(" {}{pad}", paint(style, &clipped.text))
}

/// The columns `preview` asks for where `rows` of its lines are shown: those of any of its
/// lines, so that the frame stays as wide while it is scrolled, or of the title or the footer.
fn preview_content_width(preview: &PanelPreview, rows: usize) -> usize {
    let widest = (preview.lines.iter())
        .map(|line| cell_width(line))
        .max()
        .unwrap_or(1);
    let mark = if preview.lines.len() > rows { 2 } else { 0 };
    let title_w = preview.title.as_deref().map_or(0, |t| cell_width(t) + 2);
    let footer_w = preview
        .footer
        .as_deref()
        .map_or(0, |f| cell_width(f) + 2 + mark);
    widest.max(title_w).max(footer_w)
}

/// Sanitize arbitrary virtual text into a single printable line suitable for a
/// fixed-width panel cell, keeping well-formed SGR and showing each grapheme as
/// [`single_line`] does.
fn sanitize_line(text: &str) -> Cow<'_, str> {
    if text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return Cow::Borrowed(text);
    }
    // Allocated at the first grapheme shown otherwise.
    let mut out: Option<String> = None;
    let mut rest = text;
    while !rest.is_empty() {
        let (piece, shown) = match sgr_len(rest) {
            Some(len) => (&rest[..len], Cow::Borrowed(&rest[..len])),
            None => {
                let Some(grapheme) = rest.graphemes(true).next() else {
                    break;
                };
                (grapheme, single_line(grapheme))
            }
        };
        match (shown, &mut out) {
            (Cow::Borrowed(_), None) => {}
            (shown, out) => out
                .get_or_insert_with(|| text[..text.len() - rest.len()].to_owned())
                .push_str(&shown),
        }
        rest = &rest[piece.len()..];
    }
    out.map_or(Cow::Borrowed(text), Cow::Owned)
}

/// How a panel cell shows `grapheme`: a line break or tab as a space, a control
/// character escaped to printable caret notation, and nothing for a grapheme of
/// no width (an orphan combining or variation mark, a BiDi override), which
/// would otherwise fuse onto an adjacent box border (`│`, `─`) or reverse a row.
/// Borrowed only where it is shown as it is.
fn single_line(grapheme: &str) -> Cow<'_, str> {
    if matches!(grapheme, "\r\n" | "\n" | "\r" | "\t") {
        Cow::Owned(" ".to_owned())
    } else if grapheme.chars().any(char::is_control) {
        Cow::Owned(escape_control(grapheme).into_owned())
    } else if grapheme.width() == 0 {
        Cow::Owned(String::new())
    } else {
        Cow::Borrowed(grapheme)
    }
}

/// Measure rendered cell columns across non-SGR spans per grapheme, matching
/// the frame layout builder and `truncate_with_ansi` cell-for-cell.
fn sgr_grapheme_width(text: &str) -> usize {
    let mut total = 0usize;
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(len) = sgr_len(rest) {
            rest = &rest[len..];
            continue;
        }
        let next_esc = rest.find('\x1b').unwrap_or(rest.len());
        let span = if next_esc == 0 {
            let ch_len = rest.chars().next().map_or(1, char::len_utf8);
            &rest[..ch_len]
        } else {
            &rest[..next_esc]
        };
        total += span
            .graphemes(true)
            .map(UnicodeWidthStr::width)
            .sum::<usize>();
        rest = &rest[span.len()..];
    }
    total
}

fn cell_width(text: &str) -> usize {
    sgr_grapheme_width(&sanitize_line(text))
}

fn paint(style: Option<Style>, text: &str) -> String {
    style.map_or_else(|| text.to_owned(), |s| s.paint(text).to_string())
}

fn coord(value: usize) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

fn clip_text(text: &str, max_cols: usize, keep_sgr: bool) -> ClippedText {
    if max_cols == 0 {
        return ClippedText {
            text: String::new(),
            width: 0,
            was_cut: !text.is_empty(),
        };
    }
    let sanitized = sanitize_line(text);
    let clean: Cow<'_, str> = if keep_sgr {
        sanitized
    } else {
        match sanitized {
            Cow::Borrowed(s) => plain_menu_text(s),
            Cow::Owned(s) => Cow::Owned(plain_menu_text(&s).into_owned()),
        }
    };
    let w = sgr_grapheme_width(&clean);
    let (mut out, width, was_cut) = if w <= max_cols {
        (clean.into_owned(), w, false)
    } else if max_cols < 3 {
        (".".repeat(max_cols), max_cols, true)
    } else {
        let cut = truncate_with_ansi(&clean, max_cols).into_owned();
        let cw = sgr_grapheme_width(&cut);
        (cut, cw, true)
    };
    if keep_sgr && out.contains('\x1b') && !out.ends_with(RESET) {
        out.push_str(RESET);
    }
    ClippedText {
        text: out,
        width,
        was_cut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        painting::line_width, CompletionOrigin, CompletionResult, InputMode, OutputMode, Span,
    };
    use pretty_assertions::assert_eq;

    /// A group, two detail columns, a disabled reason and the lines of a preview.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ItemDetail(
        &'static str,
        &'static str,
        &'static str,
        Option<&'static str>,
        &'static [&'static str],
    );

    /// `suggestion` in the group of `d`, with its detail columns that are not empty and its
    /// disabled reason, carrying `d` for [`TestDelegate`] to preview.
    fn described(suggestion: Suggestion, d: ItemDetail) -> Suggestion {
        Suggestion {
            group: Some(d.0.to_owned()),
            details: [d.1, d.2]
                .into_iter()
                .filter(|c| !c.is_empty())
                .map(str::to_owned)
                .collect(),
            disabled: d.3.map(str::to_owned),
            ..suggestion
        }
        .with_data(d)
    }

    struct TestDelegate;
    impl PanelDelegate for TestDelegate {
        fn preview(&mut self, s: &Suggestion, _: u16, _: u16) -> Option<PanelPreview> {
            let d = s.data_ref::<ItemDetail>()?;
            (!d.4.is_empty()).then(|| {
                d.4.iter()
                    .map(|l| (*l).to_string())
                    .collect::<Vec<_>>()
                    .into()
            })
        }
    }

    struct Words(&'static [&'static str]);
    impl Completer for Words {
        fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
            let start = line[..pos].rfind(' ').map_or(0, |s| s + 1);
            let items = self
                .0
                .iter()
                .filter(|v| v.starts_with(&line[start..pos]))
                .map(|v| Suggestion {
                    value: (*v).to_string(),
                    description: Some(format!("about {v}")),
                    span: Span::new(start, pos),
                    ..Default::default()
                });
            CompletionResult::fresh(items.collect::<Vec<_>>())
        }
    }

    struct ModeWords(InputMode, &'static [&'static str]);
    impl Completer for ModeWords {
        fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
            let (start, prefix) = match self.0 {
                InputMode::Diff => (pos - line.len(), line),
                InputMode::CursorPrefix | InputMode::FullBuffer => {
                    let before = &line[..pos];
                    let s = before.rfind(' ').map_or(0, |i| i + 1);
                    (s, &before[s..])
                }
            };
            let items = self
                .1
                .iter()
                .filter(|v| v.starts_with(prefix))
                .map(|v| Suggestion {
                    value: (*v).to_string(),
                    description: Some(format!("about {v}")),
                    span: Span::new(start, pos),
                    ..Default::default()
                })
                .collect::<Vec<_>>();
            CompletionResult::fresh(items)
        }
    }

    struct FixedResult(CompletionResult);
    impl Completer for FixedResult {
        fn complete(&mut self, _line: &str, _pos: usize) -> CompletionResult {
            self.0.clone()
        }
    }

    const WORDS: &[&str] = &["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"];

    fn editor_with(line: &str, cursor: usize) -> Editor {
        let mut editor = Editor::default();
        editor.line_buffer_mut().set_buffer(line.to_string());
        editor.line_buffer_mut().set_insertion_point(cursor);
        editor
    }

    fn opened(line: &str, max_rows: u16, width: u16) -> (PanelMenu, Editor) {
        let mut menu = PanelMenu::default().with_max_rows(max_rows);
        let mut editor = editor_with(line, line.len());
        menu.menu_event(MenuEvent::Activate(false));
        menu.state.reload = None;
        menu.available_rows = max_rows;
        menu.width = width;
        menu.apply_event(MenuEvent::Activate(false), &mut editor, &mut Words(WORDS));
        (menu, editor)
    }

    /// A delegate whose previews name the suggestion, and that counts how often it is asked.
    struct CountedPreviews(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl PanelDelegate for CountedPreviews {
        fn preview(&mut self, s: &Suggestion, _: u16, _: u16) -> Option<PanelPreview> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Some(PanelPreview::new(vec![s.value.clone()]))
        }
    }

    /// A list with long descriptions leaves its preview room to be read, and a preview is asked
    /// for at the width it is shown at.
    #[test]
    fn a_preview_beside_a_wide_list_has_room() {
        struct Ruler;
        impl PanelDelegate for Ruler {
            fn preview(&mut self, _: &Suggestion, cols: u16, _: u16) -> Option<PanelPreview> {
                Some(PanelPreview::new(vec!["=".repeat(cols.into())]))
            }
        }
        for (width, room) in [(100, 42..80), (80, 42..60), (30, 24..28)] {
            let items = (["checkout", "commit"].into_iter())
                .map(|value| Suggestion {
                    value: value.into(),
                    description: Some("words about it ".repeat(4)),
                    ..Suggestion::default()
                })
                .collect::<Vec<_>>();
            let mut menu = PanelMenu::default().with_delegate(Box::new(Ruler));
            (menu.width, menu.available_rows) = (width, 12);
            menu.apply_event(
                MenuEvent::Activate(false),
                &mut editor_with("", 0),
                &mut FixedResult(CompletionResult::fresh(items)),
            );
            menu.sync_state();
            let drawn = menu.menu_string(12, false);
            let shown = drawn.chars().filter(|&c| c == '=').count();
            assert!(
                room.contains(&shown) && !drawn.contains("=…"),
                "{width}: {shown}\n{drawn}"
            );
        }
    }

    /// A preview is asked for when the selection moves or the room for it changes, not on each
    /// paint: a host's preview may read a file or run a program.
    #[test]
    fn previews_wait_for_a_selection() {
        let asked = std::sync::Arc::default();
        let (menu, mut editor) = opened("cd ", 8, 80);
        let mut menu = menu.with_delegate(Box::new(CountedPreviews(std::sync::Arc::clone(&asked))));
        menu.set_selection_shown(false);
        menu.update_values(&mut editor, &mut Words(WORDS));
        assert_eq!(asked.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(menu.selected_description().is_none());
        assert!(!menu.menu_string(8, false).contains("> alpha"));
        menu.set_selection_shown(true);
        menu.sync_state();
        assert_eq!(asked.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert!(menu.menu_string(8, false).contains("> alpha"));
    }

    #[test]
    fn a_preview_is_asked_once_for_each_selection() {
        let asked = std::sync::Arc::default();
        let (menu, mut editor) = opened("cd ", 8, 80);
        let mut menu = menu.with_delegate(Box::new(CountedPreviews(std::sync::Arc::clone(&asked))));
        menu.update_values(&mut editor, &mut Words(WORDS));
        let times = || asked.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(times(), 1);
        for _ in 0..3 {
            menu.sync_state();
            assert!(menu.menu_string(8, false).contains("alpha"));
        }
        assert_eq!(times(), 1);
        menu.menu_event(MenuEvent::NextElement);
        assert_eq!(times(), 2);
        assert!(menu
            .menu_string(8, false)
            .lines()
            .any(|l| l.contains("│ bravo")));
        menu.width = 100;
        menu.sync_state();
        assert_eq!(times(), 3);
    }

    #[test]
    fn framed_list_descriptions_overflow_and_anchoring() {
        let (menu, _) = opened("cd ", 5, 50);
        let rendered = menu.menu_string(5, false);
        let rows: Vec<&str> = rendered.lines().collect();
        assert_eq!(rows.len(), 5, "{rows:?}");
        assert!(rows[0].starts_with('╭') && rows[0].ends_with('╮'));
        assert!(rows[1].contains("> alpha") && rows[1].contains("about alpha"));
        assert!(rows[2].contains("  bravo") && rows[2].contains("about bravo"));
        assert!(rows[3].contains("  charlie") && rows[3].contains("about charlie"));
        assert!(rows[4].contains("+3") && rows[4].ends_with('╯'), "{rows:?}");
        assert_eq!(menu.selected_description(), Some("about alpha"));

        let (mut anchored, _) = opened("cd b", 5, 50);
        anchored.set_cursor_pos((10, 0));
        assert!(matches!(
            anchored.placement(false),
            MenuPlacement::Anchored { column: 9, width } if 9 + width < 50
        ));
        anchored.set_cursor_pos((49, 0));
        assert!(anchored
            .menu_string(5, false)
            .lines()
            .all(|r| r.width() < 50));
    }

    #[test]
    fn numbered_and_unnumbered_bang_selector_across_all_input_modes() {
        let (mut menu, _) = opened("cd ", 5, 50);
        menu.numbered = true;
        let rendered = menu.menu_string(5, false);
        assert!(
            rendered.contains("> 0 alpha") && rendered.contains("  1 bravo"),
            "{rendered:?}"
        );

        for numbered in [false, true] {
            for mode in [
                InputMode::CursorPrefix,
                InputMode::FullBuffer,
                InputMode::Diff,
            ] {
                let mut completer = ModeWords(mode, WORDS);

                // Empty buffer `""`
                let mut empty_menu = PanelMenu::default()
                    .with_numbers(numbered)
                    .with_input_mode(mode);
                let mut empty_ed = editor_with("", 0);
                empty_menu.menu_event(MenuEvent::Activate(false));
                empty_menu.update_values(&mut empty_ed, &mut completer);
                assert_eq!(empty_menu.get_values().len(), WORDS.len());

                // `"cd !0"` -> `"cd alpha"`
                let mut m0 = PanelMenu::default()
                    .with_numbers(numbered)
                    .with_input_mode(mode);
                let mut ed0 = editor_with("cd ", 3);
                m0.menu_event(MenuEvent::Activate(false));
                if mode == InputMode::Diff {
                    m0.update_values(&mut ed0, &mut completer);
                }
                ed0 = editor_with("cd !0", 5);
                m0.update_values(&mut ed0, &mut completer);
                assert_eq!(m0.get_values()[m0.state.selected].value, "alpha");
                m0.replace_in_buffer(&mut ed0);
                assert_eq!(ed0.get_buffer(), "cd alpha", "{numbered} {mode:?}");

                // `"cd al!0"` -> `"cd alpha"` and `"cd ch!0"` -> `"cd charlie"`
                let mut mp = PanelMenu::default()
                    .with_numbers(numbered)
                    .with_input_mode(mode);
                let mut edp = editor_with("cd ", 3);
                mp.menu_event(MenuEvent::Activate(false));
                if mode == InputMode::Diff {
                    mp.update_values(&mut edp, &mut completer);
                }
                edp = editor_with("cd al!0", 7);
                mp.update_values(&mut edp, &mut completer);
                assert_eq!(mp.get_values()[mp.state.selected].value, "alpha");
                mp.replace_in_buffer(&mut edp);
                assert_eq!(edp.get_buffer(), "cd alpha", "{numbered} {mode:?}");

                let mut mp2 = PanelMenu::default()
                    .with_numbers(numbered)
                    .with_input_mode(mode);
                let mut edp2 = editor_with("cd ", 3);
                mp2.menu_event(MenuEvent::Activate(false));
                if mode == InputMode::Diff {
                    mp2.update_values(&mut edp2, &mut completer);
                }
                edp2 = editor_with("cd ch!0", 7);
                mp2.update_values(&mut edp2, &mut completer);
                assert_eq!(mp2.get_values()[mp2.state.selected].value, "charlie");
                mp2.replace_in_buffer(&mut edp2);
                assert_eq!(edp2.get_buffer(), "cd charlie", "{numbered} {mode:?}");

                // Trailing text after cursor: `"cd !2 | pwd"` -> `"cd charlie | pwd"`
                let mut mt = PanelMenu::default()
                    .with_numbers(numbered)
                    .with_input_mode(mode);
                let mut edt = editor_with("cd  | pwd", 3);
                mt.menu_event(MenuEvent::Activate(false));
                if mode == InputMode::Diff {
                    mt.update_values(&mut edt, &mut completer);
                }
                edt = editor_with("cd !2 | pwd", 5);
                mt.update_values(&mut edt, &mut completer);
                assert_eq!(mt.get_values()[mt.state.selected].value, "charlie");
                mt.replace_in_buffer(&mut edt);
                assert_eq!(edt.get_buffer(), "cd charlie | pwd", "{numbered} {mode:?}");

                // History designator `"echo !! "` and `"echo !!"` must NOT trigger row selector
                for (hist_line, hist_cur) in [("echo !! ", 8), ("echo !!", 7)] {
                    let mut mh = PanelMenu::default()
                        .with_numbers(numbered)
                        .with_input_mode(mode);
                    let mut edh = editor_with(hist_line, hist_cur);
                    mh.menu_event(MenuEvent::Activate(false));
                    mh.update_values(&mut edh, &mut completer);
                    assert_eq!(mh.state.session.selector(), None, "{hist_line}");
                }

                // Out-of-range `!99` strips `!99` cleanly without panicking and keeps row 0
                let mut mo = PanelMenu::default()
                    .with_numbers(numbered)
                    .with_input_mode(mode);
                let mut edo = editor_with("cd ", 3);
                mo.menu_event(MenuEvent::Activate(false));
                if mode == InputMode::Diff {
                    mo.update_values(&mut edo, &mut completer);
                }
                edo = editor_with("cd !99", 6);
                mo.update_values(&mut edo, &mut completer);
                assert_eq!(mo.state.selected, 0);
                assert_eq!(mo.get_values().len(), WORDS.len());
                mo.replace_in_buffer(&mut edo);
                assert_eq!(edo.get_buffer(), "cd alpha", "{numbered} {mode:?}");

                // OutputMode::{FullBuffer, ExtendToEnd} with `!N` selector removes `!N` cleanly
                for (out_mode, expected_buf) in [
                    (OutputMode::FullBuffer, "charlie"),
                    (OutputMode::ExtendToEnd, "cd charlie"),
                ] {
                    let mut mout = PanelMenu::default()
                        .with_numbers(numbered)
                        .with_input_mode(mode)
                        .with_output_mode(out_mode);
                    let mut ed_out = editor_with("cd  | pwd", 3);
                    mout.menu_event(MenuEvent::Activate(false));
                    if mode == InputMode::Diff {
                        mout.update_values(&mut ed_out, &mut completer);
                    }
                    ed_out = editor_with("cd !2 | pwd", 5);
                    mout.update_values(&mut ed_out, &mut completer);
                    mout.replace_in_buffer(&mut ed_out);
                    assert_eq!(ed_out.get_buffer(), expected_buf, "{out_mode:?} {mode:?}");
                }
            }
        }
    }

    #[test]
    fn groups_details_disabled_rows_clicks_and_previews() {
        let items: Vec<Suggestion> = [
            (
                "--amend",
                ItemDetail(
                    "Flags",
                    "switch",
                    "",
                    Some("conflicts with --fixup"),
                    &["Blocked by --fixup"],
                ),
            ),
            (
                "--message",
                ItemDetail(
                    "Flags",
                    "string",
                    "↻",
                    None,
                    &["git commit -m <msg>", "Provide summary"],
                ),
            ),
            (
                "commit",
                ItemDetail("Commands", "alias", "≈", None, &["Alias for git commit -v"]),
            ),
        ]
        .into_iter()
        .map(|(val, d)| {
            described(
                Suggestion {
                    value: val.into(),
                    span: Span::new(0, 1),
                    ..Default::default()
                },
                d,
            )
        })
        .collect();

        let mut menu = PanelMenu::default()
            .with_max_rows(10)
            .with_delegate(Box::new(TestDelegate));
        menu.width = 80;
        menu.available_rows = 10;
        let mut editor = editor_with("-", 1);
        menu.menu_event(MenuEvent::Activate(false));
        menu.state.reload = None;
        menu.apply_event(
            MenuEvent::Activate(false),
            &mut editor,
            &mut FixedResult(CompletionResult::fresh(items)),
        );

        assert_eq!(menu.state.selected, 1);
        assert!(menu.can_accept_selection());
        let expected_rows = vec![
            PanelRow::GroupHeader("Flags".into()),
            PanelRow::Item {
                index: 0,
                disabled: true,
            },
            PanelRow::Item {
                index: 1,
                disabled: false,
            },
            PanelRow::GroupHeader("Commands".into()),
            PanelRow::Item {
                index: 2,
                disabled: false,
            },
        ];
        assert_eq!(menu.rows_model(), expected_rows);

        let drawn = menu.menu_string(10, false);
        assert!(
            drawn.contains("Flags") && drawn.contains("Commands"),
            "{drawn}"
        );
        assert!(
            drawn.contains("conflicts with --fixup") && drawn.contains('↻') && drawn.contains('≈'),
            "{drawn}"
        );
        assert!(
            drawn.lines().next().unwrap().contains('┬') && drawn.contains("git commit -m <msg>"),
            "{drawn}"
        );
        let hits: Vec<_> = (0..6).map(|r| menu.selection_at(2, r, 80, 10)).collect();
        assert_eq!(hits, vec![None, None, Some(0), Some(1), None, Some(2)]);

        // Left border (`col = 0`), right list border / seam, and beside preview pane reject clicks.
        let layout = menu.plan_layout(80, 10);
        let seam_col = coord(layout.left + layout.list_inner + 1);
        assert_eq!(menu.selection_at(0, 2, 80, 10), None);
        assert_eq!(menu.selection_at(seam_col, 2, 80, 10), None);
        assert_eq!(menu.selection_at(seam_col + 2, 2, 80, 10), None);

        menu.set_selection(0);
        assert!(!menu.can_accept_selection());
        menu.replace_in_buffer(&mut editor);
        assert_eq!(editor.get_buffer(), "-");

        menu.set_selection(1);
        menu.width = 34;
        menu.available_rows = 12;
        menu.sync_state();
        let stacked = menu.menu_string(12, false);
        assert!(
            !stacked.lines().next().unwrap().contains('┬')
                && stacked.contains("git commit -m <msg>"),
            "{stacked}"
        );
        assert!(stacked.lines().all(|l| l.width() < 34), "{stacked}");

        // Clicks on stacked preview rows (below the list's bottom border) must return `None`.
        let stacked_layout = menu.plan_layout(34, 12);
        let list_bottom_row = coord(stacked_layout.visible.len() + 1);
        assert_eq!(menu.selection_at(2, list_bottom_row, 34, 12), None);
        assert_eq!(menu.selection_at(2, list_bottom_row + 1, 34, 12), None);
        assert_eq!(menu.selection_at(2, list_bottom_row + 2, 34, 12), None);
    }

    #[test]
    fn rapid_phase_transitions_pending_stale_disabled_and_empty() {
        let mut menu = PanelMenu::default()
            .with_max_rows(8)
            .with_delegate(Box::new(TestDelegate));
        menu.width = 50;
        menu.available_rows = 8;
        let mut editor = editor_with("ca", 2);
        menu.menu_event(MenuEvent::Activate(false));
        menu.state.reload = None;

        // 1. Pending
        menu.update_values(&mut editor, &mut FixedResult(CompletionResult::Pending));
        assert!(menu.is_visible() && menu.results_are_provisional());
        assert_eq!(menu.rows_model(), vec![PanelRow::Loading]);
        assert!(menu.menu_string(8, false).contains("⟳ loading…"));
        assert!(!menu.can_accept_selection());
        assert!(!menu.can_partially_complete(
            true,
            &mut editor,
            &mut FixedResult(CompletionResult::Pending),
        ));

        // 2. Stale(origin mismatch)
        let sug_mismatch = Suggestion {
            value: "cargo_super_extra_long_subcommand_name".into(),
            match_indices: Some(vec![0, 1, 25, 26, 27]),
            span: Span::new(0, 1),
            ..Default::default()
        };
        let stale_mismatch = CompletionResult::Stale {
            suggestions: vec![sug_mismatch].into(),
            origin: CompletionOrigin::new("c", 1),
            partial: None,
        };
        menu.width = 30;
        menu.update_values(&mut editor, &mut FixedResult(stale_mismatch.clone()));
        assert!(menu.results_are_provisional());
        let ansi_drawn = menu.menu_string(6, true);
        let plain_drawn = strip_ansi_escapes::strip_str(&ansi_drawn);
        assert!(
            plain_drawn.contains("...") && !ansi_drawn.contains("\x1b[4m..."),
            "{ansi_drawn:?}"
        );
        assert!(
            plain_drawn.lines().next_back().unwrap().contains('…'),
            "{plain_drawn}"
        );
        menu.replace_in_buffer(&mut editor);
        assert_eq!(editor.get_buffer(), "ca");

        // 3. Stale(origin match): the prefix the choices share is inserted, as of a final
        // answer, but they are not kept over it, and none of them is accepted.
        let stale_match = CompletionResult::Stale {
            suggestions: vec![
                Suggestion {
                    value: "cargo-build".into(),
                    span: Span::new(0, 2),
                    ..Default::default()
                },
                Suggestion {
                    value: "cargo-bench".into(),
                    span: Span::new(0, 2),
                    ..Default::default()
                },
            ]
            .into(),
            origin: CompletionOrigin::new("ca", 2),
            partial: None,
        };
        menu.update_values(&mut editor, &mut FixedResult(stale_match.clone()));
        assert!(menu.results_are_provisional());
        assert!(menu.can_partially_complete(true, &mut editor, &mut FixedResult(stale_match)));
        assert_eq!(editor.get_buffer(), "cargo-b");
        menu.replace_in_buffer(&mut editor);
        assert_eq!(editor.get_buffer(), "cargo-b");
        editor = editor_with("ca", 2);

        // 4. Fresh(all disabled): authoritative, yet neither quick, partial, nor Enter may splice!
        let all_disabled = CompletionResult::fresh(vec![
            described(
                Suggestion {
                    value: "cargo-a".into(),
                    span: Span::new(0, 2),
                    ..Default::default()
                },
                ItemDetail("Blocked", "", "", Some("rule A"), &["Preview A"]),
            ),
            described(
                Suggestion {
                    value: "cargo-b".into(),
                    span: Span::new(0, 2),
                    ..Default::default()
                },
                ItemDetail("Blocked", "", "", Some("rule B"), &["Preview B"]),
            ),
        ]);
        menu.width = 60;
        menu.update_values(&mut editor, &mut FixedResult(all_disabled.clone()));
        assert!(!menu.results_are_provisional());
        assert!(!menu.can_accept_selection());
        assert!(!menu.can_partially_complete(true, &mut editor, &mut FixedResult(all_disabled)));
        menu.replace_in_buffer(&mut editor);
        assert_eq!(editor.get_buffer(), "ca");
        assert!(!menu.menu_string(8, false).contains('…'));

        // 5. Fresh(empty): clears stale preview and leaves the screen.
        menu.update_values(
            &mut editor,
            &mut FixedResult(CompletionResult::fresh(Vec::<Suggestion>::new())),
        );
        assert!(!menu.results_are_provisional());
        assert!(menu.rows_model().is_empty());
        assert!(menu.preview().is_none());
        assert!(menu.is_active() && !menu.is_visible());
    }

    #[test]
    fn multibyte_cjk_emoji_sgr_and_control_truncation_without_broken_csi() {
        let items = vec![
            Suggestion {
                value: "日本語👩‍💻\tテスト\n行".into(),
                display_override: Some(
                    "\x1b[32m日本語\x1b[0m👩‍💻\t\x1b[1;34mテスト\n行\x1b[2K\u{9b}31m\x07\x1b[0m"
                        .into(),
                ),
                description: Some("説明\t\x07\x1b[2K\u{9b}Z\n二行目".into()),
                match_indices: Some(vec![0, 3, 5, 9]),
                span: Span::new(0, 0),
                ..Default::default()
            },
            Suggestion {
                value: "plain_fallback_日本語_👩‍💻".into(),
                span: Span::new(0, 3),
                ..Default::default()
            },
        ];

        let mut menu = PanelMenu::default().with_max_rows(8).with_numbers(true);
        let mut editor = editor_with("日本語", 9);
        menu.menu_event(MenuEvent::Activate(false));
        menu.state.reload = None;
        menu.update_values(
            &mut editor,
            &mut FixedResult(CompletionResult::fresh(items)),
        );

        for width in 1..=60u16 {
            menu.width = width;
            menu.available_rows = 8;
            menu.sync_state();
            for ansi in [false, true] {
                let out = menu.menu_string(8, ansi);
                assert!(
                    !out.contains("\x1b[2K"),
                    "raw CSI leaked at width={width}: {out:?}"
                );
                assert!(
                    !out.contains('\u{9b}'),
                    "raw C1 leaked at width={width}: {out:?}"
                );
                assert!(
                    !out.contains('\x07'),
                    "raw BEL leaked at width={width}: {out:?}"
                );
                assert!(
                    !out.contains('\t'),
                    "raw TAB leaked at width={width}: {out:?}"
                );
                for line in out.lines() {
                    // Verify every ESC in ANSI output starts a complete SGR sequence.
                    let mut rest = line;
                    while let Some(pos) = rest.find('\x1b') {
                        assert!(
                            ansi,
                            "plain output must contain no ESC at width={width}: {line:?}"
                        );
                        let len = sgr_len(&rest[pos..]).unwrap_or_else(|| {
                            panic!("broken CSI sequence at width={width}: {line:?}")
                        });
                        rest = &rest[pos + len..];
                    }
                    let lw = line_width(line);
                    if width == 1 {
                        assert!(lw <= 1, "overflow on 1-col terminal: lw={lw} line={line:?}");
                    } else {
                        assert!(
                            lw < usize::from(width),
                            "overflow at width={width} (ansi={ansi}): lw={lw} line={line:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn ultra_narrow_and_single_row_terminals_never_exceed_bounds() {
        let items: Vec<Suggestion> = WORDS
            .iter()
            .enumerate()
            .map(|(i, w)| {
                described(
                    Suggestion {
                        value: (*w).into(),
                        description: Some(format!("detail description {w}")),
                        span: Span::new(3, 4),
                        ..Default::default()
                    },
                    ItemDetail(
                        if i < 3 { "Group One" } else { "Group Two" },
                        "string",
                        "↻",
                        (i == 0).then_some("blocked by flag"),
                        &["preview line 1", "preview line 2", "preview line 3"],
                    ),
                )
            })
            .collect();

        let mut menu = PanelMenu::default()
            .with_max_rows(10)
            .with_numbers(true)
            .with_delegate(Box::new(TestDelegate));
        let mut editor = editor_with("cd a", 4);
        menu.menu_event(MenuEvent::Activate(false));
        menu.state.reload = None;
        menu.update_values(
            &mut editor,
            &mut FixedResult(CompletionResult::fresh(items)),
        );
        menu.set_cursor_pos((80, 0));

        for width in [
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 25, 34, 60, 120,
        ] {
            for rows in [1, 2, 3, 4, 5, 6, 8, 12, 30] {
                menu.width = width;
                menu.available_rows = rows;
                menu.sync_state();

                let layout = menu.plan_layout(width, rows);
                let bound = usize::from(width);
                assert!(
                    layout.left + layout.total_width() <= bound,
                    "layout overflow at {width}x{rows}: left={} total={}",
                    layout.left,
                    layout.total_width()
                );
                if let MenuPlacement::Anchored { column, width: w } = menu.placement(true) {
                    assert!(
                        usize::from(column) + usize::from(w) <= bound,
                        "placement overflow at {width}x{rows}: col={column} w={w}"
                    );
                }

                for ansi in [false, true] {
                    let drawn = menu.menu_string(rows, ansi);
                    let lines: Vec<&str> = drawn.lines().collect();
                    assert!(
                        lines.len() <= usize::from(rows),
                        "too many rows at {width}x{rows}: {}",
                        lines.len()
                    );
                    for line in lines {
                        let lw = line_width(line);
                        if width == 1 {
                            assert!(lw <= 1, "1-col overflow at 1x{rows}: {line:?}");
                        } else {
                            assert!(
                                lw < bound,
                                "width overflow at {width}x{rows} (ansi={ansi}): {lw} {line:?}"
                            );
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn step_page_and_sync_skip_disabled_rows_and_terminate_when_all_disabled() {
        let items: Vec<Suggestion> = [
            ("--alpha", Some("blocked 0")),
            ("--bravo", None),
            ("--charlie", Some("blocked 2")),
            ("--delta", None),
            ("--echo", Some("blocked 4")),
        ]
        .into_iter()
        .map(|(val, blocked)| {
            described(
                Suggestion {
                    value: val.into(),
                    span: Span::new(0, 2),
                    ..Default::default()
                },
                ItemDetail("Flags", "switch", "", blocked, &[]),
            )
        })
        .collect();

        let mut menu = PanelMenu::default()
            .with_max_rows(5)
            .with_delegate(Box::new(TestDelegate));
        menu.width = 60;
        menu.available_rows = 5;
        let mut editor = editor_with("--", 2);
        menu.menu_event(MenuEvent::Activate(false));
        menu.state.reload = None;
        menu.apply_event(
            MenuEvent::Activate(false),
            &mut editor,
            &mut FixedResult(CompletionResult::fresh(items)),
        );

        // Initial activation skips disabled index 0 and selects index 1 (`--bravo`).
        assert_eq!(menu.state.selected, 1);

        // Stepping forward skips disabled index 2 -> lands on 3, then wraps past 4 & 0 -> 1.
        menu.apply_nav(MenuEvent::NextElement);
        assert_eq!(menu.state.selected, 3);
        menu.apply_nav(MenuEvent::MoveDown);
        assert_eq!(menu.state.selected, 1);

        // Stepping backward from index 1 skips disabled 0 and 4 -> wraps to index 3 (`--delta`).
        menu.apply_nav(MenuEvent::PreviousElement);
        assert_eq!(menu.state.selected, 3);
        menu.apply_nav(MenuEvent::MoveUp);
        assert_eq!(menu.state.selected, 1);

        // Paging down/up lands on enabled rows rather than stranding on disabled index 4 or 0.
        menu.apply_nav(MenuEvent::NextPage);
        assert_eq!(menu.state.selected, 3);
        menu.apply_nav(MenuEvent::PreviousPage);
        assert_eq!(menu.state.selected, 1);

        // Mouse selection (`set_selection`) may still inspect a disabled row without jumping away.
        menu.set_selection(0);
        assert_eq!(menu.state.selected, 0);
        assert!(!menu.can_accept_selection());

        // `reload(true, ...)` after `quick_completions` ran `update_values` preserves `!N`.
        let mut ed_sel = editor_with("--!3", 4);
        menu.update_values(
            &mut ed_sel,
            &mut Words(&["--one", "--two", "--three", "--four"]),
        );
        assert_eq!(menu.state.selected, 3);
        menu.reload(
            true,
            &mut ed_sel,
            &mut Words(&["--one", "--two", "--three", "--four"]),
        );
        assert_eq!(menu.state.selected, 3);

        // When ALL items are disabled, `step(±1)` wraps cleanly without infinite-looping.
        let all_blocked: Vec<Suggestion> = ["a", "b", "c"]
            .into_iter()
            .map(|val| {
                described(
                    Suggestion {
                        value: val.into(),
                        span: Span::new(0, 0),
                        ..Default::default()
                    },
                    ItemDetail("Blocked", "", "", Some("nope"), &[]),
                )
            })
            .collect();
        menu.update_values(
            &mut editor,
            &mut FixedResult(CompletionResult::fresh(all_blocked)),
        );
        assert_eq!(menu.state.selected, 0);
        menu.apply_nav(MenuEvent::NextElement);
        assert_eq!(menu.state.selected, 1);
        menu.apply_nav(MenuEvent::PreviousElement);
        assert_eq!(menu.state.selected, 0);
    }

    #[test]
    fn sanitize_virtual_text_aligns_borders_across_tabs_cjk_ligatures_and_zero_width() {
        let items = vec![
            described(
                Suggestion {
                    value: "\t\t日本語_لا_tabbed".into(),
                    description: Some("\u{0301}\u{202e}説明\t一行\r\n二行\x1b[33m色".into()),
                    span: Span::new(0, 0),
                    ..Default::default()
                },
                ItemDetail(
                    "\u{fe0f}見出し\tグループ\r\n一",
                    "\t型\u{202e}名",
                    "\x1b[36m↻\t印",
                    None,
                    &[
                        "\tlet msg = \"日本語\r\nテスト\";",
                        "\u{0301}\u{fe0f}\x1b[31mلا_unclosed_sgr\t\x07",
                    ],
                ),
            ),
            described(
                Suggestion {
                    value: "second_日本語".into(),
                    span: Span::new(0, 0),
                    ..Default::default()
                },
                ItemDetail(
                    "\u{fe0f}見出し\tグループ\r\n一",
                    "string",
                    "≈",
                    Some("\t競合\r\nフラグ\u{202e}"),
                    &["blocked preview"],
                ),
            ),
        ];

        let mut menu = PanelMenu::default()
            .with_max_rows(10)
            .with_delegate(Box::new(TestDelegate));
        let mut editor = editor_with("", 0);
        menu.menu_event(MenuEvent::Activate(false));
        menu.state.reload = None;
        menu.update_values(
            &mut editor,
            &mut FixedResult(CompletionResult::fresh(items)),
        );

        // Wide enough terminal should NOT needlessly truncate `\t\t日本語_لا_tabbed`.
        menu.width = 90;
        menu.available_rows = 10;
        menu.sync_state();
        let wide_plain = menu.menu_string(10, false);
        assert!(
            wide_plain.contains("  日本語_لا_tabbed"),
            "tabs in value should be measured as spaces, not 0-width: {wide_plain}"
        );

        // Every framed width (including odd CJK column boundaries) must keep every row of a
        // framed block at the exact same column width and free of raw tabs/BiDi/controls.
        for width in 10..=85u16 {
            menu.width = width;
            menu.available_rows = 10;
            menu.sync_state();
            for ansi in [false, true] {
                let out = menu.menu_string(10, ansi);
                assert!(!out.contains('\t'), "tab leaked at width={width}");
                assert!(!out.contains('\r'), "CR leaked at width={width}");
                assert!(
                    !out.contains('\u{202e}'),
                    "BiDi RLO leaked at width={width}"
                );
                let widths: Vec<usize> = out.lines().map(sgr_grapheme_width).collect();
                assert!(!widths.is_empty());
                let layout = menu.plan_layout(width, 10);
                let expected = [layout.total_width(), layout.list_width()];
                for (row_i, &rw) in widths.iter().enumerate() {
                    assert!(
                        expected.contains(&rw),
                        "border misalignment on row {row_i} (got {rw}, expected {expected:?}) at width={width} (ansi={ansi}):\n{out}"
                    );
                    assert!(rw < usize::from(width));
                }
            }
        }
    }
}
