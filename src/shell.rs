#[cfg(unix)]
use std::ffi::OsString;
use std::{collections::HashMap, path::Path};

pub fn prompt_token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 16];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Could not create the shell integration token"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn integration_dir(prefix: &str) -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

fn bash_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    let path = if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.into_owned()
    };
    path.replace('\'', "'\\''")
}

/// Prefer native OpenSSH in ConPTY-backed Git Bash sessions. The MSYS2 SSH
/// client can exit with `poll: No error` on a console resize (Git for Windows
/// #6413). Install the function at the first prompt, after login profiles,
/// while leaving user aliases/functions and the inherited prompt hook intact.
fn windows_bash_prompt(inherited: &str, native_ssh: Option<&Path>, token: &str) -> String {
    let ssh = native_ssh.map_or_else(String::new, |path| {
        let path = bash_path(path);
        format!(
            "if ! declare -F ssh >/dev/null && ! alias ssh >/dev/null 2>&1; then\n\
             function ssh {{ MSYS2_ARG_CONV_EXCL='*' command '{path}' \"$@\"; }}\n\
             fi\n"
        )
    });
    format!(
        "{inherited}\n__vyber_status=$?; {ssh}\
         if [[ ${{__vyber_prompt_mark:-0}} == 0 ]]; then\n\
         __vyber_prompt_mark=1; __vyber_prompt_title=__VYBER_CWD__\n\
         else\n\
         __vyber_prompt_mark=0; __vyber_prompt_title=__VYBER_CWD2__\n\
         fi\n\
         printf '\\033]0;%s{token};%s\\007' \"$__vyber_prompt_title\" \"$(pwd -W)\"; (exit \"$__vyber_status\")"
    )
}

pub fn bash_integration(
    env: &mut HashMap<String, String>,
    native_ssh: Option<&Path>,
    token: &str,
) -> anyhow::Result<tempfile::TempDir> {
    let inherited = std::env::var("PROMPT_COMMAND").unwrap_or_default();
    let script = if cfg!(windows) {
        env.insert("CHERE_INVOKING".into(), "1".into());
        windows_bash_prompt(&inherited, native_ssh, token)
    } else {
        let reset = crate::pty::UNIX_PROMPT_RESET;
        format!(
            r#"{inherited}
__vyber_status=$?
builtin printf '%s' '{reset}'
if [[ $PWD != *[[:cntrl:]]* ]]; then
    builtin printf '\033]777;vyber;{token};%s\007' "$PWD"
fi
(exit "$__vyber_status")
"#
        )
    };
    // Keep the token out of exported variables inherited by programs such as ssh.
    let directory = integration_dir("vyber-bash-")?;
    let path = directory.path().join("prompt.bash");
    std::fs::write(&path, script)?;
    env.insert(
        "PROMPT_COMMAND".into(),
        format!("builtin source '{}'", bash_path(&path)),
    );
    Ok(directory)
}

#[cfg(unix)]
pub fn zsh_integration(
    env: &mut HashMap<String, String>,
    original_zdotdir: Option<OsString>,
    token: &str,
) -> anyhow::Result<tempfile::TempDir> {
    let directory = integration_dir("vyber-zsh-")?;
    std::fs::write(
        directory.path().join(".zshenv"),
        include_str!("../assets/shell-integration/zsh.zsh")
            .replace("@VYBER_PROMPT_TOKEN@", token)
            .replace("@VYBER_PROMPT_RESET@", crate::pty::UNIX_PROMPT_RESET),
    )?;
    for name in [".zprofile", ".zshrc", ".zlogin"] {
        let finish = match name {
            ".zshrc" => {
                "if [[ $HISTFILE == $__vyber_integration_dir/.zsh_history ]]; then\n    HISTFILE=$__vyber_user_zdotdir/.zsh_history\nfi\n__vyber_install_hooks\nif [[ -o login ]]; then\n    ZDOTDIR=$__vyber_integration_dir\nfi\n"
            }
            ".zlogin" => "__vyber_install_hooks\n",
            _ => "ZDOTDIR=$__vyber_integration_dir\n",
        };
        std::fs::write(
            directory.path().join(name),
            format!(
                "__vyber_restore_zdotdir\n[[ -r ${{ZDOTDIR:-$HOME}}/{name} ]] && builtin source \"${{ZDOTDIR:-$HOME}}/{name}\"\n__vyber_remember_zdotdir\n{finish}"
            ),
        )?;
    }
    env.insert(
        "ZDOTDIR".into(),
        directory.path().to_string_lossy().into_owned(),
    );
    if let Some(original) = original_zdotdir {
        env.insert(
            "VYBER_ORIGINAL_ZDOTDIR".into(),
            original.to_string_lossy().into_owned(),
        );
    }
    Ok(directory)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::pty::OscParser;

    #[cfg(unix)]
    #[test]
    fn windows_bash_ssh_hook_preserves_arguments_overrides_and_exit_status() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let ssh = dir.path().join("native ssh's client");
        std::fs::write(
            &ssh,
            "#!/bin/sh\ntest \"$MSYS2_ARG_CONV_EXCL\" = '*' || exit 91\nprintf '<%s>\\n' \"$@\"\nexit 23\n",
        )?;
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755))?;
        let hook =
            windows_bash_prompt("printf 'INHERITED\\n'; (exit 17)", Some(&ssh), "test-shell");
        for (setup, invocation, expected) in [
            (
                "",
                "ssh -t 'user@host' '/usr/bin/program' 'argument with spaces'; test $? = 23 && test \"$MSYS2_ARG_CONV_EXCL\" = sentinel",
                "<-t>\n<user@host>\n</usr/bin/program>\n<argument with spaces>",
            ),
            (
                "ssh() { printf 'USER_FUNCTION\\n'; }",
                "ssh",
                "USER_FUNCTION",
            ),
            (
                "alias ssh=\"printf 'USER_ALIAS\\\\n'\"",
                "eval ssh",
                "USER_ALIAS",
            ),
        ] {
            let output = std::process::Command::new("bash")
                .args(["--noprofile", "--norc", "-c",
                    "MSYS2_ARG_CONV_EXCL=sentinel; shopt -s expand_aliases; pwd() { builtin pwd; }; eval \"$1\"; eval \"$2\"; test $? = 17 || exit 90; eval \"$2\"; eval \"$3\"",
                    "vyber-test", setup, &hook, invocation])
                .output()?;
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{setup}: {output:?}");
            assert!(
                text.contains("INHERITED") && text.contains(expected),
                "{text}"
            );
            let markers = OscParser::default().feed(&output.stdout);
            assert_eq!(markers.len(), 2, "{markers:?}");
            assert!(markers[0].starts_with("0;__VYBER_CWD__test-shell;"));
            assert!(markers[1].starts_with("0;__VYBER_CWD2__test-shell;"));
        }
        // An absent Windows client leaves the shell's normal SSH resolution alone.
        let output = std::process::Command::new("bash")
            .args([
                "--noprofile",
                "--norc",
                "-c",
                "pwd() { builtin pwd; }; eval \"$1\"; ! declare -F ssh",
                "vyber-test",
                &windows_bash_prompt("", None, "test-shell"),
            ])
            .output()?;
        assert!(output.status.success(), "{output:?}");
        Ok(())
    }

    #[test]
    fn zsh_preserves_profiles_and_reports_directory_changes() -> anyhow::Result<()> {
        let profiles = tempfile::tempdir()?;
        let root = tempfile::tempdir()?;
        let root_path = root.path().canonicalize()?;
        let target = root_path.join("Çalışma alanı % #");
        std::fs::create_dir(&target)?;
        for name in [".zshenv", ".zprofile", ".zshrc", ".zlogin"] {
            std::fs::write(
                profiles.path().join(name),
                format!("VYBER_STARTUP_ORDER+=\"{name} \"\n"),
            )?;
        }
        std::fs::write(
            profiles.path().join(".zshrc"),
            "VYBER_STARTUP_ORDER+=\".zshrc \"\ntypeset VYBER_PROFILE_VALUE=preserved\nfunction user_prompt_hook() { :; }\nprecmd_functions=(user_prompt_hook)\n",
        )?;
        let mut env = HashMap::new();
        let _integration = zsh_integration(
            &mut env,
            Some(profiles.path().as_os_str().to_owned()),
            "test-shell",
        )?;
        let output = std::process::Command::new("/bin/zsh")
            .args([
                "-l",
                "-i",
                "-c",
                r#"
                [[ $VYBER_STARTUP_ORDER == '.zshenv .zprofile .zshrc .zlogin ' ]] || exit 10
                [[ $ZDOTDIR == $VYBER_TEST_PROFILES ]] || exit 11
                [[ $HISTFILE != */vyber-zsh-*/.zsh_history ]] || exit 12
                [[ ${precmd_functions[(Ie)user_prompt_hook]} -gt 0 ]] || exit 13
                [[ ${#${(M)precmd_functions:#__vyber_prompt}} == 1 ]] || exit 14
                [[ $VYBER_PROFILE_VALUE == preserved ]] || exit 16
                cd -- "$VYBER_TEST_TARGET" || exit 15
                print -r -- 'VYBER_TEST_DONE'
                __vyber_prompt
            "#,
            ])
            .current_dir(&root_path)
            .envs(env)
            .env("VYBER_TEST_PROFILES", profiles.path())
            .env("VYBER_TEST_TARGET", &target)
            .env("TERM_PROGRAM", "Vyber")
            .env("TERM", "xterm-256color")
            .output()?;
        assert!(
            output.status.success(),
            "zsh failed: {:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let messages = OscParser::default().feed(&output.stdout);
        let directories = messages
            .iter()
            .filter_map(|message| {
                url::Url::parse(message.strip_prefix("777;vyber;test-shell;")?)
                    .ok()?
                    .to_file_path()
                    .ok()
            })
            .collect::<Vec<_>>();
        assert!(directories.contains(&root_path), "{messages:?}");
        assert!(directories.contains(&target), "{messages:?}");
        let text = String::from_utf8_lossy(&output.stdout);
        let (cd, prompt) = text.split_once("VYBER_TEST_DONE\n").unwrap();
        assert!(!cd.contains(crate::pty::UNIX_PROMPT_RESET));
        assert!(prompt.starts_with(crate::pty::UNIX_PROMPT_RESET));
        Ok(())
    }
}
