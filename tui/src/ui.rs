use chrono::{Local, TimeZone};
use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, Clear, List, ListItem, Padding, Paragraph, Scrollbar,
        ScrollbarOrientation, ScrollbarState, Wrap,
    },
    Frame, Terminal, TerminalOptions, Viewport,
};
use std::{
    collections::HashMap,
    io,
    time::{Duration, Instant},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{
    app::{App, CommandAction, Focus, UiExit},
    matrix::{format_rel_time, sender_color, sender_label, MsgEvent},
    platform::{Platform, PlatformFilter},
    work_client::SessionContext,
};

fn border_style(active: bool) -> Style {
    if active {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

/// Terminal columns `s` takes: emoji and CJK take two, combining marks none.
fn cols(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// `s` cut to at most `max` columns, ending in "…" when cut.
/// The `[M]` platform tag and its space before a chat name. Direct mode is Messenger only, so
/// there it would tag every chat with the same thing.
fn badge(app: &App, source: Platform) -> Vec<Span<'static>> {
    if app.direct.is_some() {
        vec![]
    } else {
        vec![source.badge_span(), Span::raw(" ")]
    }
}

fn badge_cols(app: &App) -> usize {
    if app.direct.is_some() {
        0
    } else {
        4
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    if cols(s) <= max {
        return s.to_string();
    }
    if max <= 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > max - 1 {
            break;
        }
        used += w;
        out.push(c);
    }
    out.push('…');
    out
}

/// The part of the input line to show in `max` columns so the cursor (after `cursor`
/// characters) stays in view, and the cursor's column within it.
fn input_window(shown: &str, cursor: usize, max: usize) -> (String, usize) {
    let chars: Vec<char> = shown.chars().collect();
    let cursor = cursor.min(chars.len());
    let w = |c: &char| UnicodeWidthChar::width(*c).unwrap_or(0);
    let mut start = 0;
    let mut before: usize = chars[..cursor].iter().map(w).sum();
    while before > max && start < cursor {
        before -= w(&chars[start]);
        start += 1;
    }
    let mut out = String::new();
    let mut used = 0;
    for c in &chars[start..] {
        if used + w(c) > max + 1 {
            break;
        }
        used += w(c);
        out.push(*c);
    }
    (out, before)
}

/// Apply common readline editing keys to `app.input`. Returns true if handled.
fn handle_readline_key(app: &mut App, key: &KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('a') if ctrl => {
            app.move_cursor_home();
            true
        }
        KeyCode::Char('e') if ctrl => {
            app.move_cursor_end();
            true
        }
        KeyCode::Char('w') if ctrl => {
            app.delete_word_back();
            true
        }
        KeyCode::Char('k') if ctrl => {
            app.kill_to_end();
            true
        }
        KeyCode::Home => {
            app.move_cursor_home();
            true
        }
        KeyCode::Delete => {
            app.delete_forward();
            true
        }
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
            app.insert_newline();
            true
        }
        // ^J is a line feed in every terminal; Alt+Enter reaches us only where Option/Alt
        // is set to send Esc, so without that a half-typed message would go out.
        KeyCode::Char('j') if ctrl => {
            app.insert_newline();
            true
        }
        _ => false,
    }
}

fn is_media(msgtype: &str) -> bool {
    matches!(msgtype, "m.image" | "m.file" | "m.video" | "m.audio")
}

/// How to open or save the n-th newest attachment; the newest needs no number.
fn media_hint(n: usize) -> String {
    if n <= 1 {
        "(/o open or play · /s save)".into()
    } else {
        format!("(/o {n} open or play · /s {n} save)")
    }
}

/// Wraps message lines to `width` columns, continuing each wrapped line at the same indent
/// as its first row ("  " under a sender), breaking at spaces where it can. Every returned
/// line fits, so the row count used for scrolling is exact: the terminal's own word wrap
/// can take more rows than `width / columns` says, which could hide the newest lines.
fn wrap_hanging(lines: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        if line.width() <= width {
            out.push(line);
            continue;
        }
        let cells: Vec<(char, Style)> = line
            .spans
            .iter()
            .flat_map(|sp| sp.content.chars().map(move |c| (c, sp.style)))
            .collect();
        let indent = cells
            .iter()
            .take_while(|(c, _)| *c == ' ')
            .count()
            .min(width / 2);
        let mut rows: Vec<Vec<(char, Style)>> = vec![Vec::new()];
        let mut used = 0;
        for &(c, st) in &cells {
            let w = c.width().unwrap_or(0);
            let row_start = if rows.len() == 1 { 0 } else { indent };
            if used + w > width && used > row_start {
                let row = rows.last_mut().expect("one row");
                // Carry the last word over when the row has a space after its indent.
                let carried = match row.iter().rposition(|(ch, _)| *ch == ' ') {
                    Some(i) if i >= row_start.max(indent) && i + 1 < row.len() => {
                        let tail = row.split_off(i + 1);
                        row.pop();
                        tail
                    }
                    Some(i) if i + 1 == row.len() => {
                        row.pop();
                        Vec::new()
                    }
                    _ => Vec::new(),
                };
                let mut next: Vec<(char, Style)> =
                    std::iter::repeat_n((' ', Style::default()), indent).collect();
                next.extend(carried);
                used = next.iter().map(|(ch, _)| ch.width().unwrap_or(0)).sum();
                rows.push(next);
            }
            if c == ' ' && rows.len() > 1 && used == indent {
                continue;
            }
            rows.last_mut().expect("one row").push((c, st));
            used += w;
        }
        for row in rows {
            let mut spans: Vec<Span<'static>> = Vec::new();
            for (c, st) in row {
                match spans.last_mut() {
                    Some(last) if last.style == st => last.content.to_mut().push(c),
                    _ => spans.push(Span::styled(c.to_string(), st)),
                }
            }
            out.push(Line::from(spans).style(line.style));
        }
    }
    out
}

fn build_message_lines(
    events: &[MsgEvent],
    thumbs: &HashMap<String, Vec<Line<'static>>>,
    member_names: &HashMap<String, String>,
    session: &SessionContext,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut last_day = String::new();
    let mut last_sender = String::new();
    let mut last_ts_ms: i64 = 0;
    // Direct mode numbers attachments as `/o N` and `/s N` count them: 1 is the newest.
    let direct = session.homeserver.starts_with("direct:");
    let mut media_left = events.iter().filter(|e| is_media(&e.msgtype)).count();

    for ev in events {
        let media_n = if is_media(&ev.msgtype) {
            media_left -= 1;
            media_left + 1
        } else {
            0
        };
        let dt = Local
            .timestamp_millis_opt(ev.ts_ms)
            .single()
            .unwrap_or_else(Local::now);
        let day = dt.format("%a %d %b").to_string();
        let mut new_section = false;
        if day != last_day {
            if !lines.is_empty() || !last_day.is_empty() {
                lines.push(Line::default());
            }
            lines.push(
                Line::from(Span::styled(
                    format!("── {day} ──"),
                    Style::default().fg(Color::DarkGray),
                ))
                .alignment(Alignment::Center),
            );
            last_day = day;
            last_sender.clear();
            new_section = true;
        }

        let grouped = !last_sender.is_empty()
            && ev.sender == last_sender
            && (ev.ts_ms - last_ts_ms).abs() < 5 * 60 * 1000;

        if !grouped {
            if !lines.is_empty() && !new_section {
                lines.push(Line::default());
            }
            let hm = dt.format("%H:%M").to_string();
            let who = sender_label(&ev.sender, session, member_names);
            let color = sender_color(&ev.sender, session);
            lines.push(Line::from(vec![
                Span::styled(who, Style::default().fg(color).add_modifier(Modifier::BOLD)),
                Span::styled(format!("  {hm}"), Style::default().fg(Color::DarkGray)),
            ]));
        }

        last_sender = ev.sender.clone();
        last_ts_ms = ev.ts_ms;

        match ev.msgtype.as_str() {
            "m.image" => {
                if let Some(thumb) = ev.url.as_ref().and_then(|u| thumbs.get(u)) {
                    lines.extend(thumb.iter().cloned());
                }
                let hint = if !session.allow_media_download() {
                    "(zero-disk: view/save disabled)".to_string()
                } else if direct {
                    media_hint(media_n)
                } else {
                    "(/o open · /s save)".to_string()
                };
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        format!("🖼  {}  {hint}", ev.body),
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::ITALIC),
                    ),
                ]));
            }
            "m.file" | "m.video" | "m.audio" => {
                let hint = if !session.allow_media_download() {
                    "(zero-disk: save disabled)".to_string()
                } else if direct {
                    media_hint(media_n)
                } else {
                    "(/s save)".to_string()
                };
                let icon = match ev.msgtype.as_str() {
                    "m.audio" if direct => "🔊",
                    "m.video" if direct => "🎬",
                    _ => "📎",
                };
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(
                        format!("{icon} {}  {hint}", ev.body),
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::ITALIC),
                    ),
                ]));
            }
            _ => {
                if ev.body.is_empty() {
                    lines.push(Line::from(Span::raw("  ")));
                } else {
                    for part in ev.body.lines() {
                        lines.push(Line::from(vec![
                            Span::raw("  "),
                            Span::raw(part.to_string()),
                        ]));
                    }
                }
            }
        }
    }
    lines
}

fn draw_inline_header(f: &mut Frame, app: &App, area: Rect) {
    let total_unread: usize = app.unread.values().sum();
    let unread_badge = if total_unread > 0 {
        format!(" ● {total_unread} unread (^U)")
    } else {
        String::new()
    };
    let scroll_badge = if app.new_below() {
        " ↓ new (End)"
    } else if app.scroll_from_bottom > 0 {
        " ↑ (End)"
    } else {
        ""
    };
    let filter_tag = if app.platform_filter == PlatformFilter::All {
        String::new()
    } else {
        format!(" [{}]", app.platform_filter.label())
    };

    let health_w = if app.session.work_client {
        6 // "[WORK]"
    } else {
        app.health.dot_width()
    };
    let right_w = 1
        + cols(&filter_tag)
        + if filter_tag.is_empty() { 0 } else { 1 }
        + health_w
        + cols(scroll_badge)
        + cols(&unread_badge);

    let (badge_spans, raw_name) = match app.selected_room() {
        Some(r) => (badge(app, r.source), r.name.as_str()),
        None => (vec![], "aio-messenger"),
    };
    let badge_w = badge_spans.iter().map(|s| cols(&s.content)).sum::<usize>();
    let left_overhead = 2 + badge_w + 1;
    let avail_for_name = (area.width as usize)
        .saturating_sub(left_overhead + right_w + 2)
        .max(6);
    let shown_name = truncate_chars(raw_name, avail_for_name);
    let left_w = left_overhead + cols(&shown_name);
    let rule_w = (area.width as usize).saturating_sub(left_w + right_w);

    let mut spans = vec![Span::styled("─ ", Style::default().fg(Color::DarkGray))];
    spans.extend(badge_spans);
    spans.push(Span::styled(
        format!("{shown_name} "),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(
        "─".repeat(rule_w),
        Style::default().fg(Color::DarkGray),
    ));
    if !filter_tag.is_empty() {
        spans.push(Span::styled(
            filter_tag,
            Style::default()
                .fg(app.platform_filter.color())
                .add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(Span::raw(" "));
    if app.session.work_client {
        spans.push(Span::styled(
            "[WORK]",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        spans.extend(app.health.dot_spans());
    }
    if !scroll_badge.is_empty() {
        spans.push(Span::styled(
            scroll_badge,
            Style::default().fg(Color::Yellow),
        ));
    }
    if !unread_badge.is_empty() {
        spans.push(Span::styled(
            unread_badge,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn run_inline_chat_picker(app: &mut App) -> io::Result<Option<usize>> {
    let mut picker = Terminal::with_options(
        CrosstermBackend::new(io::stdout()),
        TerminalOptions {
            viewport: Viewport::Inline(app.inline_lines),
        },
    )?;
    app.filter.clear();
    let mut sel: usize = 0;
    let result = loop {
        app.handle_events();
        let vis = app.visible_indices();
        if vis.is_empty() {
            sel = 0;
        } else {
            sel = sel.min(vis.len() - 1);
        }

        picker.draw(|f| {
            let area = f.area();
            let rows = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(1),
                    Constraint::Min(1),
                    Constraint::Length(1),
                ])
                .split(area);

            let filter_pill = if app.direct.is_some() {
                String::new()
            } else {
                format!("[{}]", app.platform_filter.label())
            };
            let chats_label = if filter_pill.is_empty() {
                "Chats"
            } else {
                "Chats "
            };
            let prompt_prefix_w = cols(chats_label) + cols(&filter_pill) + 3;
            let prompt = Line::from(vec![
                Span::styled(
                    chats_label,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    filter_pill,
                    Style::default()
                        .fg(app.platform_filter.color())
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" › ", Style::default().fg(Color::DarkGray)),
                Span::raw(app.filter.as_str()),
            ]);
            f.render_widget(Paragraph::new(prompt), rows[0]);

            let max_items = rows[1].height as usize;
            let start = sel.saturating_sub(max_items.saturating_sub(1));
            let row_w = rows[1].width as usize;
            let items: Vec<ListItem> = vis
                .iter()
                .enumerate()
                .skip(start)
                .take(max_items)
                .map(|(idx, &ri)| {
                    let r = &app.rooms[ri];
                    let count = app.unread.get(&r.id).copied().unwrap_or(0);
                    let marker = if idx == sel { "▸ " } else { "  " };
                    let count_str = if count > 0 {
                        format!(" ({count})")
                    } else {
                        String::new()
                    };
                    let rel = format_rel_time(r.last_ts);
                    let rel_str = if rel.is_empty() {
                        String::new()
                    } else {
                        format!(" · {rel}")
                    };
                    let used = 2 + badge_cols(app) + cols(&count_str) + cols(&rel_str);
                    let name_max = row_w.saturating_sub(used).max(6);
                    let mut spans = vec![Span::styled(
                        marker,
                        if idx == sel {
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(Color::DarkGray)
                        },
                    )];
                    spans.extend(badge(app, r.source));
                    spans.push(Span::styled(
                        truncate_chars(&r.name, name_max),
                        if idx == sel {
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD)
                        } else if count > 0 {
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default()
                        },
                    ));
                    if !count_str.is_empty() {
                        spans.push(Span::styled(
                            count_str,
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ));
                    }
                    if !rel_str.is_empty() {
                        spans.push(Span::styled(rel_str, Style::default().fg(Color::DarkGray)));
                    }
                    ListItem::new(Line::from(spans))
                })
                .collect();
            if items.is_empty() {
                f.render_widget(
                    Paragraph::new(if app.direct.is_some() {
                        "  No matching chats"
                    } else {
                        "  No matching chats (press ^T to change platform)"
                    })
                    .style(Style::default().fg(Color::DarkGray)),
                    rows[1],
                );
            } else {
                f.render_widget(List::new(items), rows[1]);
            }

            let hint = Paragraph::new(if app.direct.is_some() {
                "↑↓ select · type filter · Enter switch · Esc cancel"
            } else {
                "↑↓ select · type filter · ^T platform · Enter switch · Esc cancel"
            })
            .style(Style::default().fg(Color::DarkGray));
            f.render_widget(hint, rows[2]);

            let cx = rows[0].x + (prompt_prefix_w + cols(&app.filter)) as u16;
            f.set_cursor_position((cx.min(rows[0].right().saturating_sub(1)), rows[0].y));
        })?;

        if event::poll(Duration::from_millis(80))? {
            let ev = event::read()?;
            // As in the docked view: after a resize, draw the picker afresh at the cursor.
            if let Event::Resize(_, _) = ev {
                picker.clear()?;
                picker = Terminal::with_options(
                    CrosstermBackend::new(io::stdout()),
                    TerminalOptions {
                        viewport: Viewport::Inline(app.inline_lines),
                    },
                )?;
                continue;
            }
            if let Event::Paste(text) = &ev {
                let flat = text.replace(['\r', '\n'], " ");
                app.filter.push_str(flat.trim());
                sel = 0;
                continue;
            }
            if let Event::Key(key) = ev {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Esc => break None,
                    KeyCode::Char('c') | KeyCode::Char('o') if ctrl => break None,
                    KeyCode::Char('t') if ctrl && app.direct.is_none() => {
                        app.platform_filter = app.platform_filter.next();
                        sel = 0;
                    }
                    KeyCode::Enter => break if vis.is_empty() { None } else { Some(sel) },
                    KeyCode::Up => sel = sel.saturating_sub(1),
                    KeyCode::Char('p') if ctrl => sel = sel.saturating_sub(1),
                    KeyCode::Down => {
                        if !vis.is_empty() {
                            sel = (sel + 1).min(vis.len() - 1);
                        }
                    }
                    KeyCode::Char('n') if ctrl => {
                        if !vis.is_empty() {
                            sel = (sel + 1).min(vis.len() - 1);
                        }
                    }
                    KeyCode::Backspace => {
                        app.filter.pop();
                        sel = 0;
                    }
                    KeyCode::Char('u') if ctrl => {
                        app.filter.clear();
                        sel = 0;
                    }
                    KeyCode::Char(c) if !ctrl => {
                        app.filter.push(c);
                        sel = 0;
                    }
                    _ => {}
                }
            }
        }
    };
    picker.clear()?;
    Ok(result)
}

fn new_inline_terminal(lines: u16) -> io::Result<Terminal<CrosstermBackend<io::Stdout>>> {
    Terminal::with_options(
        CrosstermBackend::new(io::stdout()),
        TerminalOptions {
            viewport: Viewport::Inline(lines),
        },
    )
}

/// A terminal bell for a new message the reader is not looking at (`AIO_BELL=0`: none).
fn ring_if_owed(app: &mut App) {
    use std::io::Write;
    let mut out = io::stdout();
    if app.take_bell() {
        let _ = out.write_all(b"\x07");
    }
    if let Some(text) = app.take_notification() {
        let _ = write!(out, "\x1b]9;{text}\x07");
    }
    if let Some(text) = app.take_clipboard() {
        let _ = write!(
            out,
            "\x1b]52;c;{}\x07",
            crate::direct::base64(text.as_bytes())
        );
    }
    let _ = out.flush();
}

/// When to draw a frame. Building the frame lays out every loaded message, so drawing on each
/// 80 ms tick kept a long chat busy while nothing happened. A frame is drawn after a key, a
/// resize or an event from the connector, and once a second for clocks and "1m" labels.
struct Redraw {
    last: Option<Instant>,
    pending: bool,
}

impl Redraw {
    const EVERY: Duration = Duration::from_secs(1);

    fn new() -> Self {
        Self {
            last: None,
            pending: true,
        }
    }

    fn due(&mut self, changed: bool, now: Instant) -> bool {
        let due = self.pending
            || changed
            || self
                .last
                .is_none_or(|t| now.saturating_duration_since(t) >= Self::EVERY);
        if due {
            self.last = Some(now);
            self.pending = false;
        }
        due
    }
}

/// Puts the terminal back however a view loop ends. An I/O error inside the loop (a failed
/// draw or read, as when the terminal goes away) used to return early with raw mode,
/// bracketed paste and focus reports still on, and in full screen the alternate screen still
/// shown: the shell was unusable until `reset`. The normal path restores and then disarms it.
struct TermRestore {
    alt_screen: bool,
    armed: bool,
}

impl TermRestore {
    fn new(alt_screen: bool) -> Self {
        Self {
            alt_screen,
            armed: true,
        }
    }
}

impl Drop for TermRestore {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut out = io::stdout();
        let _ = execute!(out, DisableBracketedPaste, DisableFocusChange);
        let _ = disable_raw_mode();
        if self.alt_screen {
            let _ = execute!(out, LeaveAlternateScreen);
        }
        let _ = execute!(out, crossterm::cursor::Show);
    }
}

/// ^Z: give the terminal back and stop, as a shell job does, until `fg`. Raw mode turns ^Z
/// into a key, so it did nothing. The whole process group stops, the connector included,
/// so the shell sees the job as stopped; on `fg` the terminal is set up again.
/// Whether a ^Z stop can be undone: this process leads its own process group, as a shell
/// with job control starts each job. Started by a script or `sh -c` without job control, it
/// shares its parent's group, and stopping that group would leave nothing to run `fg`.
fn job_control_here() -> bool {
    let pid = std::process::id();
    std::process::Command::new("ps")
        .args(["-o", "pgid=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
        == Some(pid)
}

const NO_JOB_CONTROL: &str =
    "^Z needs a shell with job control (this was started by a script): not suspended";

fn suspend_to_shell(alt_screen: bool) -> io::Result<()> {
    let mut out = io::stdout();
    execute!(out, DisableBracketedPaste, DisableFocusChange)?;
    if alt_screen {
        execute!(out, LeaveAlternateScreen)?;
    }
    execute!(out, crossterm::cursor::Show)?;
    disable_raw_mode()?;
    // `kill -TSTP 0`: every process of this group (the kill itself too). Returns after `fg`.
    let _ = std::process::Command::new("kill")
        .args(["-TSTP", "0"])
        .status();
    enable_raw_mode()?;
    if alt_screen {
        execute!(out, EnterAlternateScreen)?;
    }
    execute!(out, EnableBracketedPaste, EnableFocusChange)
}

pub fn run_inline(app: &mut App) -> io::Result<UiExit> {
    enable_raw_mode()?;
    let mut restore = TermRestore::new(false);
    execute!(io::stdout(), EnableBracketedPaste, EnableFocusChange)?;
    let mut terminal = new_inline_terminal(app.inline_lines)?;

    let mut redraw = Redraw::new();
    let exit = loop {
        let changed = app.handle_events();
        ring_if_owed(app);
        if let Some(rid) = &app.current_room {
            app.unread.remove(rid);
        }

        if redraw.due(changed, Instant::now()) {
            terminal.draw(|f| {
                let area = f.area();
                let rows = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(1),
                        Constraint::Min(1),
                        Constraint::Length(1),
                        Constraint::Length(1),
                    ])
                    .split(area);

                draw_inline_header(f, app, rows[0]);

                let msg_area = rows[1];
                if let Some(rid) = &app.current_room {
                    if let Some(events) = app.messages.get(rid) {
                        if events.is_empty() {
                            f.render_widget(
                                Paragraph::new(app.empty_chat_text(rid))
                                    .style(Style::default().fg(Color::DarkGray)),
                                msg_area,
                            );
                        } else {
                            let mut lines = build_message_lines(
                                events,
                                &app.thumbs,
                                &app.member_names,
                                &app.session,
                            );
                            lines.extend(typing_line(app));
                            let width = msg_area.width.max(1) as usize;
                            let lines = wrap_hanging(lines, width);
                            let total_rows: u16 = lines
                                .iter()
                                .map(|l| l.width().max(1).div_ceil(width) as u16)
                                .sum();
                            let max_scroll = total_rows.saturating_sub(msg_area.height);
                            app.max_scroll.set(max_scroll);
                            let scroll_y =
                                max_scroll.saturating_sub(app.scroll_from_bottom.min(max_scroll));
                            let p = Paragraph::new(lines).wrap(Wrap { trim: false });
                            f.render_widget(p.scroll((scroll_y, 0)), msg_area);
                        }
                    } else {
                        f.render_widget(
                            Paragraph::new("Loading…").style(Style::default().fg(Color::DarkGray)),
                            msg_area,
                        );
                    }
                } else {
                    let empty_msg = app.no_chat_text();
                    f.render_widget(
                        Paragraph::new(empty_msg).style(Style::default().fg(Color::DarkGray)),
                        msg_area,
                    );
                }

                if let Some(help) = &app.help {
                    f.render_widget(Clear, msg_area);
                    draw_help(f, help, msg_area, HELP_MORE_DOCKED);
                }

                let prompt_prefix = "› ";
                let max_in = rows[2].width.saturating_sub(3) as usize;
                let masked = app.login_mode || app.input.starts_with("/login ");
                let shown = if masked {
                    "•".repeat(app.input.chars().count())
                } else {
                    app.input_display()
                };
                let cursor_char = app.input[..app.cursor_byte].chars().count();
                let (visible, cursor_col) = input_window(&shown, cursor_char, max_in);
                let input_line = Line::from(vec![
                    Span::styled(
                        prompt_prefix,
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    if app.input.is_empty() {
                        Span::styled(
                            app.read_only_reason().unwrap_or("Message or /help…"),
                            Style::default().fg(Color::DarkGray),
                        )
                    } else {
                        Span::raw(visible)
                    },
                ]);
                f.render_widget(Paragraph::new(input_line), rows[2]);

                let hint = if app.direct.is_some() {
                    "←→ chat · ^O pick · ^F full · /help · ^D quit"
                } else {
                    "←→ chat · ^O pick · ^T filter · ^F full · /help · ^D quit"
                };
                let dock = if app.status.is_empty() {
                    hint.to_string()
                } else {
                    format!("{}  │  {hint}", app.status)
                };
                let dock = if app.session.work_client {
                    format!("[WORK · zero-disk]  │  {dock}")
                } else {
                    let warn = match app.link_note() {
                        Some(n) => Some(format!("Messenger {n}")),
                        None => app.health.warning_banner().filter(|_| app.direct.is_none()),
                    };
                    match warn {
                        Some(w) => format!("⚠ {w}  │  {dock}"),
                        None => dock,
                    }
                };
                f.render_widget(
                    Paragraph::new(truncate_chars(&dock, rows[3].width as usize))
                        .style(Style::default().fg(Color::DarkGray)),
                    rows[3],
                );

                let cx = rows[2].x + 2 + cursor_col as u16;
                f.set_cursor_position((cx.min(rows[2].right().saturating_sub(1)), rows[2].y));
            })?;
        }

        if event::poll(Duration::from_millis(80))? {
            redraw.pending = true;
            let ev = event::read()?;
            match ev {
                Event::FocusGained => app.focused = true,
                Event::FocusLost => app.focused = false,
                // The docked view is drawn where it started: after a resize the terminal has
                // moved or reflowed those lines, and drawing there again left copies of the
                // header and input in the scrollback. Start it afresh at the cursor instead.
                Event::Resize(_, _) => {
                    terminal.clear()?;
                    terminal = new_inline_terminal(app.inline_lines)?;
                    continue;
                }
                _ => {}
            }
            if let Event::Paste(text) = &ev {
                app.handle_paste(text);
                continue;
            }
            if let Event::Key(key) = ev {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                if key.code == KeyCode::Char('f') && ctrl {
                    break UiExit::SwitchMode;
                }
                if key.code == KeyCode::Char('z') && ctrl {
                    if !job_control_here() {
                        app.status = NO_JOB_CONTROL.into();
                        continue;
                    }
                    terminal.clear()?;
                    suspend_to_shell(false)?;
                    terminal = new_inline_terminal(app.inline_lines)?;
                    continue;
                }
                if let KeyCode::Char(c @ ('c' | 'd')) = key.code {
                    if ctrl {
                        if app.quit_requested(c) {
                            break UiExit::Quit;
                        }
                        continue;
                    }
                }
                if key.modifiers.contains(KeyModifiers::ALT) {
                    if let KeyCode::Char(c @ '1'..='9') = key.code {
                        let idx = (c as usize) - ('1' as usize);
                        let vis_len = app.visible_indices().len();
                        if idx < vis_len {
                            app.select_index(idx);
                        }
                        continue;
                    }
                }
                if key.code == KeyCode::Char('u') && ctrl {
                    if app.input.is_empty() {
                        app.jump_unread();
                    } else {
                        app.kill_to_start();
                    }
                    continue;
                }
                if app.input.is_empty() && key.code == KeyCode::Tab {
                    app.jump_unread();
                    continue;
                }
                if key.code == KeyCode::Tab && app.complete_mention() {
                    continue;
                }
                if (key.code == KeyCode::Char('o') && ctrl)
                    || (app.input.is_empty() && matches!(key.code, KeyCode::Up | KeyCode::Down))
                {
                    terminal.clear()?;
                    if let Some(sel) = run_inline_chat_picker(app)? {
                        app.select_index(sel);
                        if let Some(rid) = app.current_room.clone() {
                            app.record_open(&rid);
                        }
                    }
                    app.filter.clear();
                    terminal = new_inline_terminal(app.inline_lines)?;
                    continue;
                }
                if key.code == KeyCode::Char('t') && ctrl {
                    app.cycle_platform_filter();
                    continue;
                }
                if key.code == KeyCode::Char('r') && ctrl {
                    app.refresh();
                    continue;
                }
                if handle_readline_key(app, &key) {
                    continue;
                }

                match key.code {
                    KeyCode::Enter => {
                        let msg = app.input.trim().to_string();
                        app.input.clear();
                        app.cursor_byte = 0;
                        match app.execute_input(msg, false) {
                            CommandAction::Quit => break UiExit::Quit,
                            CommandAction::SwitchMode => break UiExit::SwitchMode,
                            CommandAction::OpenPicker => {
                                terminal.clear()?;
                                if let Some(sel) = run_inline_chat_picker(app)? {
                                    app.select_index(sel);
                                    if let Some(rid) = app.current_room.clone() {
                                        app.record_open(&rid);
                                    }
                                }
                                app.filter.clear();
                                terminal = new_inline_terminal(app.inline_lines)?;
                            }
                            CommandAction::ResizeInline(lines) => {
                                terminal.clear()?;
                                terminal = new_inline_terminal(lines)?;
                            }
                            CommandAction::None => {}
                        }
                    }
                    KeyCode::Backspace => app.backspace(),
                    KeyCode::PageUp => {
                        app.scroll_up(4);
                    }
                    KeyCode::PageDown => {
                        app.scroll_down(4);
                    }
                    KeyCode::End => {
                        if app.input.is_empty() {
                            app.scroll_from_bottom = 0;
                        } else {
                            app.move_cursor_end();
                        }
                    }
                    KeyCode::Left => {
                        if app.input.is_empty() {
                            app.move_selection(-1);
                        } else {
                            app.move_cursor_left();
                        }
                    }
                    KeyCode::Right => {
                        if app.input.is_empty() {
                            app.move_selection(1);
                        } else {
                            app.move_cursor_right();
                        }
                    }
                    KeyCode::Char(c) if !ctrl => {
                        app.insert_char(c);
                    }
                    _ => {}
                }
            }
        }
    };

    terminal.clear()?;
    execute!(io::stdout(), DisableBracketedPaste, DisableFocusChange)?;
    disable_raw_mode()?;
    restore.armed = false;
    if exit == UiExit::Quit {
        println!();
    }
    Ok(exit)
}

fn draw_fullscreen(f: &mut Frame, app: &mut App) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(1)])
        .split(f.area());

    let chat_area = if app.show_sidebar {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(34), Constraint::Min(30)])
            .split(root[0]);
        draw_chats(f, app, cols[0]);
        cols[1]
    } else {
        root[0]
    };

    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(3)])
        .split(chat_area);

    draw_messages(f, app, right[0]);
    draw_input(f, app, right[1]);
    draw_status(f, app, root[1]);
}

fn draw_chats(f: &mut Frame, app: &mut App, area: Rect) {
    let vis = app.visible_indices();
    let inner_w = area.width.saturating_sub(4) as usize;
    let items: Vec<ListItem> = vis
        .iter()
        .map(|&ri| {
            let r = &app.rooms[ri];
            let count = app.unread.get(&r.id).copied().unwrap_or(0);
            let is_cur = app.current_room.as_deref() == Some(r.id.as_str());
            let prefix = if is_cur {
                "▸ "
            } else if count > 0 {
                "● "
            } else {
                "  "
            };
            let prefix_style = if is_cur {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Cyan)
            };
            let style = if count > 0 {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else if is_cur {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let count_str = if count > 0 {
                format!(" ({count})")
            } else {
                String::new()
            };
            let rel = format_rel_time(r.last_ts);
            let rel_str = if rel.is_empty() {
                String::new()
            } else {
                format!(" · {rel}")
            };
            let used = 2 + badge_cols(app) + cols(&count_str) + cols(&rel_str);
            let name_max = inner_w.saturating_sub(used).max(4);
            let mut spans = vec![Span::styled(prefix, prefix_style)];
            spans.extend(badge(app, r.source));
            spans.push(Span::styled(truncate_chars(&r.name, name_max), style));
            if !count_str.is_empty() {
                spans.push(Span::styled(
                    count_str,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            if !rel_str.is_empty() {
                spans.push(Span::styled(rel_str, Style::default().fg(Color::DarkGray)));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let total_unread: usize = app.unread.values().sum();
    let filter_tag = if app.platform_filter == PlatformFilter::All {
        String::new()
    } else {
        format!(" [{}]", app.platform_filter.label())
    };
    let title = if app.focus == Focus::Search {
        format!(" /{}▏{filter_tag} ", app.filter)
    } else if !app.filter.is_empty() {
        format!(" /{}/{filter_tag} ", app.filter)
    } else if total_unread > 0 {
        format!(" Chats ({total_unread}){filter_tag} ")
    } else {
        format!(" Chats{filter_tag} ")
    };

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .padding(Padding::horizontal(1))
        .border_style(border_style(matches!(
            app.focus,
            Focus::Chats | Focus::Search
        )));

    let list = List::new(items).block(block).highlight_style(
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );

    f.render_stateful_widget(list, area, &mut app.list_state);
}

fn draw_messages(f: &mut Frame, app: &App, area: Rect) {
    let title_line = match app.selected_room() {
        Some(r) => {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(badge(app, r.source));
            spans.push(Span::raw(format!("{} ", r.name)));
            Line::from(spans)
        }
        None => Line::from(" Messages "),
    };

    let mut block = Block::default()
        .title(title_line)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray));

    if app.scroll_from_bottom > 0 {
        block = block.title_bottom(
            Line::from(Span::styled(
                if app.new_below() {
                    " ↓ new message · End to jump "
                } else {
                    " ↑ scrolled · End to jump "
                },
                Style::default().fg(Color::Yellow),
            ))
            .alignment(Alignment::Right),
        );
    }

    let inner = block.inner(area);
    f.render_widget(block, area);

    if let Some(help) = &app.help {
        let more = if app.show_sidebar {
            HELP_MORE_FULL
        } else {
            HELP_MORE_FULL_WIDE
        };
        draw_help(f, help, inner, more);
        return;
    }

    let Some(rid) = &app.current_room else {
        let p = Paragraph::new(app.no_chat_text())
            .style(Style::default().fg(Color::DarkGray))
            .wrap(Wrap { trim: true });
        f.render_widget(p, inner);
        return;
    };
    let Some(events) = app.messages.get(rid) else {
        let p = Paragraph::new("Loading…").style(Style::default().fg(Color::DarkGray));
        f.render_widget(p, inner);
        return;
    };

    if events.is_empty() {
        let p =
            Paragraph::new(app.empty_chat_text(rid)).style(Style::default().fg(Color::DarkGray));
        f.render_widget(p, inner);
        return;
    }

    let mut lines = build_message_lines(events, &app.thumbs, &app.member_names, &app.session);
    lines.extend(typing_line(app));

    let text_area = Rect {
        width: inner.width.saturating_sub(1).max(1),
        ..inner
    };
    let width = text_area.width.max(1) as usize;
    let lines = wrap_hanging(lines, width);
    let total_rows: u16 = lines
        .iter()
        .map(|l| l.width().max(1).div_ceil(width) as u16)
        .sum();
    let max_scroll = total_rows.saturating_sub(inner.height);
    app.max_scroll.set(max_scroll);
    let scroll_y = max_scroll.saturating_sub(app.scroll_from_bottom.min(max_scroll));
    let p = Paragraph::new(lines).wrap(Wrap { trim: false });

    f.render_widget(p.scroll((scroll_y, 0)), text_area);

    if max_scroll > 0 {
        let mut sb_state = ScrollbarState::new(max_scroll as usize).position(scroll_y as usize);
        let sb = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .style(Style::default().fg(Color::DarkGray));
        f.render_stateful_widget(sb, inner, &mut sb_state);
    }
}

fn typing_line(app: &App) -> Option<Line<'static>> {
    app.typing_text().map(|t| {
        Line::from(Span::styled(
            t,
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        ))
    })
}

/// Whether a letter typed in the full-screen chat list starts a message instead of acting on
/// the list. j, k, q and / keep their list meaning everywhere; in direct mode every other
/// character is typing, so "hello" does not open an attachment on its "o" or "ok" save one.
fn list_key_starts_typing(c: char, direct: bool) -> bool {
    direct && !matches!(c, 'j' | 'k' | 'q' | '/')
}

/// The last help row when not all of it fits: how to make room, in each layout.
const HELP_MORE_DOCKED: &str = "… more: /tall or ^F full screen";
const HELP_MORE_FULL: &str = "… more: ^B hides the chat list, or make the window taller";
const HELP_MORE_FULL_WIDE: &str = "… more: make the window taller (README: Commands)";

fn draw_help(f: &mut Frame, help: &[String], area: Rect, more: &str) {
    let lines: Vec<Line> = fit_help(help, area.width as usize, area.height as usize, more)
        .into_iter()
        .map(Line::from)
        .collect();
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

/// The help lines that fit `height` rows of `width` columns once wrapped; when some do not
/// fit, the last row says how to see them.
fn fit_help(help: &[String], width: usize, height: usize, more: &str) -> Vec<String> {
    let rows = |l: &str| cols(l).max(1).div_ceil(width.max(1));
    let total: usize = help.iter().map(|l| rows(l)).sum();
    if total <= height {
        return help.to_vec();
    }
    let room = height.saturating_sub(rows(more));
    let mut used = 0;
    let mut out: Vec<String> = help
        .iter()
        .take_while(|l| {
            used += rows(l);
            used <= room
        })
        .cloned()
        .collect();
    if height > 0 {
        out.push(more.into());
    }
    out
}

fn draw_input(f: &mut Frame, app: &App, area: Rect) {
    let active = app.focus == Focus::Input;
    let block = Block::default()
        .title(if active {
            " Message (Enter send · Esc back · /help) "
        } else {
            " Message "
        })
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style(active));

    let inner = block.inner(area);
    let max_in = inner.width.saturating_sub(1) as usize;
    let masked = app.login_mode || app.input.starts_with("/login ");
    let shown = if masked {
        "•".repeat(app.input.chars().count())
    } else {
        app.input_display()
    };
    let cursor_char = app.input[..app.cursor_byte].chars().count();
    let (visible, cursor_col) = input_window(&shown, cursor_char, max_in);

    let text = if let (true, Some(why)) = (app.input.is_empty(), app.read_only_reason()) {
        Span::styled(why, Style::default().fg(Color::DarkGray))
    } else if app.input.is_empty() && !active {
        Span::styled(
            "Press Enter or Tab to type…",
            Style::default().fg(Color::DarkGray),
        )
    } else {
        Span::raw(visible)
    };
    let p = Paragraph::new(Line::from(text)).block(block);
    f.render_widget(p, area);

    if active && inner.width > 0 {
        let x = inner.x + cursor_col as u16;
        f.set_cursor_position((x.min(inner.right().saturating_sub(1)), inner.y));
    }
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    // The keys for where typing goes now: list keys like j/k or q mean nothing in the input.
    let help = match app.focus {
        Focus::Input => "Enter send · ^J new line · Esc chat list · PgUp/PgDn scroll · ^F dock · /help",
        Focus::Search => "type part of a name · Enter pick · Esc cancel",
        Focus::Chats if app.direct.is_some() => {
            "↑↓/jk chats · / search · ^B sidebar · ^F dock · Enter/Tab type · /help · q quit"
        }
        Focus::Chats => {
            "↑↓/jk chats · / search · ^T filter · ^B sidebar · ^F dock · Enter/Tab type · r refresh · q quit"
        }
    };
    let mut spans = if app.session.work_client {
        vec![Span::styled(
            "[WORK · zero-disk]",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )]
    } else {
        app.health.dot_spans()
    };
    spans.push(Span::styled("  │  ", Style::default().fg(Color::DarkGray)));
    if let Some(n) = app.link_note() {
        spans.push(Span::styled(
            format!("⚠ Messenger {n}  │  "),
            Style::default().fg(Color::Yellow),
        ));
    } else if !app.session.work_client && app.direct.is_none() {
        if let Some(w) = app.health.warning_banner() {
            spans.push(Span::styled(
                format!("⚠ {w}  │  "),
                Style::default().fg(Color::Yellow),
            ));
        }
    }
    if !app.status.is_empty() {
        spans.push(Span::styled(
            format!("{}  │  ", app.status),
            Style::default().fg(Color::Gray),
        ));
    }
    spans.push(Span::styled(help, Style::default().fg(Color::DarkGray)));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

pub fn run_fullscreen(app: &mut App) -> io::Result<UiExit> {
    enable_raw_mode()?;
    let mut restore = TermRestore::new(true);
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange
    )?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut redraw = Redraw::new();
    let exit = loop {
        let changed = app.handle_events();
        ring_if_owed(app);
        if redraw.due(changed, Instant::now()) {
            terminal.draw(|f| draw_fullscreen(f, app))?;
        }

        if event::poll(Duration::from_millis(80))? {
            redraw.pending = true;
            let ev = event::read()?;
            match ev {
                Event::FocusGained => app.focused = true,
                Event::FocusLost => app.focused = false,
                _ => {}
            }
            if let Event::Paste(text) = &ev {
                app.handle_paste(text);
                continue;
            }
            if let Event::Key(key) = ev {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                if key.code == KeyCode::Char('c') && ctrl {
                    if app.quit_requested('c') {
                        break UiExit::Quit;
                    }
                    continue;
                }
                if key.code == KeyCode::Char('z') && ctrl {
                    if !job_control_here() {
                        app.status = NO_JOB_CONTROL.into();
                        continue;
                    }
                    suspend_to_shell(true)?;
                    terminal.clear()?;
                    continue;
                }
                if key.code == KeyCode::Char('f') && ctrl {
                    break UiExit::SwitchMode;
                }
                if key.code == KeyCode::Char('t') && ctrl {
                    app.cycle_platform_filter();
                    continue;
                }
                if key.code == KeyCode::Char('b') && ctrl {
                    app.show_sidebar = !app.show_sidebar;
                    if !app.show_sidebar && matches!(app.focus, Focus::Chats | Focus::Search) {
                        app.focus = Focus::Input;
                    }
                    continue;
                }
                if key.code == KeyCode::Char('u') && ctrl {
                    if app.focus == Focus::Input && !app.input.is_empty() {
                        app.kill_to_start();
                    } else {
                        app.scroll_up(6);
                    }
                    continue;
                }
                if key.code == KeyCode::Char('d') && ctrl {
                    app.scroll_down(6);
                    continue;
                }
                match app.focus {
                    Focus::Chats => match key.code {
                        KeyCode::Char(c)
                            if !ctrl
                                && !key.modifiers.contains(KeyModifiers::ALT)
                                && list_key_starts_typing(c, app.direct.is_some()) =>
                        {
                            app.focus = Focus::Input;
                            app.insert_char(c);
                        }
                        KeyCode::Char('q') => break UiExit::Quit,
                        KeyCode::Char('/') => {
                            app.focus = Focus::Search;
                        }
                        KeyCode::Esc => {
                            if !app.filter.is_empty() {
                                app.filter.clear();
                                app.select_index(0);
                            }
                        }
                        KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
                        KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
                        KeyCode::Enter | KeyCode::Tab => {
                            if let Some(rid) = &app.current_room {
                                app.unread.remove(rid);
                            }
                            app.focus = Focus::Input;
                        }
                        KeyCode::Char('m') => {
                            if let Some(rid) = &app.current_room {
                                app.unread.remove(rid);
                            }
                        }
                        KeyCode::PageUp => {
                            app.scroll_up(8);
                        }
                        KeyCode::PageDown => {
                            app.scroll_down(8);
                        }
                        KeyCode::End => {
                            app.scroll_from_bottom = 0;
                        }
                        KeyCode::Char('r') => app.refresh(),
                        KeyCode::Char('o') => {
                            let _ = app.execute_input("/open".into(), true);
                        }
                        KeyCode::Char('s') => {
                            let _ = app.execute_input("/save".into(), true);
                        }
                        _ => {}
                    },
                    Focus::Search => match key.code {
                        KeyCode::Esc => {
                            app.filter.clear();
                            app.focus = Focus::Chats;
                            app.select_index(0);
                        }
                        KeyCode::Enter => {
                            app.focus = Focus::Chats;
                            app.select_index(0);
                        }
                        KeyCode::Backspace => {
                            app.filter.pop();
                            app.select_index(0);
                        }
                        KeyCode::Char(c) if !ctrl => {
                            app.filter.push(c);
                            app.select_index(0);
                        }
                        _ => {}
                    },
                    Focus::Input => {
                        if handle_readline_key(app, &key) {
                            continue;
                        }
                        if key.code == KeyCode::Tab && app.complete_mention() {
                            continue;
                        }
                        match key.code {
                            KeyCode::Esc | KeyCode::Tab => {
                                if !app.show_sidebar {
                                    app.show_sidebar = true;
                                }
                                app.focus = Focus::Chats;
                            }
                            KeyCode::Enter => {
                                let msg = app.input.trim().to_string();
                                app.input.clear();
                                app.cursor_byte = 0;
                                match app.execute_input(msg, true) {
                                    CommandAction::Quit => break UiExit::Quit,
                                    CommandAction::SwitchMode => break UiExit::SwitchMode,
                                    CommandAction::OpenPicker => {
                                        app.show_sidebar = true;
                                        app.focus = Focus::Search;
                                    }
                                    CommandAction::ResizeInline(_) | CommandAction::None => {}
                                }
                            }
                            KeyCode::Backspace => app.backspace(),
                            KeyCode::Left => app.move_cursor_left(),
                            KeyCode::Right => app.move_cursor_right(),
                            KeyCode::PageUp => {
                                app.scroll_up(8);
                            }
                            KeyCode::PageDown => {
                                app.scroll_down(8);
                            }
                            KeyCode::End => {
                                if app.input.is_empty() {
                                    app.scroll_from_bottom = 0;
                                } else {
                                    app.move_cursor_end();
                                }
                            }
                            KeyCode::Char(c) if !ctrl => {
                                app.insert_char(c);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    };

    execute!(
        terminal.backend_mut(),
        DisableBracketedPaste,
        DisableFocusChange
    )?;
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    restore.armed = false;
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work_client::{SecretString, DEFAULT_HOMESERVER, DEFAULT_USER_ID};

    #[test]
    fn the_footer_names_the_keys_for_where_typing_goes() {
        let session = std::sync::Arc::new(SessionContext::new(
            DEFAULT_HOMESERVER.into(),
            DEFAULT_USER_ID.into(),
            SecretString::new(String::new()),
            false,
            false,
        ));
        let mut app = App::new_without_threads(
            session,
            true,
            None,
            PlatformFilter::All,
            crate::app::DEFAULT_INLINE_LINES,
        );
        let footer = |app: &App| {
            let mut term = Terminal::new(ratatui::backend::TestBackend::new(200, 1)).unwrap();
            term.draw(|f| draw_status(f, app, f.area())).unwrap();
            let buf = term.backend().buffer().clone();
            buf.content.iter().map(|c| c.symbol()).collect::<String>()
        };
        app.focus = Focus::Input;
        let s = footer(&app);
        assert!(
            s.contains("Enter send · ^J new line · Esc chat list"),
            "{s}"
        );
        assert!(!s.contains("q quit") && !s.contains("jk"), "{s}");
        app.focus = Focus::Search;
        assert!(footer(&app).contains("Enter pick · Esc cancel"));
        app.focus = Focus::Chats;
        assert!(footer(&app).contains("↑↓/jk chats"));
    }

    #[test]
    fn letters_typed_in_the_chat_list_start_a_message_in_direct_mode() {
        for c in ['h', 'o', 's', 'm', 'r', 'x', 'đ', 'Ô', '1', ' '] {
            assert!(list_key_starts_typing(c, true), "{c}");
        }
        for c in ['j', 'k', 'q', '/'] {
            assert!(!list_key_starts_typing(c, true), "{c}");
        }
        assert!(
            !list_key_starts_typing('o', false),
            "Matrix mode keeps its list keys"
        );
    }

    #[test]
    fn help_names_the_keys_people_need_daily() {
        let help = crate::app::DIRECT_HELP.join("\n");
        for key in ["^U next unread", "PgUp/PgDn scroll", "^O pick a chat", "^J"] {
            assert!(help.contains(key), "{key}");
        }
    }

    #[test]
    fn cut_off_help_in_full_screen_does_not_point_to_full_screen() {
        let session = std::sync::Arc::new(SessionContext::new(
            DEFAULT_HOMESERVER.into(),
            DEFAULT_USER_ID.into(),
            SecretString::new(String::new()),
            false,
            false,
        ));
        let mut app = App::new_without_threads(
            session,
            false,
            None,
            PlatformFilter::All,
            crate::app::DEFAULT_INLINE_LINES,
        );
        app.help = Some(
            crate::app::DIRECT_HELP
                .iter()
                .map(|l| l.to_string())
                .collect(),
        );
        let screen = |app: &App| {
            let mut term = Terminal::new(ratatui::backend::TestBackend::new(46, 12)).unwrap();
            term.draw(|f| draw_messages(f, app, f.area())).unwrap();
            let buf = term.backend().buffer().clone();
            buf.content.iter().map(|c| c.symbol()).collect::<String>()
        };
        app.show_sidebar = true;
        let s = screen(&app);
        assert!(s.contains("^B hides the chat list"), "{s}");
        assert!(!s.contains("^F full screen"), "{s}");
        app.show_sidebar = false;
        let s = screen(&app);
        assert!(s.contains("make the window taller"), "{s}");
        assert!(!s.contains("^B") && !s.contains("^F full screen"), "{s}");
    }

    #[test]
    fn ctrl_j_and_alt_enter_both_start_a_new_line() {
        let session = std::sync::Arc::new(SessionContext::new(
            DEFAULT_HOMESERVER.into(),
            DEFAULT_USER_ID.into(),
            SecretString::new(String::new()),
            false,
            false,
        ));
        let mut app = App::new_without_threads(
            session,
            true,
            None,
            PlatformFilter::All,
            crate::app::DEFAULT_INLINE_LINES,
        );
        app.input = "ab".into();
        app.cursor_byte = 2;
        let ctrl_j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert!(handle_readline_key(&mut app, &ctrl_j));
        let alt_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT);
        assert!(handle_readline_key(&mut app, &alt_enter));
        assert_eq!(app.input, "ab\n\n");
        let plain_j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
        assert!(!handle_readline_key(&mut app, &plain_j));
    }

    #[test]
    fn wrapped_messages_keep_their_indent_and_fit_the_width() {
        let text = |l: &Line| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        };
        let body = "Con ơi tối nay về ăn cơm không? Mẹ nấu canh chua cá lóc";
        let rows = wrap_hanging(vec![Line::from(format!("  {body}"))], 20);
        let shown: Vec<String> = rows.iter().map(text).collect();
        assert!(rows.iter().all(|l| l.width() <= 20), "{shown:?}");
        assert!(
            shown
                .iter()
                .all(|r| r.starts_with("  ") && !r.starts_with("   ")),
            "{shown:?}"
        );
        let words: Vec<&str> = shown.iter().flat_map(|r| r.split_whitespace()).collect();
        assert_eq!(words.join(" "), body);
        assert_eq!(shown[0], "  Con ơi tối nay về");

        // A link with no spaces is cut at the width, still indented.
        let link = "https://example.com/a/very/long/link";
        let rows = wrap_hanging(vec![Line::from(format!("  {link}"))], 16);
        let shown: Vec<String> = rows.iter().map(text).collect();
        assert!(rows.iter().all(|l| l.width() <= 16), "{shown:?}");
        assert_eq!(shown.concat().replace(' ', ""), link);

        // Lines that fit, and wide characters, are left alone or cut by columns.
        let short = vec![Line::from("Lan  07:54")];
        assert_eq!(wrap_hanging(short.clone(), 20), short);
        let rows = wrap_hanging(vec![Line::from("  日本語のチャット")], 8);
        assert!(rows.iter().all(|l| l.width() <= 8));
    }

    #[test]
    fn direct_mode_drops_the_platform_tag_that_matrix_mode_needs() {
        use crate::app::DEFAULT_INLINE_LINES;
        use crate::direct::Direct;
        use crate::matrix::Room;
        use ratatui::backend::TestBackend;
        use std::sync::{mpsc, Arc};

        let screen = |app: &mut App| {
            app.rooms = vec![Room {
                id: "222".into(),
                name: "Team".into(),
                last_ts: 0,
                source: Platform::Messenger,
            }];
            app.select_index(0);
            let mut term = Terminal::new(TestBackend::new(80, 12)).unwrap();
            term.draw(|f| draw_fullscreen(f, app)).unwrap();
            let buf = term.backend().buffer().clone();
            buf.content.iter().map(|c| c.symbol()).collect::<String>()
        };
        let matrix_session = Arc::new(SessionContext::new(
            DEFAULT_HOMESERVER.into(),
            DEFAULT_USER_ID.into(),
            SecretString::new(String::new()),
            false,
            false,
        ));
        let mut matrix = App::new_without_threads(
            matrix_session,
            false,
            None,
            PlatformFilter::All,
            DEFAULT_INLINE_LINES,
        );
        assert!(screen(&mut matrix).contains("[M] Team"));

        let direct_session = Arc::new(SessionContext::new(
            "direct:".into(),
            "100".into(),
            SecretString::new(String::new()),
            false,
            false,
        ));
        let (_tx, rx) = mpsc::channel();
        let mut direct = App::new_direct(
            direct_session,
            false,
            None,
            PlatformFilter::All,
            DEFAULT_INLINE_LINES,
            Direct::with(None, rx),
        );
        let shown = screen(&mut direct);
        assert!(shown.contains("Team") && !shown.contains("[M]"), "{shown}");
        assert!(!shown.contains("i●") && !shown.contains("Z●"), "{shown}");
        assert!(!shown.contains("^T"), "{shown}");
        direct.cycle_platform_filter();
        direct.set_platform_filter(PlatformFilter::Zalo);
        assert_eq!(direct.platform_filter, PlatformFilter::All);
        assert_eq!(direct.status, "Direct mode has Messenger chats only");

        direct.unread.insert("333".into(), 2);
        let mut term = Terminal::new(TestBackend::new(60, 1)).unwrap();
        term.draw(|f| draw_inline_header(f, &direct, f.area()))
            .unwrap();
        let top: String = term
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            top.contains("Team") && top.contains("● 2 unread (^U)"),
            "{top}"
        );
    }

    #[test]
    fn frames_are_drawn_on_change_and_once_a_second_otherwise() {
        let t0 = Instant::now();
        let mut r = Redraw::new();
        assert!(r.due(false, t0), "the first frame");
        assert!(!r.due(false, t0 + Duration::from_millis(80)), "idle tick");
        assert!(
            r.due(true, t0 + Duration::from_millis(160)),
            "an event arrived"
        );
        r.pending = true;
        assert!(
            r.due(false, t0 + Duration::from_millis(240)),
            "a key was pressed"
        );
        assert!(!r.due(false, t0 + Duration::from_millis(900)));
        assert!(
            r.due(false, t0 + Duration::from_millis(1240)),
            "clocks move"
        );
    }

    #[test]
    fn names_with_emoji_are_cut_by_columns_not_characters() {
        assert_eq!(cols("Team 🔒 🔕"), 10);
        assert_eq!(truncate_chars("Team 🔒 🔕", 10), "Team 🔒 🔕");
        // Cutting by characters would leave "Team 🔒 …" at 9 columns but 8 characters,
        // and "日本語チャット" would take twice the room it was given.
        assert_eq!(truncate_chars("Team 🔒 🔕", 9), "Team 🔒 …");
        assert_eq!(truncate_chars("日本語チャット", 7), "日本語…");
        assert!(cols(&truncate_chars("日本語チャット", 7)) <= 7);
        assert_eq!(truncate_chars("Tiếng Việt", 20), "Tiếng Việt");
        assert_eq!(truncate_chars("abc", 1), "…");
    }

    #[test]
    fn help_that_does_not_fit_ends_with_how_to_see_the_rest() {
        let help: Vec<String> = ["one", "two", "three", "a line that wraps twice"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            fit_help(&help, 40, 10, HELP_MORE_DOCKED),
            help,
            "everything fits"
        );
        let short = fit_help(&help, 40, 3, HELP_MORE_DOCKED);
        assert_eq!(short, ["one", "two", "… more: /tall or ^F full screen"]);
        // At 12 columns the last line takes 2 rows: 5 rows hold it all, 4 do not, and the
        // note itself takes 3 of them.
        assert_eq!(fit_help(&help, 12, 5, HELP_MORE_DOCKED), help);
        assert_eq!(
            fit_help(&help, 12, 4, HELP_MORE_DOCKED),
            ["one", "… more: /tall or ^F full screen"]
        );
        assert!(fit_help(&help, 40, 0, HELP_MORE_DOCKED).is_empty());
    }

    #[test]
    fn the_input_window_keeps_the_cursor_in_view_with_wide_characters() {
        assert_eq!(input_window("chào", 4, 10), ("chào".into(), 4));
        // Each emoji is two columns: five of them before the cursor need 10.
        let (shown, col) = input_window("😀😀😀😀😀x", 5, 6);
        assert_eq!(col, 6);
        assert_eq!(shown, "😀😀😀x");
        let (shown, col) = input_window("abcdef", 0, 3);
        assert_eq!((shown.as_str(), col), ("abcd", 0));
        assert_eq!(input_window("", 0, 5), (String::new(), 0));
    }

    #[test]
    fn hides_download_hints_in_work_client_mode() {
        let session = SessionContext::new(
            DEFAULT_HOMESERVER.into(),
            DEFAULT_USER_ID.into(),
            SecretString::new("syt_test".into()),
            true,
            true,
        );
        let evs = vec![
            MsgEvent {
                sender: "@alice:localhost".into(),
                ts_ms: 1_700_000_000_000,
                msgtype: "m.image".into(),
                body: "photo.jpg".into(),
                url: Some("mxc://localhost/abc".into()),
            },
            MsgEvent {
                sender: "@alice:localhost".into(),
                ts_ms: 1_700_000_001_000,
                msgtype: "m.file".into(),
                body: "doc.pdf".into(),
                url: Some("mxc://localhost/def".into()),
            },
        ];
        let rendered: String =
            build_message_lines(&evs, &HashMap::new(), &HashMap::new(), &session)
                .into_iter()
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .join("\n");
        assert!(rendered.contains("zero-disk: view/save disabled"));
        assert!(rendered.contains("zero-disk: save disabled"));
        assert!(!rendered.contains("/o open"));
    }

    #[test]
    fn direct_mode_numbers_attachments_the_way_open_and_save_count_them() {
        let session = SessionContext::new(
            "direct:".into(),
            "100".into(),
            SecretString::new(String::new()),
            false,
            false,
        );
        let ev = |ts: i64, msgtype: &str, body: &str| MsgEvent {
            sender: "200".into(),
            ts_ms: 1_700_000_000_000 + ts,
            msgtype: msgtype.into(),
            body: body.into(),
            url: Some("https://scontent.xx.fbcdn.net/x".into()),
        };
        let evs = vec![
            ev(0, "m.audio", "voice message"),
            ev(1, "m.text", "nghe đi"),
            ev(2, "m.image", "photo.jpg"),
            ev(3, "m.video", "clip.mp4"),
        ];
        let rendered: Vec<String> =
            build_message_lines(&evs, &HashMap::new(), &HashMap::new(), &session)
                .into_iter()
                .map(|l| l.to_string())
                .collect();
        let line = |what: &str| {
            rendered
                .iter()
                .find(|l| l.contains(what))
                .cloned()
                .unwrap_or_default()
        };
        assert!(line("voice message").contains("🔊 voice message  (/o 3 open or play · /s 3 save)"));
        assert!(line("photo.jpg").contains("(/o 2 open or play · /s 2 save)"));
        assert!(line("clip.mp4").contains("🎬 clip.mp4  (/o open or play · /s save)"));
    }
}
