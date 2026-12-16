//! PowerShell launch for native executables and batch shims.
use std::path::Path;

/// Inline `-Command` body. The only substituted values are the private argv
/// and live-marker paths. Arguments, including empty ones, are read from the
/// argv file and the file is deleted before the child is created. Native
/// `.exe` binaries use `ArgumentList` on PowerShell 7+ and `CommandLineToArgvW`
/// quoting on Windows PowerShell 5.1. `.cmd`/`.bat` shims run through
/// `cmd.exe /d /s /c` only when every argument can be preserved literally
/// without batch metacharacter expansion; otherwise the launch fails closed.
///
/// `native` is Luvus's own resume command for the pane's agent, and the pane's
/// directory. It runs only when the reported program never started.
pub(super) fn powershell_command(
    argv_file: &Path,
    live_file: &Path,
    cwd: &Path,
    native: Option<(&str, &Path)>,
) -> String {
    let launch = format!(
        "$argvFile = {}\n$liveFile = {}\n$resumeCwd = {}\n{POWERSHELL_COMMAND}",
        powershell_literal(&argv_file.display().to_string()),
        powershell_literal(&live_file.display().to_string()),
        powershell_literal(&cwd.display().to_string()),
    );
    // Always set: a profile may turn on strict mode, where reading an unset
    // variable is an error.
    let state = "$luvusResume = @{ Started = $false }";
    let Some((native, native_cwd)) = native else {
        return format!("{state}\n{launch}");
    };
    // The launch returns early when it cannot start the program, so it runs in
    // its own block. The agent looks up its conversation by directory.
    format!(
        "{state}\n& {{\n{launch}}}\n\
         if (-not $luvusResume.Started) {{\n\
         try {{ Set-Location -LiteralPath {} -ErrorAction Stop }} catch {{ return }}\n\
         Invoke-Expression {}\n}}\n",
        powershell_literal(&native_cwd.display().to_string()),
        powershell_literal(native.trim()),
    )
}

const POWERSHELL_COMMAND: &str = r#"function Quote-Win32Arg([string]$Arg) {
  if ($null -eq $Arg) { $Arg = '' }
  if ($Arg.Length -gt 0 -and $Arg -notmatch '[\s"]') { return $Arg }
  $sb = New-Object System.Text.StringBuilder
  [void]$sb.Append('"')
  $i = 0
  while ($i -lt $Arg.Length) {
    $slashes = 0
    while ($i -lt $Arg.Length -and $Arg[$i] -eq [char]92) { $slashes++; $i++ }
    if ($i -ge $Arg.Length) {
      [void]$sb.Append(([char]92).ToString() * ($slashes * 2))
      break
    } elseif ($Arg[$i] -eq [char]34) {
      [void]$sb.Append(([char]92).ToString() * ($slashes * 2 + 1))
      [void]$sb.Append([char]34)
      $i++
    } else {
      if ($slashes -gt 0) { [void]$sb.Append(([char]92).ToString() * $slashes) }
      [void]$sb.Append($Arg[$i])
      $i++
    }
  }
  [void]$sb.Append('"')
  $sb.ToString()
}
function Test-SafeBatchArg([string]$Arg) {
  if ($null -eq $Arg) { return $true }
  return $Arg -notmatch '["%!\r\n]'
}
function Quote-BatchArg([string]$Arg) {
  if ($null -eq $Arg) { $Arg = '' }
  $slashes = 0
  $i = $Arg.Length - 1
  while ($i -ge 0 -and $Arg[$i] -eq [char]92) { $slashes++; $i-- }
  return '"' + $Arg + (([char]92).ToString() * $slashes) + '"'
}
try {
  $bytes = [System.IO.File]::ReadAllBytes($argvFile)
  [System.IO.File]::Delete($argvFile)
  $text = [System.Text.Encoding]::UTF8.GetString($bytes)
  if ($text.EndsWith([char]0)) { $text = $text.Substring(0, $text.Length - 1) }
  $resumeArgs = @($text.Split([char]0))
  if ($resumeArgs.Length -lt 1 -or [string]::IsNullOrEmpty([string]$resumeArgs[0])) { return }
  if (-not [string]::IsNullOrEmpty($resumeCwd)) {
    try { Set-Location -LiteralPath $resumeCwd -ErrorAction Stop } catch { return }
  }
  $command = [string]$resumeArgs[0]
  try {
    $resolved = Get-Command -Name ([System.Management.Automation.WildcardPattern]::Escape($command)) -CommandType Application -TotalCount 1 -ErrorAction Stop
  } catch { return }
  if ($null -eq $resolved -or -not $resolved.Path -or -not [System.IO.Path]::IsPathRooted($resolved.Path)) { return }
  $command = [string]$resolved.Path
  $argList = @()
  if ($resumeArgs.Length -gt 1) { $argList = @($resumeArgs[1..($resumeArgs.Length - 1)]) }
  $extension = [System.IO.Path]::GetExtension($command)
  $psi = New-Object System.Diagnostics.ProcessStartInfo
  $psi.UseShellExecute = $false
  try { $psi.WorkingDirectory = (Get-Location).Path } catch { }
  if ($extension -eq '.cmd' -or $extension -eq '.bat') {
    if (-not (Test-SafeBatchArg $command)) { return }
    foreach ($arg in $argList) {
      if (-not (Test-SafeBatchArg ([string]$arg))) { return }
    }
    $comspec = $env:ComSpec
    if ([string]::IsNullOrEmpty($comspec)) { $comspec = 'cmd.exe' }
    $parts = @((Quote-BatchArg $command))
    foreach ($arg in $argList) { $parts += (Quote-BatchArg ([string]$arg)) }
    $psi.FileName = $comspec
    $psi.Arguments = '/d /s /c "' + ($parts -join ' ') + '"'
  } else {
    $psi.FileName = $command
    if (@($psi.PSObject.Properties.Name) -contains 'ArgumentList') {
      foreach ($arg in $argList) { [void]$psi.ArgumentList.Add([string]$arg) }
    } else {
      $quoted = foreach ($arg in $argList) { Quote-Win32Arg ([string]$arg) }
      $psi.Arguments = (@($quoted) -join ' ')
    }
  }
  try { $process = [System.Diagnostics.Process]::Start($psi) } catch { return }
  if ($null -ne $process) {
    $luvusResume.Started = $true
    try {
      if (Test-Path -LiteralPath $liveFile) {
        [System.IO.File]::WriteAllText($liveFile, [string]$process.Id)
      }
    } catch { }
    $null = $process.WaitForExit()
  }
} finally {
  # File.Delete is literal and succeeds if the file was already removed.
  # Remove-Item on the absent argv file sets a failing -Command exit code.
  [System.IO.File]::Delete($argvFile)
  [System.IO.File]::Delete($liveFile)
}
"#;

/// PowerShell ends a single-quoted string at `'` and at the typographic
/// quotes U+2018 through U+201B. Doubling each one keeps it literal, so a
/// path such as `x’;cmd;’` stays text.
fn powershell_literal(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            quoted.push(ch);
        }
        quoted.push(ch);
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_double_every_single_quote_form() {
        assert_eq!(powershell_literal(r"C:\a'b"), r"'C:\a''b'");
        for quote in ['\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'] {
            let path = format!(r"C:\x{quote};Start-Process calc;{quote}");
            assert_eq!(
                powershell_literal(&path),
                format!(r"'C:\x{quote}{quote};Start-Process calc;{quote}{quote}'")
            );
        }
    }

    #[test]
    fn a_quote_in_the_directory_cannot_end_the_cwd_literal() {
        let cwd = Path::new("C:\\src\\proj\u{2019};Start-Process calc;\u{2019}");
        let script = powershell_command(Path::new("a.argv"), Path::new("a.live"), cwd, None);
        let line = script
            .lines()
            .find(|line| line.starts_with("$resumeCwd = "))
            .expect("cwd assignment");
        assert_eq!(
            line,
            "$resumeCwd = 'C:\\src\\proj\u{2019}\u{2019};Start-Process calc;\u{2019}\u{2019}'"
        );
    }

    #[test]
    fn the_native_command_and_its_directory_stay_literal() {
        let script = powershell_command(
            Path::new("a.argv"),
            Path::new("a.live"),
            Path::new("work"),
            Some((
                "claude --resume 'abc'\r",
                Path::new("C:\\x\u{2019};calc;\u{2019}"),
            )),
        );
        assert!(script.contains("Invoke-Expression 'claude --resume ''abc'''\n"));
        assert!(script.contains(
            "Set-Location -LiteralPath 'C:\\x\u{2019}\u{2019};calc;\u{2019}\u{2019}' -ErrorAction"
        ));
    }

    #[test]
    fn a_path_is_inserted_once_and_never_expanded_again() {
        let script = powershell_command(
            Path::new(r"C:\@@CWD@@\a.argv"),
            Path::new(r"C:\@@ARGV@@\{}\a.live"),
            Path::new(r"C:\x;calc;"),
            None,
        );
        let lines: Vec<_> = script.lines().skip(1).take(3).collect();
        assert_eq!(
            lines,
            [
                r"$argvFile = 'C:\@@CWD@@\a.argv'",
                r"$liveFile = 'C:\@@ARGV@@\{}\a.live'",
                r"$resumeCwd = 'C:\x;calc;'",
            ]
        );
    }
}
