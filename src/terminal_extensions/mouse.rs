#[cfg(windows)]
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use std::io::{self, IsTerminal, Write};

/// Asks the terminal to report the mouse while a menu is open, for the wheel to scroll it.
///
/// Only presses, releases and the wheel are reported: motion would flood the editor with events.
/// The rest of the time nothing is, and the terminal's own selection of text works. Dropping the
/// guard ends it too, so that an unwinding panic leaves the terminal as it was found.
#[derive(Default)]
pub(crate) struct MouseGuard {
    active: bool,
}

impl MouseGuard {
    /// Turns reporting on or off. The terminal is written to, on the stream the painter draws
    /// to, only when that changes it, and never by a test.
    pub(crate) fn set(&mut self, on: bool) {
        if std::mem::replace(&mut self.active, on) != on && !cfg!(test) {
            let mut stream = io::stderr();
            if stream.is_terminal() {
                let _ = report(&mut stream, on);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn is_on(&self) -> bool {
        self.active
    }
}

impl Drop for MouseGuard {
    fn drop(&mut self) {
        self.set(false);
    }
}

#[cfg(not(windows))]
fn report(out: &mut impl Write, on: bool) -> io::Result<()> {
    // 1000 reports presses and the wheel, 1006 in a form that has no limit of columns.
    let modes = if on {
        "\x1b[?1000h\x1b[?1006h"
    } else {
        "\x1b[?1006l\x1b[?1000l"
    };
    out.write_all(modes.as_bytes())?;
    out.flush()
}

#[cfg(windows)]
fn report(out: &mut impl Write, on: bool) -> io::Result<()> {
    if on {
        crossterm::execute!(out, EnableMouseCapture)
    } else {
        crossterm::execute!(out, DisableMouseCapture)
    }
}
