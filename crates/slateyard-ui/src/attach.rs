//! Attach helpers: render the runner's attach command and hand it to the user's terminal.
//!
//! The UI never embeds a terminal emulator. It shows the exact command (for example,
//! `tmux -L slateyard attach-session -t ...`), can launch it in `$TERMINAL`, and can copy it
//! with the platform clipboard tool.

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use slateyard_model::AttachSpec;

/// Quote one shell word so it can be pasted into a POSIX shell unchanged.
#[must_use]
pub fn shell_quote(word: &str) -> String {
    let safe = !word.is_empty()
        && word.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '-' | '_' | '.' | '/' | ':' | '%' | '=' | '@' | ',' | '+')
        });
    if safe {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// Render an attach spec as one copy-pasteable shell command line.
#[must_use]
pub fn command_line(spec: &AttachSpec) -> String {
    std::iter::once(spec.program.as_str())
        .chain(spec.args.iter().map(String::as_str))
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build the argv that opens `spec` in `terminal` (a `$TERMINAL` value, which may carry flags).
///
/// Returns `None` when `terminal` is blank.
#[must_use]
pub fn terminal_argv(terminal: &str, spec: &AttachSpec) -> Option<Vec<OsString>> {
    let mut words = terminal.split_whitespace();
    let program = words.next()?;
    let mut argv: Vec<OsString> = std::iter::once(program)
        .chain(words)
        .map(OsString::from)
        .collect();
    let name = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    match name {
        // These terminals take the command as trailing arguments.
        "foot" | "kitty" => {}
        "wezterm" => argv.extend(["start", "--"].map(OsString::from)),
        "gnome-terminal" | "kgx" => argv.push(OsString::from("--")),
        _ => argv.push(OsString::from("-e")),
    }
    argv.push(OsString::from(&spec.program));
    argv.extend(spec.args.iter().map(OsString::from));
    Some(argv)
}

/// Launch the attach command in the user's `$TERMINAL`, detached from the UI process.
///
/// # Errors
/// Returns a human-readable message when `$TERMINAL` is unset or the terminal cannot start.
pub fn launch_in_terminal(spec: &AttachSpec) -> Result<String, String> {
    let terminal = std::env::var("TERMINAL").unwrap_or_default();
    let argv = terminal_argv(&terminal, spec)
        .ok_or_else(|| "Set $TERMINAL to open sessions, or copy the command.".to_owned())?;
    let mut parts = argv.into_iter();
    let program = parts
        .next()
        .ok_or_else(|| "Set $TERMINAL to open sessions, or copy the command.".to_owned())?;
    let mut child = Command::new(&program)
        .args(parts)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Cannot start {}: {error}", program.to_string_lossy()))?;
    // Reap the terminal when it exits so it never lingers as a zombie.
    std::thread::spawn(move || drop(child.wait()));
    Ok(format!("Opened in {}.", program.to_string_lossy()))
}

/// Programs that open a URL in the user's browser, tried in order.
const URL_OPENERS: &[&str] = &["xdg-open", "open"];

/// Whether `url` is a web link the UI may hand to the system opener.
#[must_use]
pub fn is_web_link(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Open a web link (such as a T3 Code thread) in the user's browser, detached from the UI.
///
/// # Errors
/// Returns a message for anything but an `http(s)` URL, or when no opener could start.
pub fn open_link(url: &str) -> Result<String, String> {
    if !is_web_link(url) {
        return Err("Only http(s) links can be opened.".to_owned());
    }
    for program in URL_OPENERS {
        let Ok(mut child) = Command::new(program)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        // Reap the opener when it exits so it never lingers as a zombie.
        std::thread::spawn(move || drop(child.wait()));
        return Ok(format!("Opened with {program}."));
    }
    Err("No link opener found (xdg-open or open). Copy the link instead.".to_owned())
}

/// Clipboard programs tried in order, as `(program, args)`.
const CLIPBOARD_TOOLS: &[(&str, &[&str])] = &[
    ("wl-copy", &[]),
    ("xclip", &["-selection", "clipboard"]),
    ("xsel", &["--clipboard", "--input"]),
    ("pbcopy", &[]),
];

/// Copy `text` to the system clipboard with the first available clipboard tool.
///
/// # Errors
/// Returns a message when no clipboard tool is installed or every tool failed.
pub fn copy_to_clipboard(text: &str) -> Result<String, String> {
    for (program, args) in CLIPBOARD_TOOLS {
        let Ok(mut child) = Command::new(program)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let written = child
            .stdin
            .take()
            .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        let succeeded = child.wait().is_ok_and(|status| status.success());
        if written && succeeded {
            return Ok(format!("Copied with {program}."));
        }
    }
    Err(
        "No clipboard tool found (wl-copy, xclip, xsel, or pbcopy). Select the command to copy it."
            .to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_web_links_are_opened() {
        assert!(is_web_link("https://app.t3.codes/threads/env/thread-1"));
        assert!(is_web_link("http://localhost:3773/threads/x"));
        assert!(!is_web_link("file:///etc/passwd"));
        assert!(!is_web_link("--help"));
        assert!(!is_web_link("https://a b"));
        assert!(open_link("javascript:alert(1)").is_err());
    }

    fn tmux_spec() -> AttachSpec {
        AttachSpec {
            program: "tmux".to_owned(),
            args: vec![
                "-L".to_owned(),
                "slateyard".to_owned(),
                "attach-session".to_owned(),
                "-t".to_owned(),
                "sy-42 x".to_owned(),
            ],
        }
    }

    #[test]
    fn command_line_quotes_only_when_needed() {
        assert_eq!(
            command_line(&tmux_spec()),
            "tmux -L slateyard attach-session -t 'sy-42 x'"
        );
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn terminal_argv_respects_terminal_conventions() {
        let spec = tmux_spec();
        let alacritty = terminal_argv("alacritty", &spec).unwrap();
        assert_eq!(alacritty.get(1).unwrap(), "-e");
        let foot = terminal_argv("/usr/bin/foot", &spec).unwrap();
        assert_eq!(foot.get(1).unwrap(), "tmux");
        let wezterm = terminal_argv("wezterm --config x", &spec).unwrap();
        assert_eq!(
            wezterm.iter().take(5).collect::<Vec<_>>(),
            ["wezterm", "--config", "x", "start", "--"]
        );
        assert!(terminal_argv("  ", &spec).is_none());
    }
}
