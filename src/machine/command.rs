//! Safe native invocation across OpenSSH's POSIX, cmd.exe and PowerShell shells.

use std::process::Command;

pub(crate) fn append(command: &mut Command, binary: &str, args: &[&str]) -> anyhow::Result<()> {
    super::catalog::validate_remote_binary(binary)?;
    if args.iter().any(|arg| {
        arg.is_empty()
            || !arg
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-+".contains(&byte))
    }) {
        anyhow::bail!("invalid remote machine command argument");
    }
    if binary.contains(':') && (binary.contains([' ', '\'']) || !binary.is_ascii()) {
        // Do not send native stdout through a PowerShell pipeline: that would
        // decode/re-encode the binary client protocol. Start the child with
        // raw byte streams instead, with no shell interpretation.
        let script = windows_script(binary, args);
        let bytes: Vec<_> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        command
            .args([
                "powershell.exe",
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand",
            ])
            .arg(crate::base64_encode(&bytes));
    } else {
        command.arg(binary).args(args);
    }
    Ok(())
}

/// The remote command line that runs a fixed POSIX `script` under `sh`, with
/// `args` as its `$1`, `$2`, and so on.
///
/// OpenSSH hands this line to the remote user's login shell, which need not be
/// POSIX: Nushell, for one, rejects POSIX loops, tests, and `'\''` escapes. So
/// the line uses only words that POSIX shells and Nushell both read literally:
/// the script travels as one single-quoted word with no single quote inside,
/// each argument travels as its own single-quoted word, and `sh` restores the
/// script with its `printf %b` builtin before running it. The script word
/// holds no `\\` or `\'` either, the only escapes fish reads inside single
/// quotes. The remote host needs nothing but `sh`.
pub(crate) fn posix_script(script: &str, args: &[&str]) -> anyhow::Result<String> {
    if args.iter().any(|arg| {
        arg.is_empty()
            || !arg
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-+".contains(&byte))
    }) {
        anyhow::bail!("invalid remote machine command argument");
    }
    // `printf %b` turns `\0134` back into `\` and `\0047` into `'`. Encode
    // backslashes first, so the quote escapes are not encoded twice.
    let encoded = script.replace('\\', "\\0134").replace('\'', "\\0047");
    let mut line = format!("sh -c 'eval \"$(printf %b \"$0\")\"' '{encoded}'");
    // Quoted, or Nushell would expand an argument such as `...` to `../..`.
    for arg in args {
        line.push_str(" '");
        line.push_str(arg);
        line.push('\'');
    }
    Ok(line)
}

fn windows_script(binary: &str, args: &[&str]) -> String {
    let binary = crate::shell_syntax::ShellSyntax::PowerShell.quote(binary);
    format!(
        r#"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$info = New-Object System.Diagnostics.ProcessStartInfo
$info.FileName = {binary}
$info.Arguments = '{}'
$info.UseShellExecute = $false
$info.CreateNoWindow = $true
$info.RedirectStandardInput = $true
$info.RedirectStandardOutput = $true
$info.RedirectStandardError = $true
$child = [System.Diagnostics.Process]::Start($info)
$inputCopy = [Console]::OpenStandardInput().CopyToAsync($child.StandardInput.BaseStream)
$outputCopy = $child.StandardOutput.BaseStream.CopyToAsync([Console]::OpenStandardOutput())
$errorCopy = $child.StandardError.BaseStream.CopyToAsync([Console]::OpenStandardError())
$inputClosed = $false
while (-not $child.WaitForExit(50)) {{
 if (-not $inputClosed -and $inputCopy.IsCompleted) {{
  $child.StandardInput.Close()
  $inputClosed = $true
 }}
}}
[void]$outputCopy.GetAwaiter().GetResult()
[void]$errorCopy.GetAwaiter().GetResult()
$code = $child.ExitCode
$child.Dispose()
exit $code
"#,
        args.join(" ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Quotes, backslash escapes, `%`, expansions, and several lines, as the
    /// fixed remote scripts use them.
    const AWKWARD: &str = r#"set -eu
printf '%s|%s\n' "$1" "$2"
printf '%s\n' 'it'"'"'s 100% \done'
x='a\\b'; printf '%s\n' "$x"
[ -n "${HOME:-}" ] && printf 'home\n'
"#;
    #[cfg(unix)]
    const AWKWARD_OUT: &str = "0.14.3|ab+1\nit's 100% \\done\na\\\\b\nhome\n";

    #[test]
    fn posix_script_sends_no_single_quote_inside_the_script() {
        let line = posix_script(AWKWARD, &["0.14.3", "ab+1"]).unwrap();
        assert_eq!(line.matches('\'').count(), 8, "{line}");
        assert!(line.ends_with("' '0.14.3' 'ab+1'"), "{line}");
    }

    /// Inside single quotes fish still unescapes `\\` and `\'`, so the encoded
    /// script must contain neither or fish would alter it before `sh` runs.
    #[test]
    fn posix_script_survives_fish_single_quote_escapes() {
        let line = posix_script(AWKWARD, &["0.14.3", "ab+1"]).unwrap();
        assert!(!line.contains("\\\\"), "{line}");
        assert!(!line.contains("\\'"), "{line}");
        let script = r"a\\b \0047 \01341";
        let line = posix_script(script, &[]).unwrap();
        assert!(
            line.ends_with(r"'a\0134\0134b \01340047 \013401341'"),
            "{line}"
        );
    }

    #[test]
    fn posix_script_rejects_arguments_a_login_shell_would_interpret() {
        for arg in ["", "a b", "a'b", "$HOME", "a;b", "a\nb"] {
            assert!(posix_script("true", &[arg]).is_err(), "{arg:?}");
        }
    }

    /// Run the line the way OpenSSH does: as the `-c` command of the remote
    /// login shell.
    #[cfg(unix)]
    fn run_as_login_shell(shell: &str, line: &str) -> Option<std::process::Output> {
        let mut command = Command::new(shell);
        if shell == "nu" {
            command.arg("--no-config-file");
        }
        command.arg("-c").arg(line).env("HOME", "/nonexistent-home");
        match command.output() {
            Ok(output) => Some(output),
            // Nushell is optional on CI hosts; POSIX `sh` is not.
            Err(error) if shell == "nu" && error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("{shell}: {error}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn posix_script_runs_unchanged_under_posix_and_nushell_login_shells() {
        let line = posix_script(AWKWARD, &["0.14.3", "ab+1"]).unwrap();
        for shell in ["sh", "nu"] {
            let Some(output) = run_as_login_shell(shell, &line) else {
                continue;
            };
            assert!(
                output.status.success(),
                "{shell}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                AWKWARD_OUT,
                "{shell}"
            );
        }
    }

    /// `...` is a valid session name, and Nushell expands a bare `...` to
    /// `../..` before it starts an external command.
    #[cfg(unix)]
    #[test]
    fn posix_script_passes_dotted_arguments_unchanged_under_every_login_shell() {
        let line = posix_script(r#"printf '%s|' "$@""#, &["...", "....", "a.b", "-x"]).unwrap();
        for shell in ["sh", "nu"] {
            let Some(output) = run_as_login_shell(shell, &line) else {
                continue;
            };
            assert!(
                output.status.success(),
                "{shell}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                "...|....|a.b|-x|",
                "{shell}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_binary_stream_child() {
        if std::env::var_os("LUVUS_TEST_MACHINE_STREAM").is_none() {
            return;
        }
        use std::io::{Read, Write};
        let mut bytes = Vec::new();
        std::io::stdin().read_to_end(&mut bytes).unwrap();
        std::io::stdout().write_all(&bytes).unwrap();
        std::io::stdout().flush().unwrap();
        std::io::stderr().write_all(b"machine-stderr").unwrap();
        std::process::exit(37);
    }

    #[cfg(windows)]
    #[test]
    fn windows_space_path_preserves_binary_stdio_under_both_shells() {
        let _env = crate::persist::test_env("machine-space-path");
        let directory = crate::persist::config_dir().join("Alice O'Brien Jörg 李雷");
        std::fs::create_dir_all(&directory).unwrap();
        let binary = directory.join("luvus.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &binary).unwrap();
        let script = windows_script(
            binary.to_str().unwrap(),
            &[
                "--exact",
                "machine::command::tests::windows_binary_stream_child",
                "--nocapture",
            ],
        );
        let bytes: Vec<_> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = crate::base64_encode(&bytes);
        let remote =
            format!("powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand {encoded}");
        // Leave room for the Rust test harness within the probe's 64 KiB cap.
        let payload: Vec<u8> = (0..=255).cycle().take(8192).collect();
        for shell in ["cmd.exe", "powershell.exe"] {
            let mut command = Command::new(shell);
            if shell == "cmd.exe" {
                command.args(["/d", "/s", "/c"]);
            } else {
                command.args(["-NoProfile", "-NonInteractive", "-Command"]);
            }
            command.arg(&remote).env("LUVUS_TEST_MACHINE_STREAM", "1");
            crate::platform::no_window(&mut command);
            let output = super::super::ssh::run_bounded_with_input(
                command,
                std::time::Duration::from_secs(30),
                Some(&payload),
            )
            .unwrap_or_else(|error| panic!("{shell} binary stream failed: {error:#}"));
            // PowerShell -Command maps a failing nested native process to 1;
            // cmd.exe retains 37. Both must preserve failure, not report success.
            assert!(
                !output.status.success(),
                "{shell} lost child failure status"
            );
            assert!(
                output.stdout.ends_with(&payload),
                "{shell} changed protocol bytes: status={:?}, length={}, tail={:?}, stderr={}",
                output.status,
                output.stdout.len(),
                &output.stdout[output.stdout.len().saturating_sub(128)..],
                String::from_utf8_lossy(&output.stderr),
            );
            assert_eq!(output.stderr, b"machine-stderr", "{shell} changed stderr");
        }
    }

    #[test]
    fn windows_space_paths_use_encoded_native_launch_without_text_pipes() {
        let binary = r"C:\Users\Alice Smith\AppData\Local\luvus\luvus.exe";
        let mut command = Command::new("ssh");
        append(
            &mut command,
            binary,
            &["--session", "review", "remote-client-bridge"],
        )
        .unwrap();
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args[0], "powershell.exe");
        assert_eq!(args[4], "-EncodedCommand");
        let script = windows_script(binary, &["--session", "review", "remote-client-bridge"]);
        assert!(script.contains("$info.FileName = 'C:\\Users\\Alice Smith"));
        assert!(script.contains("$info.UseShellExecute = $false"));
        assert!(script.contains("$info.CreateNoWindow = $true"));
        assert!(script.contains("$ProgressPreference = 'SilentlyContinue'"));
        assert!(script.contains("$info.RedirectStandardInput = $true"));
        assert!(script.contains("$child.StandardInput.Close()"));
        assert!(script.contains("StandardOutput.BaseStream.CopyToAsync"));
        assert!(script.contains("StandardError.BaseStream.CopyToAsync"));
        assert!(!script.contains('|'));
        assert!(append(&mut command, binary, &["review;whoami"]).is_err());
        assert!(append(&mut command, r"C:\Users\Alice' Smith\luvus.exe", &[]).is_ok());
    }

    #[test]
    fn windows_unicode_and_apostrophe_paths_are_encoded_and_quoted() {
        for user in ["O'Brien", "Jörg", "李雷"] {
            let binary = format!(r"C:\Users\{user}\AppData\Local\luvus\luvus.exe");
            let mut command = Command::new("ssh");
            append(&mut command, &binary, &["remote-client-info", "--json"]).unwrap();
            assert_eq!(command.get_args().next().unwrap(), "powershell.exe");
            let script = windows_script(&binary, &[]);
            assert!(script.contains(&format!(
                "$info.FileName = '{}'",
                binary.replace('\'', "''")
            )));
        }
    }
}
