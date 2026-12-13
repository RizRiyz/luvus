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

fn bash_rcfile(rcfile: &Path, script_quoted: &str) -> String {
    let rcfile = shell_quote(&rcfile.display().to_string());
    format!(
        "rm -f {rcfile}\nif [ -f \"$HOME/.bashrc\" ]; then\n  . \"$HOME/.bashrc\"\nfi\n/bin/sh {script_quoted}\n"
    )
}

fn env_launcher(env_file: &Path, script_quoted: &str) -> String {
    let env_file = shell_quote(&env_file.display().to_string());
    // Parameter-expand the user's original ENV (`${HOME}/profile`) the way an
    // interactive POSIX shell does. The expander accepts only `$NAME` and
    // `${NAME}` and copies every other character, including command
    // substitution, as literal text. Resume report fields never reach it.
    format!(
        "{ENV_EXPANDER}\nrm -f {env_file}\nif [ -n \"${{LUVUS_ORIG_ENV+x}}\" ]; then\n  luvus_env_path=$(luvus_expand_env \"$LUVUS_ORIG_ENV\")\n  if [ -n \"$luvus_env_path\" ] && [ -f \"$luvus_env_path\" ]; then\n    . \"$luvus_env_path\"\n  fi\n  ENV=$LUVUS_ORIG_ENV\n  export ENV\n  unset luvus_env_path\nelse\n  unset ENV\nfi\nunset LUVUS_ORIG_ENV\nunset -f luvus_expand_env\n/bin/sh {script_quoted}\n"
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

fn zsh_startup_file(name: &str, private_dir: &str, script_quoted: &str, finish: bool) -> String {
    let mut script = format!(
        "_luvus_private={private_dir}\nif [ -n \"${{LUVUS_ORIG_ZDOTDIR+x}}\" ]; then\n  if [ -n \"$LUVUS_ORIG_ZDOTDIR\" ]; then\n    ZDOTDIR=\"$LUVUS_ORIG_ZDOTDIR\"\n    export ZDOTDIR\n  else\n    unset ZDOTDIR\n  fi\nfi\n_luvus_user=${{ZDOTDIR:-$HOME}}/{name}\nif [ -f \"$_luvus_user\" ]; then\n  . \"$_luvus_user\"\nfi\n"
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

pub(super) fn posix_launcher(
    argv_file: &Path,
    script_file: &Path,
    live_file: &Path,
    cwd: &Path,
    native: Option<&str>,
) -> String {
    let argv_file = shell_quote(&argv_file.display().to_string());
    let script_file = shell_quote(&script_file.display().to_string());
    let live_file = shell_quote(&live_file.display().to_string());
    let cwd = shell_quote(&cwd.display().to_string());
    let trap_cmd = shell_quote(&format!("rm -f {live_file}"));
    // Open the argv bytes on fd 9, unlink the argv/script files, record this
    // launcher's pid in the private live marker, then run xargs once from fd 9.
    // The live marker is removed on EXIT so liveness tracks this job rather
    // than unrelated shell children or slow startup files. The selected
    // directory is restored after the user's startup files; a missing
    // directory deletes the staged argv and returns to the shell.
    let once = if cfg!(target_os = "macos") {
        format!("-n {MAX_ARGS}")
    } else {
        format!("-n {MAX_ARGS} -x")
    };
    // exec replaces the helper and its EXIT trap on success. A real exit
    // status of 126 or 127 therefore never starts a second program.
    let fail = shell_quote(&format!("printf failed > {live_file}"));
    let helper = shell_quote(&format!(
        r#"exec 9<&-; exec < /dev/tty; trap {fail} EXIT; exec "$0" "$@""#
    ));
    let mut script = format!(
        r#"#!/bin/sh
trap {trap_cmd} EXIT
if ! cd -P {cwd}; then
  rm -f {argv_file} {script_file}
  exit 1
fi
[ -f {live_file} ] && printf '%s\n' "$$" > {live_file}
exec 9< {argv_file} || exit 1
rm -f {argv_file} {script_file}
xargs -0 {once} /bin/sh -c {helper} <&9
"#
    );
    // Only Luvus's shell-quoted native resume command goes in this private
    // script. The reported argv always travels through the NUL file.
    if let Some(native) = native {
        script.push_str(&format!(
            r#"if [ "$(cat {live_file})" = failed ]; then
  rm -f {live_file}
  {}
fi
"#,
            native.trim_end()
        ));
    }
    script
}

pub(super) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
