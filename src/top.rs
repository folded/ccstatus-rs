//! `ccstatus top` — an interactive aggregate view of every live Claude
//! session, with "take me to this Claude" (jump).
//!
//! A poll-driven aggregate surface: it reads the whole state dir via
//! [`crate::fleet`] (no tmux focus needed), renders a table, and on Enter
//! jumps to the selected session's pane. Same-server jumps go straight through
//! the [`crate::tmux`] seam; cross-server jumps route through that server's
//! handler (which lives in the right tmux environment) via
//! [`crate::ipc::notify_focus`].
//!
//! Built on `ratatui` (with its bundled `crossterm` backend): the `Table`
//! widget owns column layout, truncation, and selection, and ratatui's
//! double-buffered renderer owns the redraw — so there's no hand-rolled
//! cursor/clear/width bookkeeping here.

use std::io::{self, IsTerminal, Stdout};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::Terminal;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::prelude::CrosstermBackend;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Row, Table, TableState};

use crate::fleet::{self, Activity, SessionView};
use crate::ipc;
use crate::state;
use crate::tmux::{self, Tmux};
use crate::usage;
use crate::window;

/// How often the table re-reads the state dir (also the input poll timeout, so
/// keys stay responsive while we wait for the next refresh). Short, so the
/// recency (`--lru`) order settles quickly after you switch sessions — the view
/// stamps it sorts on are only refreshed on the daemons' tick.
const REFRESH: Duration = Duration::from_millis(600);

// Truecolor palette, mirroring `crate::color` for the ANSI statusline.
const C_BLUE: Color = Color::Rgb(0, 153, 255);
const C_ORANGE: Color = Color::Rgb(255, 176, 85);
const C_GREEN: Color = Color::Rgb(0, 160, 0);
const C_CYAN: Color = Color::Rgb(46, 149, 153);
const C_WHITE: Color = Color::Rgb(220, 220, 220);
const C_RED: Color = Color::Rgb(255, 85, 85);
const C_YELLOW: Color = Color::Rgb(230, 200, 0);

fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

type Term = Terminal<CrosstermBackend<Stdout>>;

pub fn run(lru: bool) -> ExitCode {
    // Launched by `ccstatus pop`? Arm the window closer before the UI runs so
    // the transient window goes away however we exit.
    crate::pop::arm_close_if_popped();
    match run_inner(lru) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ccstatus top: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Collect the fleet, ordered for the active mode: recency (most-recently-seen
/// first — tab-switcher) when `lru`, else the triage order `fleet::collect`
/// already applies.
fn collect(lru: bool) -> Vec<SessionView> {
    // Runs at every refresh, which keeps the beacon fresh.
    if crate::pop::is_popped() {
        state::publish_popup_view();
    }
    let mut views = fleet::collect();
    if lru {
        views.sort_by(|a, b| {
            b.last_seen
                .cmp(&a.last_seen)
                .then_with(|| a.claude_session.cmp(&b.claude_session))
        });
    }
    views
}

fn run_inner(lru: bool) -> io::Result<()> {
    if !io::stdout().is_terminal() {
        return Err(io::Error::other("not a terminal"));
    }
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    terminal.hide_cursor()?;

    let res = event_loop(&mut terminal, lru);

    // Restore the terminal regardless of how the loop ended.
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    res
}

fn event_loop(terminal: &mut Term, lru: bool) -> io::Result<()> {
    let mut lru = lru;
    let my_server = tmux::server_id();
    let mut views = collect(lru);
    let mut state = TableState::default();
    // Tab-switcher: start on the *second* row (the session you were in before
    // this one), like alt-tab — so a bare invoke+Enter flips you back. Triage
    // starts on the top (most urgent) row.
    state.select(selected_index(if lru { 1 } else { 0 }, views.len()));
    let mut last_refresh = Instant::now();

    loop {
        terminal.draw(|f| ui(f, &views, &mut state, my_server.as_deref(), lru))?;

        // Block for input only until the next scheduled refresh.
        let timeout = REFRESH.saturating_sub(last_refresh.elapsed());
        if event::poll(timeout)?
            && let Event::Key(k) = event::read()?
            && matches!(k.kind, KeyEventKind::Press | KeyEventKind::Repeat)
        {
            match k.code {
                KeyCode::Char('q') | KeyCode::Esc => break,
                KeyCode::Char('j') | KeyCode::Down => move_selection(&mut state, &views, 1),
                KeyCode::Char('k') | KeyCode::Up => move_selection(&mut state, &views, -1),
                KeyCode::Char('r') => {
                    refresh(&mut views, &mut state, lru);
                    last_refresh = Instant::now();
                }
                KeyCode::Char('s') => {
                    // Flip triage <-> recent.
                    lru = !lru;
                    refresh(&mut views, &mut state, lru);
                    last_refresh = Instant::now();
                }
                KeyCode::Enter => {
                    if let Some(v) = state.selected().and_then(|i| views.get(i))
                        && v.jumpable
                    {
                        jump(v, my_server.as_deref());
                        break; // jumping switches the client away; nothing to show
                    }
                }
                _ => {}
            }
        }

        if last_refresh.elapsed() >= REFRESH {
            refresh(&mut views, &mut state, lru);
            last_refresh = Instant::now();
        }
    }
    Ok(())
}

/// Perform the jump. In tmux: same server as us → straight through the tmux
/// seam (fast); a different server (or we're not in tmux) → route through that
/// server's handler, which runs in the correct tmux environment. Not in tmux:
/// raise the hosting OS terminal window (iTerm2/Terminal). Caller gates on
/// `jumpable`, so at least one path applies.
fn jump(v: &SessionView, my_server: Option<&str>) {
    // Record a switch as it happens: the target is what you're about to look at, so it
    // becomes the most recent session (alt-tab order) and its attention flag
    // clears — without waiting for a daemon tick to notice the focus change
    // (which, for a direct terminal, needs the emulator probe to catch up).
    if let Some(addr) = &v.address {
        if my_server == Some(addr.server_id.as_str()) {
            tmux::CliTmux.focus_pane(&addr.pane_id);
        } else {
            ipc::notify_focus(&addr.server_id, &addr.pane_id);
        }
        state::stamp_view(&v.claude_session);
        return;
    }
    if let Some(w) = &v.window
        && window::focus(w)
    {
        state::stamp_view(&v.claude_session);
    }
}

// ---- selection -----------------------------------------------------------

/// The valid selection for a list of `len` rows given a desired index: `None`
/// when empty, else clamped into range.
fn selected_index(want: usize, len: usize) -> Option<usize> {
    (len > 0).then(|| want.min(len - 1))
}

fn move_selection(state: &mut TableState, views: &[SessionView], delta: i64) {
    if views.is_empty() {
        state.select(None);
        return;
    }
    let cur = state.selected().unwrap_or(0) as i64;
    let next = (cur + delta).clamp(0, views.len() as i64 - 1) as usize;
    state.select(Some(next));
}

/// Re-read the fleet, keeping the selected *session* selected wherever it moved
/// to, so a re-sort can't put another one under the cursor just before Enter.
fn refresh(views: &mut Vec<SessionView>, state: &mut TableState, lru: bool) {
    let next = collect(lru);
    state.select(reselect(views, state.selected(), &next));
    *views = next;
}

/// The row in `next` of the session selected in `prev`, or the same index
/// (clamped) if that session is gone.
fn reselect(prev: &[SessionView], selected: Option<usize>, next: &[SessionView]) -> Option<usize> {
    let want = selected.unwrap_or(0);
    prev.get(want)
        .and_then(|p| {
            next.iter()
                .position(|v| v.claude_session == p.claude_session)
        })
        .or_else(|| selected_index(want, next.len()))
}

// ---- rendering -----------------------------------------------------------

fn ui(
    f: &mut Frame,
    views: &[SessionView],
    state: &mut TableState,
    my_server: Option<&str>,
    lru: bool,
) {
    let [header, divider, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(f.area());

    f.render_widget(Paragraph::new(header_line(views)), header);
    f.render_widget(divider_line(divider), divider);

    if views.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled("No live Claude sessions.", dim())),
            body,
        );
    } else {
        f.render_stateful_widget(table(views, my_server, body.width), body, state);
    }

    // Note the sort mode so it's clear whether rows are triaged or by recency.
    let order = if lru { "recent" } else { "triage" };
    f.render_widget(
        Paragraph::new(Line::styled(
            format!("j/k or ↑/↓ move · Enter jump · s sort · r refresh · q quit · sort: {order}"),
            dim(),
        )),
        footer,
    );
}

fn sep() -> Span<'static> {
    Span::styled(" · ", dim())
}

fn header_line(views: &[SessionView]) -> Line<'static> {
    let count = |a: Activity| views.iter().filter(|v| v.activity == a).count();
    let needs_input = count(Activity::NeedsInput);
    let suspended = count(Activity::Suspended);
    let working = count(Activity::Working);
    let bg = count(Activity::BgRunning);
    let waiting = count(Activity::Waiting);
    let mut spans = vec![
        Span::styled("ccstatus", Style::default().fg(C_BLUE)),
        sep(),
        Span::raw(format!("{} session(s)", views.len())),
    ];
    // Lead with the attention-grabbers only when present.
    if needs_input > 0 {
        spans.push(sep());
        spans.push(Span::styled(
            format!("⚑ {needs_input} need input"),
            Style::default().fg(C_RED).add_modifier(Modifier::BOLD),
        ));
    }
    if suspended > 0 {
        spans.push(sep());
        spans.push(Span::styled(
            format!("{suspended} stopped"),
            Style::default().fg(C_YELLOW).add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(sep());
    spans.push(Span::styled(
        format!("{working} working"),
        Style::default().fg(C_GREEN),
    ));
    // Background runners only when present, so the common case stays uncluttered.
    if bg > 0 {
        spans.push(sep());
        spans.push(Span::styled(
            format!("⚙ {bg} bg"),
            Style::default().fg(C_CYAN),
        ));
    }
    spans.push(sep());
    spans.push(Span::styled(
        format!("{waiting} waiting"),
        Style::default().fg(C_ORANGE),
    ));
    spans.extend(usage_spans());
    Line::from(spans)
}

/// The account-global usage tail of the header (5h/7d/extra), or empty when no
/// usage cache exists. Account usage is identical across sessions, so it lives
/// once in the header rather than per row.
fn usage_spans() -> Vec<Span<'static>> {
    let Some(u) = usage::summary() else {
        return Vec::new();
    };
    let mut spans = Vec::new();
    let mut pct = |label: &str, p: i64| {
        spans.push(sep());
        spans.push(Span::styled(
            label.to_string(),
            Style::default().fg(C_WHITE),
        ));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            format!("{p}%"),
            Style::default().fg(usage_color(p)),
        ));
    };
    if let Some(p) = u.five_hour_pct {
        pct("5h", p);
    }
    if let Some(p) = u.seven_day_pct {
        pct("7d", p);
    }
    if u.extra_enabled {
        spans.push(sep());
        spans.push(Span::styled("extra", Style::default().fg(C_WHITE)));
        spans.push(Span::raw(" "));
        let tail = match (u.extra_used, u.extra_limit) {
            (Some(used), Some(limit)) if used > 0.0 || limit > 0.0 => {
                format!("${used:.2}/${limit:.2}")
            }
            _ => "enabled".to_string(),
        };
        spans.push(Span::styled(tail, Style::default().fg(C_GREEN)));
    }
    spans
}

fn usage_color(pct: i64) -> Color {
    match pct {
        p if p >= 90 => C_RED,
        p if p >= 70 => C_ORANGE,
        p if p >= 50 => C_YELLOW,
        _ => C_GREEN,
    }
}

fn divider_line(area: Rect) -> Paragraph<'static> {
    Paragraph::new(Span::styled("─".repeat(area.width as usize), dim()))
}

fn table<'a>(views: &'a [SessionView], my_server: Option<&str>, width: u16) -> Table<'a> {
    // The model and note columns take only what this frame's rows need (the
    // note column disappears when no row has one), so the directory column —
    // the "which session is this" cue — gets every spare cell.
    let model_w = views
        .iter()
        .map(|v| Span::raw(model_text(v)).width())
        .max()
        .unwrap_or(0)
        // Up to "Opus 4.8 (1M context)"; a longer name is clipped rather than
        // pushing the other columns off a narrow terminal.
        .clamp(6, 22) as u16;
    let note_w = views
        .iter()
        .map(|v| Span::raw(note_for(v)).width())
        .max()
        .unwrap_or(0) as u16;
    let dir_w = dir_width(width, model_w, note_w);
    let rows = views
        .iter()
        .map(|v| session_row(v, my_server, dir_w, note_w > 0));
    let mut widths = vec![
        // Directory first: pre-elided to `dir_w` keeping the tail (last path
        // component), so it never clips the useful end.
        Constraint::Length(dir_w as u16),
        Constraint::Length(9), // activity ("⚑ waiting" is the widest)
        Constraint::Length(model_w),
        Constraint::Length(8),  // ctx N%
        Constraint::Length(10), // idle <age>
    ];
    if note_w > 0 {
        widths.push(Constraint::Length(note_w)); // jumpability note
    }
    Table::new(rows, widths)
        .column_spacing(1)
        .highlight_symbol(Span::styled("▶ ", Style::default().fg(C_BLUE)))
}

/// The directory column's width: the table width minus the other columns,
/// the inter-column spacing, the selection gutter, and a 1-col margin so the
/// elided path can't spill into the activity column. Floored so a narrow
/// terminal still shows a usable stub.
fn dir_width(total: u16, model_w: u16, note_w: u16) -> usize {
    const GUTTER: u16 = 2; // the "▶ " highlight symbol
    const MARGIN: u16 = 1;
    let columns: u16 = if note_w > 0 { 6 } else { 5 };
    let fixed = 9 + model_w + 8 + 10 + note_w;
    let spacing = columns - 1; // column_spacing(1)
    total
        .saturating_sub(fixed + spacing + GUTTER + MARGIN)
        .max(10) as usize
}

fn model_text(v: &SessionView) -> &str {
    v.model.as_deref().unwrap_or("Claude")
}

/// Why a row can't be jumped to (empty when it can).
fn note_for(v: &SessionView) -> &'static str {
    match (&v.address, &v.window) {
        (Some(_), _) if !v.jumpable => "(no handler)",
        (Some(_), _) => "",
        // No tmux pane: jumpable iff we can raise its OS window.
        (None, Some(_)) => "",
        (None, None) => "(not in tmux)",
    }
}

fn session_row<'a>(
    v: &'a SessionView,
    my_server: Option<&str>,
    dir_w: usize,
    show_note: bool,
) -> Row<'a> {
    let dir = Span::styled(
        elide_right(&dir_cell(v.cwd.as_deref().unwrap_or("")), dir_w),
        Style::default().fg(C_CYAN),
    );
    // Finished while you weren't looking floats up with a flag, the same ⚑ cue
    // as NeedsInput — the word (waiting/idle) says why it's flagged.
    let activity = if v.attention {
        Span::styled(
            match v.activity {
                Activity::Idle => "⚑ idle",
                _ => "⚑ waiting",
            },
            Style::default().fg(C_ORANGE).add_modifier(Modifier::BOLD),
        )
    } else {
        match v.activity {
            Activity::Suspended => Span::styled(
                "stopped",
                Style::default().fg(C_YELLOW).add_modifier(Modifier::BOLD),
            ),
            Activity::NeedsInput => Span::styled(
                "⚑ input",
                Style::default().fg(C_RED).add_modifier(Modifier::BOLD),
            ),
            Activity::Working => Span::styled("working", Style::default().fg(C_GREEN)),
            Activity::BgRunning => Span::styled("⚙ bg", Style::default().fg(C_CYAN)),
            Activity::Waiting => Span::styled("waiting", Style::default().fg(C_ORANGE)),
            Activity::Idle => Span::styled("idle", dim()),
            Activity::Unknown => Span::styled("-", dim()),
        }
    };
    let model = Span::styled(model_text(v), Style::default().fg(C_WHITE));
    let ctx = v
        .context_pct
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "-".into());
    let age = v.idle_secs.map(human_age).unwrap_or_else(|| "-".into());
    // `*` = on a different tmux server than us (still jumpable via its handler).
    let here = match &v.address {
        Some(a) if my_server != Some(a.server_id.as_str()) => "*",
        _ => "",
    };
    let mut cells = vec![
        Line::from(dir),
        Line::from(activity),
        Line::from(model),
        Line::from(vec![Span::styled("ctx ", dim()), Span::raw(ctx)]),
        Line::from(vec![
            Span::styled("idle ", dim()),
            Span::raw(format!("{age}{here}")),
        ]),
    ];
    if show_note {
        cells.push(Line::styled(note_for(v), dim()));
    }
    Row::new(cells)
}

/// The session's name cell: the last path component with a trailing `/` (the
/// `ls -F` directory marker — the parent path adds nothing you'd choose a
/// session by), or the compact `⎇ repo/leaf` label for a Claude Code worktree,
/// where the parent repo *is* the distinguishing part.
fn dir_cell(cwd: &str) -> String {
    if cwd.is_empty() {
        return "-".into();
    }
    if crate::util::worktree_of(cwd).is_some() {
        return crate::util::dir_label(cwd);
    }
    let base = crate::util::dir_basename(cwd);
    if base.is_empty() {
        "/".into()
    } else {
        format!("{base}/")
    }
}

/// Truncate `s` to `width` columns keeping its *left* end, eliding the tail
/// with `…`. Measured in terminal cells, so wide (CJK, emoji) and combining
/// characters line up. Does not preserve a trailing
/// `/` marker: a clipped name is visibly clipped either way.
fn elide_right(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let cells = |s: &str| Span::raw(s).width();
    if cells(s) <= width {
        return s.to_string();
    }
    let mut used = 0;
    let head: String = s
        .chars()
        .take_while(|c| {
            used += cells(c.encode_utf8(&mut [0; 4]));
            used < width
        })
        .collect();
    format!("{head}…")
}

fn human_age(secs: i64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_age_units() {
        assert_eq!(human_age(5), "5s");
        assert_eq!(human_age(90), "1m");
        assert_eq!(human_age(3700), "1h");
        assert_eq!(human_age(90_000), "1d");
    }

    #[test]
    fn selection_clamps_to_row_count() {
        assert_eq!(selected_index(0, 0), None);
        assert_eq!(selected_index(5, 0), None);
        assert_eq!(selected_index(5, 3), Some(2));
        assert_eq!(selected_index(1, 3), Some(1));
    }

    #[test]
    fn usage_color_thresholds() {
        assert_eq!(usage_color(95), C_RED);
        assert_eq!(usage_color(75), C_ORANGE);
        assert_eq!(usage_color(55), C_YELLOW);
        assert_eq!(usage_color(10), C_GREEN);
    }

    fn view(cwd: &str, address: Option<crate::fleet::PaneAddr>, jumpable: bool) -> SessionView {
        SessionView {
            claude_session: "s".into(),
            model: Some("Opus 4.8 (1M context)".into()),
            cwd: Some(cwd.into()),
            context_pct: Some(7),
            activity: Activity::Waiting,
            attention: false,
            idle_secs: Some(42),
            last_seen: Some(1_000),
            address,
            window: None,
            jumpable,
        }
    }

    #[test]
    fn selection_follows_the_session_across_a_resort() {
        let named = |id: &str| {
            let mut v = view("/x", None, false);
            v.claude_session = id.into();
            v
        };
        let prev = [named("a"), named("b")];
        let next = [named("t"), named("a"), named("b")];
        assert_eq!(reselect(&prev, Some(1), &next), Some(2));
        // The selected session ended: stay near the same row.
        assert_eq!(reselect(&prev, Some(1), &[named("a")]), Some(0));
        assert_eq!(reselect(&prev, Some(1), &[]), None);
    }

    /// Render one frame to ratatui's test backend and read the cells back as
    /// text: confirms the header, the row, and the not-in-tmux note all land,
    /// and that a worktree shows its `⎇ repo/leaf` label — clipped from the
    /// tail if the column is narrow — never the raw path.
    #[test]
    fn renders_header_row_and_worktree_label() {
        use ratatui::backend::TestBackend;

        let long = "/Users/tjs/populationgenomics/metamist/.claude/worktrees/some-very-long-branch";
        let views = vec![view(long, None, false)];
        let mut term = Terminal::new(TestBackend::new(80, 8)).unwrap();
        let mut state = TableState::default();
        state.select(Some(0));
        term.draw(|f| ui(f, &views, &mut state, None, false))
            .unwrap();

        let buf = term.backend().buffer();
        let mut lines: Vec<String> = Vec::new();
        for y in 0..buf.area.height {
            let mut s = String::new();
            for x in 0..buf.area.width {
                s.push_str(buf[(x, y)].symbol());
            }
            lines.push(s.trim_end().to_string());
        }
        let text = lines.join("\n");

        assert!(text.contains("ccstatus"), "header missing:\n{text}");
        assert!(text.contains("1 session(s)"), "count missing:\n{text}");
        assert!(text.contains("▶"), "selection marker missing:\n{text}");
        assert!(text.contains("waiting"), "activity missing:\n{text}");
        assert!(text.contains("(not in tmux)"), "note missing:\n{text}");
        // Worktree label, head kept, tail elided (the column is 11 cells here).
        assert!(
            text.contains("⎇ metamist"),
            "worktree label missing:\n{text}"
        );
        assert!(text.contains('…'), "label not elided:\n{text}");
        assert!(!text.contains("Users"), "raw path should not show:\n{text}");
        // No physical line exceeds the 80-col terminal.
        for l in &lines {
            assert!(l.chars().count() <= 80, "line over width: {l:?}");
        }
    }

    /// With no jumpability note and a short model name, the directory column
    /// absorbs the slack: at 80 cols it gets 37 cells, so a 33-char path shows
    /// in full where the fixed layout left it 10 cells.
    #[test]
    fn directory_column_takes_the_slack() {
        use ratatui::backend::TestBackend;

        let path = "/Users/tjs/repo/long-project-name"; // 33 chars
        let mut v = view(
            path,
            Some(crate::fleet::PaneAddr {
                server_id: "srv".into(),
                pane_id: "%1".into(),
            }),
            true,
        );
        v.model = Some("Fable 5.1".into());
        let views = vec![v];
        let mut term = Terminal::new(TestBackend::new(80, 4)).unwrap();
        let mut state = TableState::default();
        term.draw(|f| ui(f, &views, &mut state, Some("srv"), false))
            .unwrap();
        let buf = term.backend().buffer();
        let row: String = (0..buf.area.width)
            .map(|x| buf[(x, 2)].symbol().to_string())
            .collect();
        // Only the last component, marked as a directory; the parent path is
        // noise when picking a session.
        assert!(
            row.starts_with("long-project-name/ "),
            "name cell wrong:\n{row}"
        );
        assert!(
            !row.contains("Users"),
            "parent path should not show:\n{row}"
        );
        assert_eq!(dir_width(80, 9, 0), 80 - (9 + 9 + 8 + 10) - 4 - 2 - 1);
        assert_eq!(dir_width(80, 22, 13), 10); // the old fixed layout
    }

    #[test]
    fn dir_cell_marks_dirs_and_keeps_worktree_label() {
        assert_eq!(dir_cell("/Users/tjs/repo/hgvs-rs"), "hgvs-rs/");
        assert_eq!(dir_cell("/Users/tjs/repo/hgvs-rs/"), "hgvs-rs/");
        assert_eq!(
            dir_cell("/Users/tjs/repo/themis/.claude/worktrees/logo"),
            "⎇ themis/logo"
        );
        assert_eq!(dir_cell(""), "-");
        assert_eq!(dir_cell("/"), "/");
    }

    #[test]
    fn elide_right_keeps_the_head() {
        assert_eq!(elide_right("short/", 20), "short/");
        assert_eq!(elide_right("a-long-project-name/", 10), "a-long-pr…");
        assert_eq!(elide_right("anything", 0), "");
        // Wide characters take two cells; combining marks take none.
        assert_eq!(elide_right("日本語/", 7), "日本語/");
        assert_eq!(elide_right("日本語/", 6), "日本…");
        assert_eq!(elide_right("cafe\u{301}/", 5), "cafe\u{301}/");
        assert!(elide_right("a-long-project-name/", 10).chars().count() <= 10);
    }
}
