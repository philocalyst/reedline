// Create a reedline instance with a rich framed PanelMenu, whose suggestions
// carry their group, detail columns and disabled reason, and a PanelDelegate
// that previews the selected one:
// cargo run --example panel_menu
//
// Type "g" or "-" and press [Tab] to open the framed panel under the word.
// [Tab] and arrow keys move the selection, [Enter] accepts enabled items (and
// skips rule-blocked items), clicking a row selects it, and `!N` after the word
// picks row N directly.

use reedline::{
    default_emacs_keybindings, Completer, CompletionResult, DefaultPrompt, Emacs, KeyCode,
    KeyModifiers, MenuBuilder, MouseClickMode, PanelDelegate, PanelMenu, PanelPreview, Reedline,
    ReedlineEvent, ReedlineMenu, Signal, Span, Suggestion,
};
use std::io;

#[derive(Clone)]
struct ItemMeta {
    group: &'static str,
    detail: &'static str,
    origin_mark: &'static str,
    blocked: Option<&'static str>,
    preview: &'static [&'static str],
}

struct DemoCompleter;

impl Completer for DemoCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        let before = &line[..pos];
        let start = before.rfind(' ').map_or(0, |space| space + 1);
        let prefix = &before[start..];

        let catalog: &[(&str, &str, ItemMeta)] = &[
            (
                "git status",
                "Show working tree status",
                ItemMeta {
                    group: "Commands",
                    detail: "builtin",
                    origin_mark: "",
                    blocked: None,
                    preview: &["Usage: git status [options]", "Example: git status -sb"],
                },
            ),
            (
                "git switch",
                "Switch branches",
                ItemMeta {
                    group: "Commands",
                    detail: "alias",
                    origin_mark: "↻",
                    blocked: None,
                    preview: &["Usage: git switch <branch>", "Example: git switch -c feat"],
                },
            ),
            (
                "--force",
                "Force overwrite of local changes",
                ItemMeta {
                    group: "Flags",
                    detail: "switch",
                    origin_mark: "",
                    blocked: Some("blocked in safe mode"),
                    preview: &["Disabled by repository safety policy"],
                },
            ),
            (
                "--short",
                "Give output in the short-format",
                ItemMeta {
                    group: "Flags",
                    detail: "switch",
                    origin_mark: "≈",
                    blocked: None,
                    preview: &[
                        "Usage: git status --short",
                        "Outputs compact two-letter status",
                    ],
                },
            ),
        ];

        let items: Vec<Suggestion> = catalog
            .iter()
            .filter(|(val, _, _)| val.starts_with(prefix))
            .map(|(val, desc, meta)| {
                let mut details = vec![meta.detail.to_string()];
                if !meta.origin_mark.is_empty() {
                    details.push(meta.origin_mark.to_string());
                }
                Suggestion {
                    value: (*val).to_string(),
                    description: Some((*desc).to_string()),
                    span: Span::new(start, pos),
                    group: Some(meta.group.to_string()),
                    details,
                    disabled: meta.blocked.map(str::to_string),
                    ..Suggestion::default()
                }
                .with_data(meta.clone())
            })
            .collect();

        CompletionResult::fresh(items)
    }
}

struct DemoDelegate;

impl PanelDelegate for DemoDelegate {
    fn preview(
        &mut self,
        suggestion: &Suggestion,
        _max_cols: u16,
        _max_rows: u16,
    ) -> Option<PanelPreview> {
        let m = suggestion.data_ref::<ItemMeta>()?;
        let lines: Vec<String> = m.preview.iter().map(|s| (*s).to_string()).collect();
        (!lines.is_empty()).then(|| lines.into())
    }
}

fn main() -> io::Result<()> {
    let mut keybindings = default_emacs_keybindings();
    keybindings.add_binding(
        KeyModifiers::NONE,
        KeyCode::Tab,
        ReedlineEvent::UntilFound(vec![
            ReedlineEvent::Menu("completion_menu".to_string()),
            ReedlineEvent::MenuNext,
        ]),
    );

    let panel = PanelMenu::default()
        .with_name("completion_menu")
        .with_max_rows(10)
        .with_numbers(true)
        .with_delegate(Box::new(DemoDelegate));

    let mut line_editor = Reedline::create()
        .with_frame_painter(true)
        .with_completer(Box::new(DemoCompleter))
        .with_menu(ReedlineMenu::EngineCompleter(Box::new(panel)))
        .with_quick_completions(false)
        .with_partial_completions(false)
        .with_mouse_click(MouseClickMode::Enabled)
        .with_edit_mode(Box::new(Emacs::new(keybindings)));
    let prompt = DefaultPrompt::default();

    loop {
        match line_editor.read_line(&prompt)? {
            Signal::Success(buffer) => println!("We processed: {buffer}"),
            Signal::CtrlD | Signal::CtrlC(_) => {
                println!("\nAborted!");
                break Ok(());
            }
            _ => {}
        }
    }
}
