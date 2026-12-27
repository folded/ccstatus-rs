use std::env;

use crate::hooks::HookKind;

pub struct Config {
    pub cwd: bool,
    pub git: bool,
    pub tokens: bool,
    pub effort: bool,
    pub limits: bool,
    pub cli_version: bool,
    pub heatmap: bool,
    pub updates: bool,
}

impl Default for Config {
    fn default() -> Self {
        let heatmap = env::var("STATUSLINE_HEATMAP").as_deref().unwrap_or("true") != "false";
        let updates = env::var("STATUSLINE_CHECK_UPDATES")
            .as_deref()
            .unwrap_or("false")
            == "true";
        Self {
            cwd: true,
            git: true,
            tokens: true,
            effort: true,
            limits: true,
            cli_version: true,
            heatmap,
            updates,
        }
    }
}

pub enum ParseOutcome {
    Run(Config),
    Hook(HookKind),
    /// Run the per-session control-mode handler that drives the status bar
    /// for the given tmux session. Spawned on demand by the registrar.
    Handler(String),
    /// Manually reset the tmux bar to defaults (unset every
    /// `status-format[N]`, clear the `@ccstatus-active` sentinel, set
    /// `status` to `on`). For cleaning up a polluted bar when no
    /// daemon is running.
    TmuxReset,
    Install,
    /// Run the singleton direct-terminal title daemon (Ghostty/iTerm2/
    /// Terminal.app). Spawned on demand by the registrar; not meant to be run
    /// by hand.
    SurfaceDaemon,
    /// Interactive aggregate view of every live Claude session, with
    /// jump-to-session. `lru` orders by most-recently-seen (tab-switcher) rather
    /// than by triage urgency.
    Top {
        lru: bool,
    },
    /// Open `top` in a transient Ghostty window (for a global hotkey).
    Pop {
        lru: bool,
    },
    /// Closer spawned by a popped `top`: wait for `pid` to exit, then close
    /// the Ghostty window recorded under `token`. Not meant to be run by hand.
    PopClose {
        token: String,
        pid: u32,
    },
    /// Follow the backend daemon logs live (merged, tagged by source).
    Log,
    Help,
    Version,
    Error(String),
}

pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> ParseOutcome {
    let mut cfg = Config::default();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--no-cwd" => {
                cfg.cwd = false;
                cfg.git = false;
            }
            "--no-git" => cfg.git = false,
            "--no-tokens" => cfg.tokens = false,
            "--no-effort" => cfg.effort = false,
            "--no-limits" => cfg.limits = false,
            "--no-cli-version" => cfg.cli_version = false,
            "--no-heatmap" => cfg.heatmap = false,
            "--heatmap" => cfg.heatmap = true,
            "--updates" => cfg.updates = true,
            "--no-updates" => cfg.updates = false,
            "--install" => return ParseOutcome::Install,
            "--session" => match iter.next() {
                Some(s) if !s.is_empty() => return ParseOutcome::Handler(s),
                _ => return ParseOutcome::Error("--session requires a tmux session id".into()),
            },
            "--tmux-reset" => return ParseOutcome::TmuxReset,
            "--surface-daemon" => return ParseOutcome::SurfaceDaemon,
            "top" => {
                return match parse_order("top", iter, false) {
                    Ok(lru) => ParseOutcome::Top { lru },
                    Err(outcome) => outcome,
                };
            }
            "pop" => {
                // A hotkey popup is a tab switcher, so it orders by recency unless
                // asked for the triage order.
                return match parse_order("pop", iter, true) {
                    Ok(lru) => ParseOutcome::Pop { lru },
                    Err(outcome) => outcome,
                };
            }
            "--pop-close" => {
                return match (iter.next(), iter.next().and_then(|p| p.parse().ok())) {
                    (Some(token), Some(pid)) if !token.is_empty() => {
                        ParseOutcome::PopClose { token, pid }
                    }
                    _ => ParseOutcome::Error("--pop-close requires <token> <pid>".into()),
                };
            }
            "log" => return ParseOutcome::Log,
            "--hook" => {
                let kind = match iter.next().as_deref() {
                    Some("stop") => HookKind::Stop,
                    Some("user-prompt-submit") => HookKind::UserPromptSubmit,
                    Some("notification") => HookKind::Notification,
                    Some("post-tool-use") => HookKind::PostToolUse,
                    Some(other) => {
                        return ParseOutcome::Error(format!("unknown hook kind: {other}"));
                    }
                    None => {
                        return ParseOutcome::Error(
                            "--hook requires a kind (e.g. --hook stop)".into(),
                        );
                    }
                };
                return ParseOutcome::Hook(kind);
            }
            "-h" | "--help" => return ParseOutcome::Help,
            "-V" | "--version" => return ParseOutcome::Version,
            other => return ParseOutcome::Error(format!("unknown argument: {other}")),
        }
    }
    ParseOutcome::Run(cfg)
}

/// The flags `top` and `pop` share: `--lru` / `--triage` pick the order (the
/// last one wins). `Err` is the outcome to return instead of running.
fn parse_order(
    cmd: &str,
    args: impl Iterator<Item = String>,
    default_lru: bool,
) -> Result<bool, ParseOutcome> {
    let mut lru = default_lru;
    for arg in args {
        match arg.as_str() {
            "--lru" => lru = true,
            "--triage" => lru = false,
            "-h" | "--help" => return Err(ParseOutcome::Help),
            other => {
                return Err(ParseOutcome::Error(format!(
                    "unknown argument for {cmd}: {other}"
                )));
            }
        }
    }
    Ok(lru)
}

pub const HELP: &str = "\
ccstatus - status line for Claude Code

Usage: ccstatus [OPTIONS]

Reads the Claude Code session JSON from stdin and prints a status line.

Options:
  --no-cwd          Hide current directory (also hides git info)
  --no-git          Hide git branch and diff stats
  --no-tokens       Hide token usage block
  --no-effort       Hide reasoning effort label
  --no-limits       Hide rate-limit and quota info
  --no-cli-version  Hide installed Claude CLI version
  --no-heatmap      Hide the per-day token-usage heatmap rows
  --updates         Check for newer ccstatus releases (off by default)
  --no-updates      Disable update check (default)
  top [--lru]       Interactive table of every live Claude session, with
                    jump-to-session (Enter). Quit with q. --lru orders by
                    most-recently-seen (tab-switcher) instead of by urgency;
                    s flips the order while running.
  log               Follow the backend daemon logs live (tmux handlers and
                    the direct-terminal daemon), merged and tagged by source.
  pop [--triage]    Open `top` in a new window of the running Ghostty (macOS),
                    closed again when `top` quits. Bind it to a global hotkey
                    (e.g. a Shortcuts.app Run Shell Script) for a fleet popup.
                    Ordered by recency (alt-tab) unless --triage.
  --install         Wire this binary into ~/.claude/settings.json
                    (statusLine + activity hooks) and exit
  --hook <kind>     Run as a Claude Code hook (kinds: stop,
                    user-prompt-submit, notification, post-tool-use)
  --session <id>    Run the per-session control-mode handler for tmux
                    session <id>. Spawned automatically by the registrar;
                    not meant to be run by hand.
  --surface-daemon  Run the direct-terminal title daemon (stamps tab titles
                    with the activity flag for Ghostty/iTerm2/Terminal.app).
                    Spawned automatically; not run by hand.
  --tmux-reset      Restore the global status bar to tmux defaults
                    (status-format[0] window list, higher slots unset,
                    status=on). Cleans up after a crashed daemon.
  -h, --help        Show this help and exit
  -V, --version     Show ccstatus version and exit

Environment:
  STATUSLINE_HEATMAP=false         Same as --no-heatmap
  STATUSLINE_CHECK_UPDATES=true    Same as --updates
  CLAUDE_CODE_EFFORT_LEVEL=<lvl>   Fallback effort level when not in input

CLI flags take precedence over environment variables.
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_and_pop_parse_order_flags_strictly() {
        let parse = |s: &str| parse_args(s.split(' ').map(String::from));
        assert!(matches!(parse("top"), ParseOutcome::Top { lru: false }));
        assert!(matches!(
            parse("top --lru"),
            ParseOutcome::Top { lru: true }
        ));
        assert!(matches!(parse("pop"), ParseOutcome::Pop { lru: true }));
        assert!(matches!(
            parse("pop --triage"),
            ParseOutcome::Pop { lru: false }
        ));
        assert!(matches!(parse("pop --help"), ParseOutcome::Help));
        assert!(matches!(parse("pop --nope"), ParseOutcome::Error(_)));
    }
}
