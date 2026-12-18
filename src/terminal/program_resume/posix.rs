//! Shell startup hooks and literal foreground argv handoff.
use super::launch::{private_nonce_path, write_secret, ForegroundResume, ShellKind};
use super::*;

pub(super) fn posix_script_launch(
    dir: &Path,
    shell: &str,
    kind: ShellKind,
    script_path: &Path,
    live_path: &Path,
    cleanup: &mut Vec<PathBuf>,
) -> Option<ForegroundResume> {
    let script_quoted = shell_quote(&script_path.display().to_string());
    let (argv, extra_env) = match kind {
        ShellKind::Fish => (
            vec![
                shell.to_string(),
                "-i".to_string(),
                "-C".to_string(),
                format!("/bin/sh {script_quoted}"),
            ],
            Vec::new(),
        ),
        ShellKind::Bash => {
            let rcfile = private_nonce_path(dir, "rc")?;
            cleanup.push(rcfile.clone());
            let rc = bash_rcfile(&rcfile, &script_quoted);
            if !write_secret(&rcfile, rc.as_bytes()) {
                return None;
            }
            (
                vec![
                    shell.to_string(),
                    "--rcfile".to_string(),
                    rcfile.display().to_string(),
                    "-i".to_string(),
                ],
                Vec::new(),
            )
        }
        ShellKind::Zsh => {
            let zdot = private_nonce_path(dir, "zdot")?;
            cleanup.push(zdot.clone());
            if !create_private_dir(&zdot) {
                return None;
            }
            if !write_zsh_startup(&zdot, &script_quoted) {
                return None;
            }
            let mut extra_env = vec![("ZDOTDIR".to_string(), zdot.display().to_string())];
            if let Ok(original) = std::env::var("ZDOTDIR") {
                extra_env.push(("LUVUS_ORIG_ZDOTDIR".to_string(), original));
            } else {
                extra_env.push(("LUVUS_ORIG_ZDOTDIR".to_string(), String::new()));
            }
            (vec![shell.to_string(), "-i".to_string()], extra_env)
        }
        ShellKind::Env => {
            let env_file = private_nonce_path(dir, "env")?;
            cleanup.push(env_file.clone());
            let body = env_launcher(&env_file, &script_quoted);
            if !write_secret(&env_file, body.as_bytes()) {
                return None;
            }
            let mut extra_env = vec![("ENV".to_string(), env_file.display().to_string())];
            if let Ok(original) = std::env::var("ENV") {
                extra_env.push(("LUVUS_ORIG_ENV".to_string(), original));
            }
            (vec![shell.to_string(), "-i".to_string()], extra_env)
        }
        ShellKind::PowerShell => return None,
    };
    Some(ForegroundResume {
        argv,
        extra_env,
        cleanup: cleanup.clone(),
        live_path: live_path.to_path_buf(),
    })
}

/// bash reads this file without job control. Turning it on gives the job its
/// own process group, so Ctrl-Z and `fg` work as they do at the prompt.
fn bash_rcfile(rcfile: &Path, script_quoted: &str) -> String {
    let rcfile = shell_quote(&rcfile.display().to_string());
    format!(
        "rm -f {rcfile}\nif [ -f \"$HOME/.bashrc\" ]; then\n  . \"$HOME/.bashrc\"\nfi\nset -m 2>/dev/null\n/bin/sh {script_quoted}\n"
    )
}

fn env_launcher(env_file: &Path, script_quoted: &str) -> String {
    let env_file = shell_quote(&env_file.display().to_string());
    // Parameter-expand the user's original ENV (`${HOME}/profile`) the way an
    // interactive POSIX shell does. The expander accepts only `$NAME` and
    // `${NAME}` and copies every other character, including command
    // substitution, as literal text. Resume report fields never reach it.
    format!(
        "{ENV_EXPANDER}\nrm -f {env_file}\nif [ -n \"${{LUVUS_ORIG_ENV+x}}\" ]; then\n  luvus_env_path=$(luvus_expand_env \"$LUVUS_ORIG_ENV\")\n  if [ -n \"$luvus_env_path\" ] && [ -f \"$luvus_env_path\" ]; then\n    . \"$luvus_env_path\"\n  fi\n  ENV=$LUVUS_ORIG_ENV\n  export ENV\n  unset luvus_env_path\nelse\n  unset ENV\n{KSH_DEFAULT_RC}fi\nunset LUVUS_ORIG_ENV\nunset -f luvus_expand_env\n{}",
        env_job(script_quoted)
    )
}

/// ksh reads its own startup file only when ENV is unset, and the private file
/// is passed in ENV.
const KSH_DEFAULT_RC: &str = r#"  case ${KSH_VERSION-} in
    ''|*"PD KSH"*) luvus_rc= ;;
    *MIRBSD*|*LEGACY*) luvus_rc=$HOME/.mkshrc ;;
    *) luvus_rc=$HOME/.kshrc ;;
  esac
  if [ -n "$luvus_rc" ] && [ -f "$luvus_rc" ]; then
    . "$luvus_rc"
  fi
  unset luvus_rc
"#;

/// Run the job from the private ENV file. bash gets job control, as in
/// [`bash_rcfile`]. ksh has no job control while it reads
/// that file, so it shares the job's signals: Ctrl-C or Ctrl-\\ would end the
/// shell and close the pane, and Ctrl-Z would return the prompt early. Catch
/// them until the job ends. Traps from the user's own startup file are kept.
fn env_job(script_quoted: &str) -> String {
    format!(
        r#"if [ -n "${{KSH_VERSION-}}" ]; then
  case $(trap) in
    *INT*|*QUIT*|*TSTP*)
      /bin/sh {script_quoted}
      ;;
    *)
      trap : INT QUIT TSTP
      /bin/sh {script_quoted}
      trap - INT QUIT TSTP
      ;;
  esac
else
  [ -z "${{BASH_VERSION-}}" ] || set -m 2>/dev/null
  /bin/sh {script_quoted}
fi
"#
    )
}

const ENV_EXPANDER: &str = r#"luvus_expand_env() {
  _in=$1
  _out=
  while [ -n "$_in" ]; do
    case $_in in
      '${'[A-Za-z_]*'}'*)
        _name=${_in#\$\{}
        _name=${_name%%\}*}
        case $_name in
          *[!A-Za-z0-9_]*)
            _out="$_out$_in"
            _in=
            ;;
          *)
            eval "_val=\${$_name-}"
            _out="$_out$_val"
            _in=${_in#\$\{$_name\}}
            ;;
        esac
        ;;
      '$'[A-Za-z_]*)
        _rest=${_in#\$}
        _name=
        while [ -n "$_rest" ]; do
          _c=${_rest%"${_rest#?}"}
          case $_c in
            [A-Za-z0-9_])
              _name=$_name$_c
              _rest=${_rest#?}
              ;;
            *)
              break
              ;;
          esac
        done
        eval "_val=\${$_name-}"
        _out="$_out$_val"
        _in=$_rest
        ;;
      '`'*)
        _out="$_out$_in"
        _in=
        ;;
      '$('*)
        _out="$_out$_in"
        _in=
        ;;
      *)
        _c=${_in%"${_in#?}"}
        _out="$_out$_c"
        _in=${_in#?}
        ;;
    esac
  done
  printf '%s' "$_out"
}"#;

fn write_zsh_startup(zdot: &Path, script_quoted: &str) -> bool {
    let private_dir = shell_quote(&zdot.display().to_string());
    let env = zsh_startup_file(".zshenv", &private_dir, script_quoted, false);
    let profile = zsh_startup_file(".zprofile", &private_dir, script_quoted, false);
    let rc = zsh_startup_file(".zshrc", &private_dir, script_quoted, true);
    write_secret(&zdot.join(".zshenv"), env.as_bytes())
        && write_secret(&zdot.join(".zprofile"), profile.as_bytes())
        && write_secret(&zdot.join(".zshrc"), rc.as_bytes())
}

const ZSH_USER_PATHS: &str = r#"for _luvus_name in HISTFILE SHELL_SESSION_DIR SHELL_SESSION_FILE \
  SHELL_SESSION_HISTFILE SHELL_SESSION_HISTFILE_NEW SHELL_SESSION_HISTFILE_SHARED; do
  _luvus_value=${(P)_luvus_name}
  case $_luvus_value in
    "$_luvus_private"/*)
      _luvus_value=${ZDOTDIR:-$HOME}/${_luvus_value#"$_luvus_private"/}
      typeset -g "$_luvus_name=$_luvus_value"
      [ "$_luvus_name" != SHELL_SESSION_DIR ] || mkdir -m 700 -p "$_luvus_value"
      ;;
  esac
done
unset _luvus_name _luvus_value
"#;

fn zsh_startup_file(name: &str, private_dir: &str, script_quoted: &str, finish: bool) -> String {
    // The system zshrc runs before the private one and builds paths such as
    // HISTFILE from the private ZDOTDIR. Point them at the user's directory
    // before that private directory is deleted.
    let paths = if finish { ZSH_USER_PATHS } else { "" };
    let mut script = format!(
        "_luvus_private={private_dir}\nif [ -n \"${{LUVUS_ORIG_ZDOTDIR+x}}\" ]; then\n  if [ -n \"$LUVUS_ORIG_ZDOTDIR\" ]; then\n    ZDOTDIR=\"$LUVUS_ORIG_ZDOTDIR\"\n    export ZDOTDIR\n  else\n    unset ZDOTDIR\n  fi\nfi\n{paths}_luvus_user=${{ZDOTDIR:-$HOME}}/{name}\nif [ -f \"$_luvus_user\" ]; then\n  . \"$_luvus_user\"\nfi\n"
    );
    if finish {
        script.push_str(&format!(
            "rm -f \"$_luvus_private/.zshenv\" \"$_luvus_private/.zprofile\" \"$_luvus_private/.zshrc\"\nrmdir \"$_luvus_private\" 2>/dev/null || rm -rf \"$_luvus_private\"\nunset LUVUS_ORIG_ZDOTDIR\nunset _luvus_private _luvus_user\n/bin/sh {script_quoted}\n"
        ));
    } else {
        script.push_str(
            "if [ -n \"${ZDOTDIR+x}\" ]; then\n  if [ \"$ZDOTDIR\" != \"$_luvus_private\" ]; then\n    LUVUS_ORIG_ZDOTDIR=\"$ZDOTDIR\"\n    export LUVUS_ORIG_ZDOTDIR\n  fi\nelse\n  LUVUS_ORIG_ZDOTDIR=\"\"\n  export LUVUS_ORIG_ZDOTDIR\nfi\nZDOTDIR=\"$_luvus_private\"\nexport ZDOTDIR\nunset _luvus_private _luvus_user\n",
        );
    }
    script
}

fn create_private_dir(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        if builder.create(path).is_err() {
            return false;
        }
        let mode = std::fs::metadata(path)
            .ok()
            .map(|metadata| metadata.permissions().mode() & 0o777);
        if mode != Some(0o700) {
            if std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).is_err() {
                let _ = std::fs::remove_dir_all(path);
                return false;
            }
            let mode = std::fs::metadata(path)
                .ok()
                .map(|metadata| metadata.permissions().mode() & 0o777);
            if mode != Some(0o700) {
                let _ = std::fs::remove_dir_all(path);
                return false;
            }
        }
        true
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// The argument file the launcher reads: one argument per line. The program
/// gets each line as it is, and the shell never parses it as code. An
/// argument that holds a line break cannot be stored this way and is refused.
pub(super) fn argv_lines(argv: &[String]) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    for arg in argv {
        if arg.contains(['\0', '\n', '\r']) {
            return None;
        }
        bytes.extend(arg.as_bytes());
        bytes.push(b'\n');
    }
    Some(bytes)
}

pub(super) fn posix_launcher(
    argv_file: &Path,
    script_file: &Path,
    live_file: &Path,
    cwd: &Path,
    count: usize,
    native: Option<(&str, &Path)>,
) -> String {
    let argv_file = shell_quote(&argv_file.display().to_string());
    let script_file = shell_quote(&script_file.display().to_string());
    let live_file = shell_quote(&live_file.display().to_string());
    let cwd = shell_quote(&cwd.display().to_string());
    let trap_cmd = shell_quote(&format!("rm -f {live_file}"));
    // Record this launcher's pid in the private live marker. The marker is
    // removed on EXIT so liveness tracks this job rather than unrelated shell
    // children or slow startup files. The selected directory is restored after
    // the user's startup files; a missing directory deletes the staged argv
    // and returns to the shell.
    //
    // Ctrl-C reaches every process in the foreground job. The launcher catches
    // it and keeps waiting, because a program may handle Ctrl-C and go on
    // running; returning early would put the shell and the program on the same
    // terminal. A caught signal goes back to its default when the helper is
    // executed, so the program still receives Ctrl-C normally. An ignored one
    // would stay ignored.
    //
    // The argv bytes are opened on fd 9 and unlinked before they are read. The
    // C locale keeps a multibyte locale from joining two lines, and a wrong
    // argument count starts nothing.
    //
    // exec replaces the helper and its EXIT trap on success. A real exit
    // status of 126 or 127 therefore never starts a second program. The
    // program inherits the pane's own terminal. macOS cannot poll /dev/tty, so
    // that is only the fallback when a startup file redirected stdin.
    let fail = shell_quote(&format!("printf failed > {live_file}"));
    let helper = shell_quote(&format!(
        r#"trap {fail} EXIT; [ -t 0 ] || exec < /dev/tty; exec "$0" "$@""#
    ));
    let mut script = format!(
        r#"#!/bin/sh
trap {trap_cmd} EXIT
trap : INT QUIT
if ! cd -P {cwd}; then
  rm -f {argv_file} {script_file}
  exit 1
fi
[ -f {live_file} ] && printf '%s\n' "$$" > {live_file}
exec 9< {argv_file} || exit 1
rm -f {argv_file} {script_file}
unset luvus_arg
set --
while IFS= LC_ALL=C read -r luvus_arg <&9; do
  set -- "$@" "$luvus_arg"
done
exec 9<&-
unset luvus_arg
[ "$#" -eq {count} ] || exit 1
/bin/sh -c {helper} "$@"
luvus_status=$?
"#
    );
    // Only Luvus's shell-quoted native resume command goes in this private
    // script. The reported argv always travels through the argument file. A
    // status of 128 or more means a signal ended the helper, such as Ctrl-C
    // before the program started; that is not a failed start. The agent looks
    // up its conversation by directory, so it starts in the pane's own one.
    if let Some((native, native_cwd)) = native {
        script.push_str(&format!(
            r#"if [ "$luvus_status" -lt 128 ] && [ "$(cat {live_file})" = failed ]; then
  rm -f {live_file}
  cd -P {} || exit 1
  {}
fi
"#,
            shell_quote(&native_cwd.display().to_string()),
            native.trim_end()
        ));
    }
    script
}

/// One literal word for sh, bash, zsh and fish alike. fish reads `\\` and
/// `\'` as escapes even inside single quotes, so backslashes leave the quotes.
pub(super) fn shell_quote(value: &str) -> String {
    crate::shell_syntax::ShellSyntax::Posix.quote(value)
}
