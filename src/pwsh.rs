//! PowerShell, the shell a pane has on Windows: its command lines as
//! `worktree.rs` writes zsh's and bash's. A tab that starts work runs one
//! line in it and stays at its prompt; the arguments are quoted into that
//! line, since PowerShell's `-Command` takes words after it as more of the
//! line rather than as arguments of its own.
//!
//! PowerShell 7 (`pwsh`) hands a program its arguments as they are; the
//! Windows PowerShell every Windows has loses the double quotes in them
//! unless each has a backslash before it, which Claude's settings, JSON,
//! need. What is written for another shell to read (Claude Code's hooks,
//! gh's browser) stays quoted as `worktree::shell_quote` does.

use std::path::PathBuf;
use std::sync::OnceLock;

use crate::util;
use crate::worktree::{program_of, self_command};

/// The PowerShell a pane runs: `pwsh` when it is installed, else Windows'
/// own. Found once, since a tab is opened on the server's task.
pub fn program() -> &'static str {
    static FOUND: OnceLock<String> = OnceLock::new();
    FOUND.get_or_init(|| {
        util::which("pwsh")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
                PathBuf::from(root)
                    .join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
                    .to_string_lossy()
                    .into_owned()
            })
    })
}

/// Whether a PowerShell is Windows' own, by its program.
fn loses_quotes(shell: &str) -> bool {
    !shell.to_lowercase().contains("pwsh")
}

/// A pane's shell with nothing to run.
pub fn interactive() -> Vec<String> {
    vec![program().to_string(), "-NoLogo".into()]
}

/// Text as PowerShell reads it word for word, the curly quotes it takes for
/// straight ones doubled too.
pub fn quote(text: &str) -> String {
    let mut quoted = String::from("'");
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

/// An argument for a program `shell` starts, quoted.
fn argument(text: &str, shell: &str) -> String {
    if !loses_quotes(shell) {
        return quote(text);
    }
    // A backslash before each quote, and those before it doubled, as a
    // program reads its command line.
    let mut out = String::new();
    let mut slashes = 0;
    for c in text.chars() {
        if c == '"' {
            out.push_str(&"\\".repeat(slashes + 1));
        }
        slashes = if c == '\\' { slashes + 1 } else { 0 };
        out.push(c);
    }
    if slashes > 0 && text.contains(char::is_whitespace) {
        out.push_str(&"\\".repeat(slashes));
    }
    quote(&out)
}

/// An argument quoted for a line typed into a pane's shell.
pub fn typed(text: &str) -> String {
    argument(text, program())
}

/// `worktree::tab_command`'s line, for a script that is a command and then
/// `"$@"`: the command as PowerShell runs it, with `args`. A `NAME=value`
/// before it is set while it runs.
fn line(script: &str, args: &[String], shell: &str) -> String {
    let mut command = script.trim().trim_end_matches("\"$@\"").trim();
    let mut set = Vec::new();
    while let Some((word, rest)) = command.split_once(' ')
        && let Some((name, value)) = word.split_once('=')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        set.push((name, value));
        command = rest;
    }
    let mut line = command.to_string();
    for arg in args {
        line.push(' ');
        line.push_str(&argument(arg, shell));
    }
    // A program named in quotes is text until it is called.
    let line = line.trim_start();
    let mut line = if line.starts_with('\'') {
        format!("& {line}")
    } else {
        line.to_string()
    };
    for (name, value) in set.iter().rev() {
        line = format!(
            "$env:{name} = {}; try {{ {line} }} finally {{ Remove-Item Env:{name} }}",
            quote(value)
        );
    }
    line
}

/// `worktree::tab_command` on Windows.
pub fn tab_command(script: &str, args: &[String]) -> Vec<String> {
    staying(&line(script, args, program()))
}

/// A pane's program that runs `line` and stays a shell once it ends.
fn staying(line: &str) -> Vec<String> {
    let mut command = interactive();
    command.extend(["-NoExit".into(), "-Command".into(), line.to_string()]);
    command
}

/// A pane's program that runs `script` with `args`, as `tab_command`, and
/// ends with it.
pub fn only(script: &str, args: &[String]) -> Vec<String> {
    let mut command = interactive();
    command.extend(["-Command".into(), line(script, args, program())]);
    command
}

/// `worktree::tab_running` on Windows: the function defined, then run.
pub fn tab_running(function: &str, args: &[String]) -> Vec<String> {
    let args: Vec<String> = args.iter().map(|a| quote(a)).collect();
    staying(&format!(
        "{}\n{function} {}",
        shell_function(function),
        args.join(" ")
    ))
}

/// Whether a tab's command is `tab_running`'s for `function`.
pub fn runs(command: &[String], function: &str) -> bool {
    command.last().is_some_and(|line| {
        line.starts_with(&format!("function {function} {{"))
            && line.contains(&format!("\n}}\n{function} "))
    })
}

/// `worktree::shell_function` in PowerShell, for a profile
/// (`worktree-from-ticket init pwsh | Out-String | Invoke-Expression`) or a
/// tab: the command run with `--no-claude`, the worktree read back from the
/// file it names, gone into, and Claude started there.
pub fn shell_function(function: &str) -> String {
    let command = self_command(program_of(function));
    let mut s = format!("function {function} {{\n  $extra = @()\n");
    if function == "wt" {
        s.push_str(
            "  if ($env:WT_PROMPT) { $extra += '--prompt', $env:WT_PROMPT }
  if ($env:WT_NOTE) { $extra += '--note', $env:WT_NOTE }
  Remove-Item Env:WT_PROMPT, Env:WT_NOTE -ErrorAction Ignore\n",
        );
    }
    s.push_str(&format!(
        "  $given = @($extra) + @($args)
  if ($PSVersionTable.PSVersion.Major -lt 7) {{ $given = @($given | ForEach-Object {{ \"$_\" -replace '(\\\\*)\"', '$1$1\\\"' }}) }}
  $cdfile = [IO.Path]::GetTempFileName()
  try {{
    & {command} --no-claude --cd-file $cdfile @given
    $rc = $LASTEXITCODE
"
    ));
    if function == "wtpr" {
        // An untrusted PR's worktree, which no shell or Claude goes into.
        s.push_str("    if ($rc -eq 3) { return }\n");
    }
    s.push_str(&format!(
        "    if ($rc -ne 0) {{ return }}
    $lines = @([IO.File]::ReadAllLines($cdfile))
  }} finally {{ Remove-Item -LiteralPath $cdfile -ErrorAction Ignore }}
  $dir = if ($lines.Count) {{ $lines[0] }} else {{ '' }}
  if (-not $dir -or -not (Test-Path -LiteralPath $dir -PathType Container)) {{
    Write-Error \"{function}: expected a worktree directory, got: $dir\"
    return
  }}
  Set-Location -LiteralPath $dir
"
    ));
    if function == "wtr" {
        s.push_str(&format!("  & {}\n}}", self_command("claude-here")));
        return s;
    }
    s.push_str(match function {
        // An item it carries can run to several lines.
        "wt" => "  $prompt = ($lines | Select-Object -Skip 1) -join \"`n\"\n",
        _ => "  $prompt = if ($lines.Count -gt 1) { $lines[1] } else { '' }\n",
    });
    if function == "wtpr" {
        s.push_str("  if ($env:WTPR_PROMPT) { $prompt = $env:WTPR_PROMPT }\n");
    }
    s.push_str(&format!(
        "  $with = @()
  if ($env:SWITCHBOARD) {{
    $settings = & {} --with-settings --as-is 2>$null | Select-Object -First 1
    if ($settings) {{ $with += '--settings', $settings }}
  }}
  if ($prompt) {{ $with += '--', $prompt }}
  if ($PSVersionTable.PSVersion.Major -lt 7) {{ $with = @($with | ForEach-Object {{ $_ -replace '(\\\\*)\"', '$1$1\\\"' }}) }}
  claude @with
}}",
        self_command("claude-plugin-dirs")
    ));
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(of: &[&str]) -> Vec<String> {
        of.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn a_line_calls_a_program_by_its_path_with_its_arguments_quoted() {
        assert_eq!(
            line(
                r#"'C:\a b\sb.exe' shape --linear "$@""#,
                &words(&["it's $5"]),
                "pwsh"
            ),
            r"& 'C:\a b\sb.exe' shape --linear 'it''s $5'"
        );
        assert_eq!(
            line("claude \"$@\"", &words(&["/review-pr 12"]), "pwsh"),
            "claude '/review-pr 12'"
        );
        assert_eq!(line("\"$@\"", &words(&["vim", "a"]), "pwsh"), "& 'vim' 'a'");
        assert_eq!(
            line("A_B=false claude \"$@\"", &[], "pwsh"),
            "$env:A_B = 'false'; try { claude } finally { Remove-Item Env:A_B }"
        );
    }

    #[test]
    fn windows_own_powershell_is_given_a_backslash_before_each_quote() {
        assert_eq!(
            argument(r#"{"a":"b\"}"#, "powershell.exe"),
            r#"'{\"a\":\"b\\\"}'"#
        );
        assert_eq!(argument(r#"{"a":1}"#, "pwsh.exe"), r#"'{"a":1}'"#);
        assert_eq!(quote("\u{2019}"), "'\u{2019}\u{2019}'");
    }

    #[test]
    fn a_tab_running_wt_is_told_from_one_running_another() {
        assert!(runs(&tab_running("wt", &words(&["ABC-1"])), "wt"));
        assert!(!runs(&tab_running("wtpr", &words(&["12"])), "wt"));
        assert!(!runs(&tab_command("claude \"$@\"", &[]), "wt"));
    }

    /// Run by a real PowerShell, which must read every function and hand a
    /// program each argument as it was given.
    #[cfg(windows)]
    #[test]
    fn powershell_reads_the_functions_and_keeps_the_arguments() {
        let run = |shell: &str, script: &str| {
            let out = std::process::Command::new(shell)
                .args(["-NoProfile", "-NonInteractive", "-Command", script])
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            assert_eq!(said.trim(), "", "{shell}: {script}");
            String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
        };
        for shell in [program(), "powershell.exe"] {
            for function in ["wt", "wtb", "wtpr", "wtr"] {
                let script = format!(
                    "{}\n(Get-Command {function}).CommandType",
                    shell_function(function)
                );
                assert_eq!(run(shell, &script).trim(), "Function");
            }
            let given = r#"{"a": "it's \"x\" $y"}"#;
            let me = std::env::current_exe().unwrap();
            let said = run(
                shell,
                &line(
                    &format!(
                        "SB_ECHO=1 {} pwsh::tests::says_its_last_argument --exact --ignored --nocapture --skip \"$@\"",
                        crate::worktree::shell_quote(&me.to_string_lossy())
                    ),
                    &words(&[given]),
                    shell,
                ),
            );
            assert!(said.contains(&format!("[{given}]")), "{shell}: {said}");
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "run by powershell_reads_the_functions_and_keeps_the_arguments"]
    fn says_its_last_argument() {
        println!("[{}]", std::env::args().next_back().unwrap());
    }
}
