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

    /// Whether a program started from this shell receives quoted `s` unchanged.
    pub(crate) fn passes_literally(self, s: &str) -> bool {
        self.passes_literally_on(s, cfg!(windows))
    }

    /// PowerShell before 7.3 rebuilds a native command line itself: it drops
    /// empty arguments, leaves `"` unescaped, and adds quotes only around
    /// whitespace. On Windows an agent may also be a `.cmd` shim, where cmd.exe
    /// reads that line.
    fn passes_literally_on(self, s: &str, windows: bool) -> bool {
        let spaced = s.contains(char::is_whitespace);
        match self {
            Self::Posix | Self::Nushell => true,
            Self::PowerShell => {
                let shim_safe =
                    !s.contains('%') && (spaced || !s.contains(['&', '|', '<', '>', '^']));
                !s.is_empty()
                    && !s.contains('"')
                    && !(spaced && s.ends_with('\\'))
                    && (shim_safe || !windows)
            }
            // cmd.exe expands percent/bang variables and treats these glyphs
            // as syntax even inside some quoting contexts. A final backslash
            // would escape the closing quote.
            Self::Cmd => {
                !s.contains(['"', '%', '!', '^', '&', '|', '<', '>', '(', ')'])
                    && !s.contains(char::is_control)
                    && !s.ends_with('\\')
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

    #[test]
    fn arguments_a_windows_shell_would_change_are_not_literal() {
        let shell = ShellSyntax::PowerShell;
        for arg in ["", r#"{"a":1}"#, r#"a" --flag "b"#, r"C:\a b\"] {
            assert!(!shell.passes_literally_on(arg, true), "{arg:?}");
            assert!(!shell.passes_literally_on(arg, false), "{arg:?}");
        }
        // Only a Windows batch shim reads these as syntax.
        for arg in ["a&calc", "a|b", "a^b", "%PATH%", "100%"] {
            assert!(!shell.passes_literally_on(arg, true), "{arg:?}");
            assert!(shell.passes_literally_on(arg, false), "{arg:?}");
        }
        for arg in [
            "plain",
            "a & b",
            "it's",
            "Bash(git:*)",
            r"C:\a\",
            r"C:\a b",
            "done!",
        ] {
            assert!(shell.passes_literally_on(arg, true), "{arg:?}");
        }
        assert!(!ShellSyntax::Cmd.passes_literally("a&calc"));
        assert!(!ShellSyntax::Cmd.passes_literally(r"C:\a\"));
        assert!(ShellSyntax::Cmd.passes_literally(r"C:\a b"));
        assert!(ShellSyntax::Posix.passes_literally(r#"{"a":1}"#));
    }

    /// Skipped where PowerShell is not installed.
    #[cfg(unix)]
    #[test]
    fn unix_powershell_passes_accepted_arguments_to_native_programs() {
        let syntax = ShellSyntax::PowerShell;
        let args = [
            "two words",
            "100%",
            "a&b|c<d>e^f",
            "it's",
            "x\u{2019};echo INJECTED;\u{2019}",
            r"a\b\",
            "$HOME `id` $(id)",
        ];
        assert!(args.iter().all(|arg| syntax.passes_literally(arg)));
        let quoted: String = args
            .iter()
            .map(|arg| format!(" {}", syntax.quote(arg)))
            .collect();
        let output = match std::process::Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!("& '/usr/bin/printf' '%s|'{quoted}"))
            .output()
        {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => panic!("pwsh: {error}"),
        };
        let expected: String = args.iter().map(|arg| format!("{arg}|")).collect();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim_end(),
            expected,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Start a native program and a batch shim from Windows PowerShell and
    /// compare the arguments each one receives.
    #[cfg(windows)]
    #[test]
    fn windows_powershell_passes_accepted_arguments_to_native_programs_and_shims() {
        // CI has Node, so a missing one there is a failure, not a skip.
        let node = std::process::Command::new("node").arg("--version").output();
        if node.is_err() && std::env::var_os("CI").is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("luvus shell args {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("args.js");
        std::fs::write(
            &script,
            "require('fs').writeFileSync(process.env.LUVUS_TEST_ARGS, JSON.stringify(process.argv.slice(2)))",
        )
        .unwrap();
        let shim = dir.join("agent.cmd");
        std::fs::write(&shim, "@node \"%~dp0args.js\" %*\r\n").unwrap();
        let out = dir.join("args.json");
        let syntax = ShellSyntax::PowerShell;
        let args = [
            "--model",
            "two words",
            "a & b | c > d",
            "it's",
            "x\u{2019};calc;\u{2019}",
            "Bash(git:*)",
            "a,b;c=d",
            r"C:\a\",
            r"C:\a b",
            "done!",
            "$HOME `id` $(id)",
        ];
        assert!(args.iter().all(|arg| syntax.passes_literally(arg)));
        let quoted: String = args
            .iter()
            .map(|arg| format!(" {}", syntax.quote(arg)))
            .collect();
        let shim = syntax.invoke(&syntax.quote(&shim.to_string_lossy()));
        let node = format!(
            "{} {}",
            syntax.invoke(&syntax.quote("node")),
            syntax.quote(&script.to_string_lossy())
        );
        for program in [node, shim] {
            let _ = std::fs::remove_file(&out);
            let output = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg(format!("{program}{quoted}"))
                .env("LUVUS_TEST_ARGS", &out)
                .output()
                .unwrap();
            let received = std::fs::read_to_string(&out).unwrap_or_else(|_| {
                panic!("{program}: {}", String::from_utf8_lossy(&output.stderr))
            });
            let received: Vec<String> = serde_json::from_str(&received).unwrap();
            assert_eq!(received, args, "{program}");
        }
        let _ = std::fs::remove_dir_all(&dir);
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
