//! A pane's program by its words: the command that starts it, its file's
//! name, and which programs are shells. What a program is called differs on
//! Windows (`claude.exe`, `claude.cmd`), and so does how it starts.

use portable_pty::CommandBuilder;
use std::ffi::OsString;

/// Programs that are a shell, by their file's name.
pub(crate) const SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "mksh",
    "oksh",
    "yash",
    "ash",
    "tcsh",
    "csh",
    "nu",
    "elvish",
    "xonsh",
    "pwsh",
    "powershell",
    "cmd",
];

/// A program's file without its folder, and without Windows' `.exe`.
pub(crate) fn file(argv0: &str) -> &str {
    let base = argv0
        .rsplit(std::path::is_separator)
        .next()
        .unwrap_or(argv0);
    match base.len().checked_sub(4) {
        // A program's file on Windows.
        Some(at) if base.is_char_boundary(at) && base[at..].eq_ignore_ascii_case(".exe") => {
            &base[..at]
        }
        _ => base,
    }
}

/// The command that starts a program by its words.
#[cfg(unix)]
pub(super) fn command(argv: Vec<String>) -> CommandBuilder {
    CommandBuilder::from_argv(argv.into_iter().map(OsString::from).collect())
}

/// Windows has no `env`, whose `NAME=value`s before a program are set here,
/// and starts a script (npm's `claude.cmd`) only through a shell.
#[cfg(windows)]
pub(super) fn command(mut argv: Vec<String>) -> CommandBuilder {
    let mut set = Vec::new();
    if argv.first().is_some_and(|a| a == "env") {
        let at = argv.iter().skip(1).take_while(|a| a.contains('=')).count();
        set = argv.drain(..=at).skip(1).collect();
    }
    if let Some(found) = argv.first().and_then(|a| crate::util::which(a)) {
        let script =
            |e: &std::ffi::OsStr| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat");
        if found.extension().is_some_and(script) {
            // `cmd` would read an argument's `&` as another command's
            // start; PowerShell runs the script npm writes for it.
            argv = crate::pwsh::only("\"$@\"", &argv);
        } else {
            argv[0] = found.to_string_lossy().into_owned();
        }
    }
    let mut command = CommandBuilder::from_argv(argv.into_iter().map(OsString::from).collect());
    for (name, value) in set.iter().filter_map(|s| s.split_once('=')) {
        command.env(name, value);
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_called_by_its_file_s_name() {
        assert_eq!(file("/usr/bin/vim"), "vim");
        assert_eq!(file("claude.EXE"), "claude");
        assert_eq!(file("é.exe"), "é");
        assert_eq!(file(".x"), ".x");
        #[cfg(windows)]
        assert_eq!(file(r"C:\bin/nvim.exe"), "nvim");
    }

    #[cfg(windows)]
    #[test]
    fn env_s_values_are_set_and_its_program_started() {
        let words = ["env", "A=1", "B=x=y", "cmd", "/c", "C=2"];
        let command = command(words.iter().map(|w| w.to_string()).collect());
        assert_eq!(command.get_env("A"), Some("1".as_ref()));
        assert_eq!(command.get_env("B"), Some("x=y".as_ref()));
        let argv = command.get_argv();
        assert!(file(&argv[0].to_string_lossy()).eq_ignore_ascii_case("cmd"));
        assert_eq!(argv[1..], ["/c", "C=2"]);
    }
}
