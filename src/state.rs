//! Persistent per-pane and per-session state shared between the registrar,
//! hook, and tmux-renderer modes.
//!
//! Files live under [`crate::cache::cache_dir`] (`/tmp/ccstatus-<uid>`):
//!
//! ```text
//! pane/<server_id>/<TMUX_PANE>.json    written by registrar mode
//! session/<session_id>.json            written by hook mode
//! direct-view                          beacon from the direct-terminal daemon
//! popup-view                           beacon from a popped `top`
//! pop/<token>                          Ghostty window id, `pop` to its closer
//! ```
//!
//! `<server_id>` is an 8-char hash of the tmux socket path so pane ids
//! from different tmux servers (which share a `%N` namespace) can't
//! collide. Session ids are UUIDs and globally unique, so they don't
//! need additional scoping.
//!
//! The pane and session files are JSON objects written atomically via
//! [`crate::cache::write_atomic`]. Reads tolerate missing/corrupt files by
//! returning `None`.

#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::cache;

pub const WARMTH_WARM: &str = "warm";
pub const WARMTH_COLD: &str = "cold";

#[derive(Debug, Clone)]
pub struct PaneState {
    pub session_id: String,
    pub claude_pid: u32,
    pub pane_tty: String,
    pub transcript_path: Option<String>,
    pub registered_at: i64,
    pub last_warmth: Option<String>,
    /// Pre-rendered status elements from the registrar, keyed by element
    /// name (see [`crate::config::Element`]). Raw ANSI content; the daemon
    /// pulls the elements routed to each tmux surface and composes them.
    /// The live `warmth` element is not stored — the daemon computes it.
    pub elements: HashMap<String, String>,
}

/// Per-Claude-session record. The hook owns the turn fields
/// (`last_turn_ts`, `turn_count`); the registrar owns the **presence** fields
/// (`model`, `cwd`, `context_pct_used`, `cache_read_pct`, `claude_pid`),
/// written on every render — *including outside tmux*, so a non-tmux session
/// still appears in the fleet (as a non-jumpable row). Both writers
/// read-modify-write the whole record, so each preserves the other's fields.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionState {
    pub last_turn_ts: Option<i64>,
    /// When the user last submitted a prompt (the UserPromptSubmit hook). A
    /// turn is in progress — Claude is *working* — when this is newer than
    /// `last_turn_ts`.
    pub last_prompt_ts: Option<i64>,
    /// Set when Claude raised a *blocking* notification mid-turn (a permission
    /// prompt or an elicitation) and is waiting on the user — see the
    /// `Notification` hook. A latch: it's `Some` only while the wait is pending,
    /// cleared by the next sign of forward progress (`PostToolUse`,
    /// `UserPromptSubmit`, `Stop`). Drives [`crate::fleet::Activity::NeedsInput`].
    pub last_notify_ts: Option<i64>,
    /// When the session's pane was last *viewed* — stamped by the per-session
    /// handler each tick while its tmux pane is focused. Drives the "finished
    /// while you weren't looking" attention flag: a turn completing after this
    /// (`last_turn_ts > last_view_ts`) means an unattended completion. Never
    /// written for a non-tmux session (no handler), so those clear on the next
    /// prompt instead. See [`crate::fleet::attention`].
    pub last_view_ts: Option<i64>,
    /// The prompt-cache TTL Anthropic granted this session, in seconds, inferred
    /// from the most recent turn's cache-creation tier (3600 = the 1-hour cache
    /// on subscription plans; 300 = the 5-minute cache for API keys). `None`
    /// until a turn writes cache; the warmth indicator then defaults to 300.
    pub cache_ttl_secs: Option<i64>,
    pub model: Option<String>,
    pub turn_count: u64,
    pub context_pct_used: Option<u32>,
    pub cache_read_pct: Option<u32>,
    /// Working directory (presence). Plain text, unlike the pane's rendered
    /// `cwd` element.
    pub cwd: Option<String>,
    /// The Claude process pid (presence) — the fleet's liveness anchor for
    /// sessions with no pane file (i.e. outside tmux).
    pub claude_pid: Option<u32>,
    /// `TERM_PROGRAM` of the hosting terminal (`iTerm.app`, `Apple_Terminal`,
    /// `tmux`, …). Lets the fleet raise the OS window for a non-tmux Claude.
    pub term_program: Option<String>,
    /// `ITERM_SESSION_ID` (`wNtNpN:GUID`) when hosted directly in iTerm2 — the
    /// addressable handle for an iTerm2 window jump (see [`crate::window`]).
    pub iterm_session_id: Option<String>,
    /// The graphical display backing the session (`WAYLAND_DISPLAY`, else
    /// `DISPLAY`), or `None` when there is none (a headless/SSH Claude). On
    /// Linux this is what makes a non-tmux session window-jumpable: with no
    /// display there is no window to raise (see [`crate::window`]).
    pub display: Option<String>,
    /// Whether Claude Code's own terminal-title writing is disabled for this
    /// session (`CLAUDE_CODE_DISABLE_TERMINAL_TITLE`). When it is, the tab title
    /// is free for the direct-terminal daemon to stamp the activity flag into;
    /// when it isn't, Claude Code owns the title and the daemon stays out of it
    /// (it fights nobody — see [`crate::surface`]).
    pub cc_title_disabled: bool,
    /// The Ghostty scripting terminal `id` for this session's surface, learned
    /// by the daemon's title handshake and persisted here so a window jump can
    /// address the terminal directly — the Ghostty analog of
    /// [`iterm_session_id`](Self::iterm_session_id), and title-independent so the
    /// jump stays precise even when Claude Code owns the tab title.
    pub ghostty_id: Option<String>,
}

pub fn pane_path(server_id: &str, pane_id: &str) -> PathBuf {
    cache::cache_dir()
        .join("pane")
        .join(sanitize(server_id))
        .join(format!("{}.json", sanitize(pane_id)))
}

pub fn session_path(session_id: &str) -> PathBuf {
    cache::cache_dir()
        .join("session")
        .join(format!("{}.json", sanitize(session_id)))
}

pub fn read_pane(server_id: &str, pane_id: &str) -> Option<PaneState> {
    let text = std::fs::read_to_string(pane_path(server_id, pane_id)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let elements = v
        .get("elements")
        .and_then(|x| x.as_object())
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    Some(PaneState {
        session_id: v.get("session_id")?.as_str()?.to_string(),
        claude_pid: u32::try_from(v.get("claude_pid")?.as_u64()?).ok()?,
        pane_tty: v.get("pane_tty")?.as_str()?.to_string(),
        transcript_path: v
            .get("transcript_path")
            .and_then(|x| x.as_str())
            .map(str::to_string),
        registered_at: v.get("registered_at")?.as_i64()?,
        last_warmth: v
            .get("last_warmth")
            .and_then(|x| x.as_str())
            .map(str::to_string),
        elements,
    })
}

pub fn write_pane(server_id: &str, pane_id: &str, s: &PaneState) -> std::io::Result<()> {
    let v = json!({
        "session_id": s.session_id,
        "claude_pid": s.claude_pid,
        "pane_tty": s.pane_tty,
        "transcript_path": s.transcript_path,
        "registered_at": s.registered_at,
        "last_warmth": s.last_warmth,
        "elements": s.elements,
    });
    cache::write_atomic(&pane_path(server_id, pane_id), &v.to_string())
}

pub fn read_session(session_id: &str) -> Option<SessionState> {
    let text = std::fs::read_to_string(session_path(session_id)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    Some(SessionState {
        last_turn_ts: v.get("last_turn_ts").and_then(|x| x.as_i64()),
        last_prompt_ts: v.get("last_prompt_ts").and_then(|x| x.as_i64()),
        last_notify_ts: v.get("last_notify_ts").and_then(|x| x.as_i64()),
        last_view_ts: v.get("last_view_ts").and_then(|x| x.as_i64()),
        cache_ttl_secs: v.get("cache_ttl_secs").and_then(|x| x.as_i64()),
        model: v.get("model").and_then(|x| x.as_str()).map(str::to_string),
        turn_count: v.get("turn_count").and_then(|x| x.as_u64()).unwrap_or(0),
        context_pct_used: v
            .get("context_pct_used")
            .and_then(|x| x.as_u64())
            .and_then(|n| u32::try_from(n).ok()),
        cache_read_pct: v
            .get("cache_read_pct")
            .and_then(|x| x.as_u64())
            .and_then(|n| u32::try_from(n).ok()),
        cwd: v.get("cwd").and_then(|x| x.as_str()).map(str::to_string),
        claude_pid: v
            .get("claude_pid")
            .and_then(|x| x.as_u64())
            .and_then(|n| u32::try_from(n).ok()),
        term_program: v
            .get("term_program")
            .and_then(|x| x.as_str())
            .map(str::to_string),
        iterm_session_id: v
            .get("iterm_session_id")
            .and_then(|x| x.as_str())
            .map(str::to_string),
        display: v
            .get("display")
            .and_then(|x| x.as_str())
            .map(str::to_string),
        cc_title_disabled: v
            .get("cc_title_disabled")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        ghostty_id: v
            .get("ghostty_id")
            .and_then(|x| x.as_str())
            .map(str::to_string),
    })
}

pub fn write_session(session_id: &str, s: &SessionState) -> std::io::Result<()> {
    let v = json!({
        "last_turn_ts": s.last_turn_ts,
        "last_prompt_ts": s.last_prompt_ts,
        "last_notify_ts": s.last_notify_ts,
        "last_view_ts": s.last_view_ts,
        "cache_ttl_secs": s.cache_ttl_secs,
        "model": s.model,
        "turn_count": s.turn_count,
        "context_pct_used": s.context_pct_used,
        "cache_read_pct": s.cache_read_pct,
        "cwd": s.cwd,
        "claude_pid": s.claude_pid,
        "term_program": s.term_program,
        "iterm_session_id": s.iterm_session_id,
        "display": s.display,
        "cc_title_disabled": s.cc_title_disabled,
        "ghostty_id": s.ghostty_id,
    });
    cache::write_atomic(&session_path(session_id), &v.to_string())
}

/// Mark `session_id` as viewed *now* (`last_view_ts`). The one writer behind
/// every "you are looking at this session" signal: the tmux handler's focused
/// pane, the direct-terminal daemon's frontmost surface, and a `top` jump (so
/// switching is recorded the instant it happens, before any daemon tick notices
/// the focus change). Drives the attention flag and `top`'s recency order.
pub fn stamp_view(session_id: &str) {
    if let Some(mut s) = read_session(session_id) {
        s.last_view_ts = Some(crate::util::now_unix());
        let _ = write_session(session_id, &s);
    }
}

/// How long the direct-view beacon stays trusted: the surface daemon rewrites
/// it every poll (1 s frontmost, 3 s backgrounded), so a beacon older than this
/// means the daemon is gone and the tmux handler falls back to its own view.
const DIRECT_VIEW_TTL: Duration = Duration::from_secs(8);

/// How long the popup beacon stays trusted. `top` rewrites it on every refresh;
/// it is left to expire on exit, so that it covers the gap until the daemon's
/// next poll (up to 3 s) sees where the jump landed.
const POPUP_VIEW_TTL: Duration = Duration::from_secs(4);

fn direct_view_path(dir: &Path) -> PathBuf {
    dir.join("direct-view")
}

fn popup_view_path(dir: &Path) -> PathBuf {
    dir.join("popup-view")
}

/// Written by the direct-terminal daemon each poll: whether the frontmost
/// emulator's focused tab is one of its Claude surfaces. The tmux handler reads
/// it (see [`tmux_covered`]) so a tmux pane that tmux still calls
/// "focused" isn't stamped as viewed while you're actually looking at a Claude
/// in a plain terminal window — which would pin it to the top of `top`'s
/// recency order.
pub fn publish_direct_view(viewed: bool) {
    let path = direct_view_path(&cache::cache_dir());
    let want = if viewed { "1" } else { "0" };
    match fs::read_to_string(&path) {
        Ok(cur) if cur == want => {
            let _ = cache::touch(&path);
        }
        _ => {
            let _ = cache::write_atomic(&path, want);
        }
    }
}

/// Written by a popped `top` while it runs: its window is in front, so nothing
/// behind it is being viewed. Without this, tmux's "focused" pane would climb
/// the recency order while you're choosing from it.
pub fn publish_popup_view() {
    let _ = cache::touch(&popup_view_path(&cache::cache_dir()));
}

/// Whether something other than tmux is provably on screen right now: a
/// direct-terminal Claude surface or a `ccstatus pop` window. Absent or stale
/// beacons read as `false`, so tmux-only setups behave as before.
///
/// This can't see every case: with a browser or a plain shell tab in front, no
/// beacon is set and tmux's focused pane still counts as viewed.
pub fn tmux_covered() -> bool {
    tmux_covered_in(&cache::cache_dir())
}

fn tmux_covered_in(dir: &Path) -> bool {
    let direct = direct_view_path(dir);
    cache::is_fresh(&popup_view_path(dir), POPUP_VIEW_TTL)
        || (cache::is_fresh(&direct, DIRECT_VIEW_TTL)
            && fs::read_to_string(&direct).is_ok_and(|s| s.trim() == "1"))
}

pub fn remove_pane(server_id: &str, pane_id: &str) {
    let _ = std::fs::remove_file(pane_path(server_id, pane_id));
}

/// The pane/surface ids with state under `server_id` (the `.json` basenames in
/// `pane/<server_id>/`). Ids are already filename-safe (they came from
/// [`sanitize`] on write), so they round-trip back through [`read_pane`]. Empty
/// when the server has no directory yet.
pub fn list_panes(server_id: &str) -> Vec<String> {
    let dir = cache::cache_dir().join("pane").join(sanitize(server_id));
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            e.file_name()
                .to_string_lossy()
                .strip_suffix(".json")
                .map(str::to_string)
        })
        .collect()
}

/// Strip path separators and other awkward characters so that an externally
/// supplied id can't escape the state directory or break shell substitution.
/// tmux pane ids look like `%5`; session ids are UUID-ish; both survive.
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '/' | '\\' | '\0' | '\n' | '\r' | '\t' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmux_is_covered_by_a_direct_view_or_a_popup() {
        let dir = std::env::temp_dir().join(format!("ccstatus-covered-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(!tmux_covered_in(&dir));
        fs::write(direct_view_path(&dir), "0").unwrap();
        assert!(!tmux_covered_in(&dir));
        fs::write(direct_view_path(&dir), "1").unwrap();
        assert!(tmux_covered_in(&dir));
        fs::write(direct_view_path(&dir), "0").unwrap();
        fs::write(popup_view_path(&dir), "").unwrap();
        assert!(tmux_covered_in(&dir));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sanitize_keeps_tmux_pane_format() {
        assert_eq!(sanitize("%5"), "%5");
        assert_eq!(sanitize("%123"), "%123");
    }

    #[test]
    fn sanitize_keeps_uuid_format() {
        assert_eq!(
            sanitize("0123abcd-89ef-4567-89ab-cdef01234567"),
            "0123abcd-89ef-4567-89ab-cdef01234567"
        );
    }

    #[test]
    fn sanitize_strips_separators() {
        assert_eq!(sanitize("../etc/passwd"), ".._etc_passwd");
        assert_eq!(sanitize("a\nb"), "a_b");
    }
}
