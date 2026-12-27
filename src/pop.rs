//! `ccstatus pop`: open `ccstatus top` in a transient Ghostty window, for a
//! global hotkey (e.g. a Shortcuts.app "Run Shell Script" bound to a key).
//!
//! Ghostty has no keybind action that runs a command, and `open -na Ghostty
//! --args -e …` starts a second Ghostty process. Its AppleScript dictionary,
//! however, can create a window in the *running* instance with a per-surface
//! `command` — fast (~0.2 s to process start) and no extra process. The catch:
//! Ghostty forces `wait-after-command` on for every scripted command, so the
//! window would sit on a "process exited, press any key" screen when `top`
//! quits. So `pop` hands `top` a token in its environment, records the window
//! id under that token, and `top` arms a detached closer that waits for `top`'s
//! pid to go away and then closes the window via AppleScript (an exited surface
//! closes without confirmation).

use std::process::ExitCode;

/// Environment variable carrying the pop token into `top`; its presence is how
/// `top` knows it runs in a transient window and should arm the closer.
pub const TOKEN_ENV: &str = "CCSTATUS_POP";

/// Arm the closer for the current process if it was launched by `pop`
/// (no-op otherwise). Called by `top` *before* its UI runs, so even a crash
/// still closes the window.
pub fn arm_close_if_popped() {
    if let Ok(token) = std::env::var(TOKEN_ENV)
        && is_safe(&token)
    {
        macos::spawn_closer(&token, std::process::id());
    }
}

/// `ccstatus pop [--lru]`.
pub fn run(lru: bool) -> ExitCode {
    match macos::pop(lru) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("ccstatus pop: {msg}");
            ExitCode::FAILURE
        }
    }
}

/// `ccstatus --pop-close <token> <pid>`: wait for `pid` to exit, then close the
/// Ghostty window recorded under `token`. Spawned detached by `top`.
pub fn close(token: &str, pid: u32) -> ExitCode {
    if !is_safe(token) {
        return ExitCode::FAILURE;
    }
    macos::close_after_exit(token, pid)
}

/// Tokens and Ghostty ids are spliced into AppleScript literals and file
/// names; restrict them to a conservative alphabet.
fn is_safe(s: &str) -> bool {
    !s.is_empty() && s.len() <= 80 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Quote `s` as an AppleScript string literal body (caller adds the quotes).
#[cfg(any(target_os = "macos", test))]
fn applescript_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Single-quote `s` for `sh`/`bash -c` (Ghostty runs scripted commands through
/// `bash -c "exec -l …"`).
#[cfg(any(target_os = "macos", test))]
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The shell command line `pop` asks Ghostty to run.
#[cfg(any(target_os = "macos", test))]
fn top_command(exe: &str, lru: bool) -> String {
    let mut cmd = format!("{} top", shell_quote(exe));
    if lru {
        cmd.push_str(" --lru");
    }
    cmd
}

#[cfg(target_os = "macos")]
mod macos {
    use std::env;
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, ExitCode, Stdio};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::{TOKEN_ENV, applescript_escape, is_safe, top_command};
    use crate::cache;
    use crate::util::{GHOSTTY_EXE, app_running};

    /// Where `pop` records `<token> -> window id` for the closer.
    fn token_path(token: &str) -> PathBuf {
        cache::cache_dir().join("pop").join(token)
    }

    fn new_token() -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        format!("{}-{nanos}", std::process::id())
    }

    fn osascript(script: &str) -> Result<String, String> {
        let out = Command::new("osascript")
            .arg("-e")
            .arg(script)
            .output()
            .map_err(|e| format!("osascript: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub fn pop(lru: bool) -> Result<(), String> {
        // Never `tell application` an emulator that isn't running: LaunchServices
        // would start it with *our* (hotkey runner's) environment.
        if !app_running(GHOSTTY_EXE) {
            return Err("Ghostty is not running".into());
        }
        let exe = env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let exe = exe.to_str().ok_or("binary path is not UTF-8")?;
        let token = new_token();
        let script = format!(
            r#"tell application "Ghostty"
  set cfg to new surface configuration
  set command of cfg to "{cmd}"
  set environment variables of cfg to {{"{env}={token}"}}
  set w to new window with configuration cfg
  return id of w
end tell"#,
            cmd = applescript_escape(&top_command(exe, lru)),
            env = TOKEN_ENV,
        );
        let id = osascript(&script)?;
        if !is_safe(&id) {
            return Err(format!("unexpected window id from Ghostty: {id:?}"));
        }
        cache::write_atomic(&token_path(&token), &id).map_err(|e| format!("record window: {e}"))
    }

    /// Detach `ccstatus --pop-close <token> <pid>` so it outlives `top` and the
    /// pty Ghostty tears down when the window closes (setsid: no SIGHUP).
    pub fn spawn_closer(token: &str, pid: u32) {
        let Ok(exe) = env::current_exe() else {
            return;
        };
        let mut cmd = Command::new(exe);
        cmd.args(["--pop-close", token, &pid.to_string()]);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::null());
        cmd.env_remove(TOKEN_ENV);
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let _ = cmd.spawn();
    }

    fn pid_alive(pid: u32) -> bool {
        // kill(0) probes existence; EPERM would still mean "exists".
        if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }

    pub fn close_after_exit(token: &str, pid: u32) -> ExitCode {
        while pid_alive(pid) {
            thread::sleep(Duration::from_millis(100));
        }
        // `pop` writes the id right after Ghostty returns it; `top` normally
        // outlives that by seconds, but tolerate an instant quit.
        let path = token_path(token);
        let deadline = Instant::now() + Duration::from_secs(3);
        let id = loop {
            if let Ok(s) = std::fs::read_to_string(&path) {
                break s.trim().to_string();
            }
            if Instant::now() >= deadline {
                return ExitCode::FAILURE;
            }
            thread::sleep(Duration::from_millis(100));
        };
        let _ = std::fs::remove_file(&path);
        if !is_safe(&id) || !app_running(GHOSTTY_EXE) {
            return ExitCode::FAILURE;
        }
        // The surface's child has exited, so this closes without a confirmation
        // prompt. If the user already closed the window, the lookup just errors.
        let script = format!(
            r#"tell application "Ghostty"
  close window (first window whose id is "{id}")
end tell"#
        );
        match osascript(&script) {
            Ok(_) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod macos {
    use std::process::ExitCode;

    pub fn pop(_lru: bool) -> Result<(), String> {
        Err("only supported on macOS (Ghostty scripting)".into())
    }

    pub fn spawn_closer(_token: &str, _pid: u32) {}

    pub fn close_after_exit(_token: &str, _pid: u32) -> ExitCode {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_alphabet() {
        assert!(is_safe("12345-987654321"));
        assert!(is_safe("tab-group-806c97160"));
        assert!(!is_safe(""));
        assert!(!is_safe("a\"b"));
        assert!(!is_safe("../x"));
        assert!(!is_safe(&"a".repeat(81)));
    }

    #[test]
    fn command_is_shell_quoted_then_applescript_escaped() {
        let cmd = top_command("/Users/t j/o'k/ccstatus", true);
        assert_eq!(cmd, r#"'/Users/t j/o'\''k/ccstatus' top --lru"#);
        assert_eq!(top_command("/bin/ccstatus", false), "'/bin/ccstatus' top");
        assert_eq!(applescript_escape(r#"a"b\c"#), r#"a\"b\\c"#);
    }
}
