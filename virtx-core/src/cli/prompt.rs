//! Asking before what cannot be undone.

use std::ffi::OsString;
use std::io::IsTerminal as _;

use anyhow::Context as _;

/// Ask on stderr and read the answer from stdin: `y` is yes, and anything else, or no answer
/// at all, is no.
pub(crate) fn confirm(question: &str) -> anyhow::Result<bool> {
    eprint!("{question} [y/N] ");
    let mut answer = String::new();
    let read = std::io::stdin()
        .read_line(&mut answer)
        .context("reading an answer")?;
    // An answer that is not typed, or none at all, leaves the prompt's line open.
    if read == 0 || !std::io::stdin().is_terminal() {
        eprintln!();
    }
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

/// `text` in bold when `on`, for a terminal that shows it: not through a pipe, and not where
/// [`no_color`] asks for no styling.
pub(crate) fn emphasis(text: &str, on: bool) -> String {
    let shown = std::io::stderr().is_terminal() && !no_color(std::env::var_os("NO_COLOR"));
    if on && shown {
        format!("\x1b[1m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

/// Whether a `NO_COLOR` of `value` asks for no styling: set to anything but an empty string,
/// as no-color.org has it and as clap reads it for the help and usage errors.
fn no_color(value: Option<OsString>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_color_asks_for_no_styling_when_it_is_set_and_not_empty() {
        assert!(!no_color(None));
        assert!(!no_color(Some("".into())));
        assert!(no_color(Some("1".into())));
        assert!(no_color(Some("0".into())));
    }
}
