use anyhow::{Context, Result};
use std::path::Path;
use std::process::Command;

#[cfg(windows)]
const DEFAULT_EDITORS: &[&str] = &["notepad"];
#[cfg(not(windows))]
const DEFAULT_EDITORS: &[&str] = &["nano", "vim", "vi"];

/// Finds the command that edits a text: the configured one, `VISUAL`,
/// `EDITOR`, then the first installed default of the platform.
pub(super) fn text_editor(
    configured: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
    is_installed: impl Fn(&str) -> bool,
) -> Result<String> {
    let is_set = |command: &String| !command.trim().is_empty();
    configured
        .map(str::to_string)
        .filter(is_set)
        .or_else(|| env("VISUAL").filter(is_set))
        .or_else(|| env("EDITOR").filter(is_set))
        .or_else(|| {
            let mut defaults = DEFAULT_EDITORS.iter();
            defaults
                .find(|name| is_installed(name))
                .map(|n| n.to_string())
        })
        .context(
            "no text editor was found; set `text_editor` under [edit] in \
             ttfm.toml, or the VISUAL or EDITOR environment variable",
        )
}

pub(super) fn is_installed(name: &str) -> bool {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| dir.join(&file).is_file())
    })
}

// The command may hold options and quotes, so a shell splits it.
#[cfg(not(windows))]
fn command_for(command: &str, file: &Path) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c")
        .arg(format!("{command} \"$@\""))
        .arg(command)
        .arg(file);
    c
}

#[cfg(windows)]
fn command_for(command: &str, file: &Path) -> Command {
    let mut words = split_quoted(command).into_iter();
    let mut c = Command::new(words.next().unwrap_or_default());
    c.args(words).arg(file);
    c
}

#[cfg(any(windows, test))]
fn split_quoted(command: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let (mut is_quoted, mut is_open) = (false, false);
    for c in command.chars() {
        if c == '"' {
            is_quoted = !is_quoted;
        }
        if c.is_whitespace() && !is_quoted {
            is_open = false;
            continue;
        }
        if !is_open {
            words.push(String::new());
            is_open = true;
        }
        if let (Some(word), false) = (words.last_mut(), c == '"') {
            word.push(c);
        }
    }
    words
}

/// Waits for the editor and returns whether it exited successfully.
pub(super) fn run(command: &str, file: &Path) -> Result<bool> {
    let status = command_for(command, file)
        .status()
        .with_context(|| format!("cannot start the editor `{command}`"))?;
    Ok(status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_editor_that_is_set_wins() {
        let pick = |configured: Option<&str>, set: &[(&str, &str)]| {
            let env = |name: &str| {
                let found = set.iter().find(|(n, _)| *n == name);
                found.map(|(_, v)| v.to_string())
            };
            text_editor(configured, env, |n| set.contains(&("installed", n)))
                .map_err(|e| e.to_string())
        };
        let both = [("VISUAL", "code -w"), ("EDITOR", "ed")];
        assert_eq!(pick(Some("hx"), &both).unwrap(), "hx");
        assert_eq!(pick(Some(" "), &both).unwrap(), "code -w");
        assert_eq!(pick(None, &both).unwrap(), "code -w");
        assert_eq!(
            pick(None, &[("VISUAL", ""), ("EDITOR", "ed")]).unwrap(),
            "ed"
        );
        let last = *DEFAULT_EDITORS.last().unwrap();
        assert_eq!(pick(None, &[("installed", last)]).unwrap(), last);
        let err = pick(None, &[]).unwrap_err();
        assert!(err.contains("text_editor") && err.contains("EDITOR"));
    }

    #[test]
    fn a_command_is_split_outside_of_quotes() {
        assert_eq!(
            split_quoted(r#""C:\Program Files\x.exe"  -n "a b"c"#),
            [r"C:\Program Files\x.exe", "-n", "a bc"]
        );
        assert!(split_quoted("  ").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn an_editor_gets_its_options_and_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a b.txt");
        std::fs::write(&file, "x").unwrap();
        assert!(run("sed -i -e 's/x/new text/'", &file).unwrap());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new text");
        assert!(!run("false", &file).unwrap());
        assert!(!run("no-such-editor-for-ttfm 2>/dev/null", &file).unwrap());
    }
}
