//! Literal quoting for command lines typed into, or passed to, a user's shell.

/// The shell family that reads a command line Luvus writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShellSyntax {
    Posix,
    PowerShell,
    Cmd,
    Nushell,
}

impl ShellSyntax {
    /// Unix panes use POSIX syntax unless the configured shell is Nushell,
    /// which cannot parse it. Windows panes follow the configured shell;
    /// anything unrecognised keeps the POSIX form.
    pub(crate) fn of(shell: &str) -> Self {
        if cfg!(windows) {
            Self::classify(shell)
        } else {
            match Self::classify(shell) {
                Self::Nushell => Self::Nushell,
                _ => Self::Posix,
            }
        }
    }

    /// Platform-neutral: split on both separators so a Windows shell path is
    /// recognised wherever this runs, including Unix CI.
    pub(crate) fn classify(shell: &str) -> Self {
        let base = shell
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(shell)
            .to_ascii_lowercase();
        match base.trim_end_matches(".exe") {
            "pwsh" | "powershell" => Self::PowerShell,
            "cmd" => Self::Cmd,
            "nu" => Self::Nushell,
            _ => Self::Posix,
        }
    }

    /// Quote `s` as one literal argument for this shell.
    pub(crate) fn quote(self, s: &str) -> String {
        match self {
            // fish also reads `\\` and `\'` as escapes inside single quotes, so
            // a backslash leaves the quotes too. POSIX shells read the same
            // text, and the caller need not know which of them is running.
            Self::Posix => {
                let mut quoted = String::with_capacity(s.len() + 2);
                quoted.push('\'');
                for c in s.chars() {
                    match c {
                        '\'' => quoted.push_str(r"'\''"),
                        '\\' => quoted.push_str(r"'\\'"),
                        _ => quoted.push(c),
                    }
                }
                quoted.push('\'');
                quoted
            }
            // PowerShell single-quoted strings expand nothing; every quote
            // character it recognises (including typographic ones) is
            // escaped by doubling it.
            Self::PowerShell => {
                let mut quoted = String::with_capacity(s.len() + 2);
                quoted.push('\'');
                for c in s.chars() {
                    if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
                        quoted.push(c);
                    }
                    quoted.push(c);
                }
                quoted.push('\'');
                quoted
            }
            // cmd has no escape for `"` inside quotes; Windows paths cannot
            // contain one, so soften any stray quote rather than break out.
            Self::Cmd => format!("\"{}\"", s.replace('"', "'")),
            // Nushell raw strings expand and escape nothing; use one more `#`
            // than the longest run following a `'` in `s`, so it cannot close
            // the string early.
            Self::Nushell => {
                let mut longest = 0;
                for (i, _) in s.match_indices('\'') {
                    let run = s[i + 1..].chars().take_while(|&c| c == '#').count();
                    longest = longest.max(run);
                }
                let hashes = "#".repeat(longest + 1);
                format!("r{hashes}'{s}'{hashes}")
            }
        }
    }

    /// Leave plain identifier tokens bare and quote anything else.
    pub(crate) fn arg(self, s: &str) -> String {
        let plain = !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
        if plain {
            s.to_string()
        } else {
            self.quote(s)
        }
    }

    /// Invoke a quoted program. PowerShell parses a leading quoted string as
    /// an expression, so it needs the call operator; Nushell does too, and
    /// `run-external` takes the program as any string expression.
    pub(crate) fn invoke(self, program: &str) -> String {
        match self {
            Self::PowerShell => format!("& {program}"),
            Self::Nushell => format!("run-external {program}"),
            Self::Posix | Self::Cmd => program.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_doubles_every_single_quote_form() {
        assert_eq!(ShellSyntax::PowerShell.quote("it's"), "'it''s'");
        for quote in ['\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'] {
            assert_eq!(
                ShellSyntax::PowerShell.quote(&format!("x{quote};calc")),
                format!("'x{quote}{quote};calc'")
            );
        }
    }

    /// fish unescapes `\\` and `\'` inside single quotes, so no backslash may
    /// be left there.
    #[test]
    fn posix_keeps_backslashes_outside_the_quotes() {
        assert_eq!(ShellSyntax::Posix.quote(r"a\b"), r"'a'\\'b'");
        assert_eq!(ShellSyntax::Posix.quote(r"\'"), r"''\\''\'''");
    }

    /// Print each argument through a real shell and compare the bytes. Shells
    /// that are not installed are skipped; `sh` always runs on Unix.
    #[cfg(unix)]
    #[test]
    fn installed_shells_read_back_every_argument_literally() {
        let awkward = [
            "",
            "plain",
            "two words",
            "it's",
            "';echo INJECTED;'",
            "\u{2019};echo INJECTED;\u{2019}",
            "\u{2018}\u{201A}\u{201B}",
            r"\'; echo INJECTED; echo '",
            r#"\'"; echo INJECTED #"#,
            r"ends with \",
            r"C:\a\\b",
            "$HOME `id` $(id) %PATH% & | < > ; #",
        ];
        for (shell, flags) in [
            ("sh", &["-c"][..]),
            ("bash", &["-c"]),
            ("zsh", &["-fc"]),
            ("dash", &["-c"]),
            ("ksh", &["-c"]),
            ("nu", &["--no-config-file", "-c"]),
            ("fish", &["--no-config", "-c"]),
            ("pwsh", &["-NoProfile", "-NonInteractive", "-Command"]),
        ] {
            let syntax = ShellSyntax::classify(shell);
            // One process per shell: PowerShell is slow to start.
            let line = awkward
                .iter()
                .map(|arg| match syntax {
                    ShellSyntax::PowerShell => {
                        format!("[Console]::Out.Write({} + '|')", syntax.quote(arg))
                    }
                    ShellSyntax::Nushell => format!("print -n ({} + '|')", syntax.quote(arg)),
                    _ => format!("printf '%s|' {}", syntax.quote(arg)),
                })
                .collect::<Vec<_>>()
                .join("; ");
            let output = match std::process::Command::new(shell)
                .args(flags)
                .arg(&line)
                .output()
            {
                Ok(output) => output,
                Err(error) if shell != "sh" && error.kind() == std::io::ErrorKind::NotFound => {
                    continue
                }
                Err(error) => panic!("{shell}: {error}"),
            };
            assert!(
                output.status.success(),
                "{shell}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let expected: String = awkward.iter().map(|arg| format!("{arg}|")).collect();
            assert_eq!(String::from_utf8_lossy(&output.stdout), expected, "{shell}");
        }
    }
}
