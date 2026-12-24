//! In-memory HTTP activity. The renderer never runs on the request thread.
#[cfg(windows)]
pub(crate) mod processes;

use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    crossterm::{
        cursor::{Hide, Show},
        event::{
            self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind,
            KeyModifiers, MouseEventKind,
        },
        execute,
        terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
    },
    style::{Color, Stylize},
    text::{Line, Span},
    widgets::Paragraph,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::HashMap,
    io::{self, IsTerminal},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
struct Row {
    order: u64,
    time: String,
    ok: u64,
    errors: u64,
    running: u64,
    last_error: bool,
    last: Option<Duration>,
    total: Duration,
}
#[derive(Clone, Default)]
struct State {
    rows: HashMap<String, Row>,
    sequence: u64,
    hits: u64,
    misses: u64,
    resources: String,
    restart: Option<String>,
}
impl State {
    fn touch(&mut self, name: &str) -> &mut Row {
        self.sequence += 1;
        let row = self.rows.entry(name.to_owned()).or_default();
        row.order = self.sequence;
        row.time = jiff::Timestamp::now().strftime("%H:%M:%S").to_string();
        row
    }
    fn begin(&mut self, name: &str) -> String {
        // Arbitrary client-supplied names cannot grow process memory indefinitely.
        let key = if self.rows.len() >= 1024 && !self.rows.contains_key(name) {
            "other"
        } else {
            name
        };
        self.touch(key).running += 1;
        key.to_owned()
    }
    fn finish(&mut self, name: &str, error: bool, duration: Option<Duration>) {
        let row = self.touch(name);
        row.running -= 1;
        if error {
            row.errors += 1
        } else {
            row.ok += 1
        }
        row.last_error = error;
        row.last = duration;
        row.total += duration.unwrap_or_default();
    }
}

static PANEL: OnceLock<Mutex<State>> = OnceLock::new();
static DIRTY: AtomicBool = AtomicBool::new(true);
static FAILED: AtomicBool = AtomicBool::new(false);
pub fn active() -> bool {
    PANEL.get().is_some() && !FAILED.load(Ordering::Relaxed)
}
fn update(f: impl FnOnce(&mut State)) {
    if let Some(state) = PANEL.get() {
        f(&mut state.lock().unwrap());
        DIRTY.store(true, Ordering::Relaxed);
    }
}
pub fn cache(hit: bool) {
    update(|s| if hit { s.hits += 1 } else { s.misses += 1 })
}

pub struct Activity(Option<(String, Instant)>);
pub fn begin(name: &str) -> Activity {
    let mut op = Activity(None);
    update(|s| op.0 = Some((s.begin(name), Instant::now())));
    op
}
impl Activity {
    pub fn end(mut self, error: bool) {
        if let Some((name, t)) = self.0.take() {
            update(|s| s.finish(&name, error, Some(t.elapsed())))
        }
    }
}
impl Drop for Activity {
    fn drop(&mut self) {
        if let Some((name, t)) = self.0.take() {
            update(|s| s.finish(&name, true, Some(t.elapsed())))
        }
    }
}
pub fn event(name: &str, error: bool) {
    update(|s| {
        let key = s.begin(name);
        s.finish(&key, error, None)
    })
}

#[derive(Default)]
struct Scroll {
    offset: usize,
    page: usize,
}

impl Scroll {
    fn handle(&mut self, event: Event) -> bool {
        let step = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return false;
                }
                KeyCode::Up => -1,
                KeyCode::Down => 1,
                KeyCode::PageUp => -(self.page as isize),
                KeyCode::PageDown => self.page as isize,
                KeyCode::Home => {
                    self.offset = 0;
                    0
                }
                KeyCode::End => {
                    self.offset = usize::MAX;
                    0
                }
                _ => 0,
            },
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => -3,
                MouseEventKind::ScrollDown => 3,
                _ => 0,
            },
            _ => 0,
        };
        self.offset = self.offset.saturating_add_signed(step);
        if step != 0 || matches!(event, Event::Resize(..) | Event::Key(_)) {
            DIRTY.store(true, Ordering::Relaxed);
        }
        true
    }
}

struct Screen;
impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            io::stderr(),
            DisableMouseCapture,
            LeaveAlternateScreen,
            Show
        );
        let _ = disable_raw_mode();
    }
}

pub fn start(port: u16, hub: crate::hub::Hub) -> Option<tokio::sync::oneshot::Receiver<()>> {
    if !io::stderr().is_terminal()
        || !io::stdin().is_terminal()
        || std::env::var_os("TERM").as_deref() == Some("dumb".as_ref())
    {
        return None;
    }
    enable_raw_mode().ok()?;
    let screen = Screen;
    execute!(io::stderr(), EnterAlternateScreen, EnableMouseCapture, Hide).ok()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stderr())).ok()?;
    terminal.clear().ok()?;
    PANEL.get_or_init(Default::default);
    let (exit, receiver) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let result = run(&mut terminal, port, &exit, hub);
        drop(terminal);
        drop(screen);
        match result {
            Ok(()) => {
                let _ = exit.send(());
            }
            Err(error) => {
                FAILED.store(true, Ordering::Relaxed);
                eprintln!("HTTP dashboard: {error}. Continuing with text logs.");
            }
        }
    });
    Some(receiver)
}

fn run(
    terminal: &mut Terminal<CrosstermBackend<io::Stderr>>,
    port: u16,
    exit: &tokio::sync::oneshot::Sender<()>,
    hub: crate::hub::Hub,
) -> io::Result<()> {
    let start = Instant::now();
    let mut next = start;
    let mut scroll = Scroll::default();
    let mut confirm = false;
    while !exit.is_closed() {
        let now = Instant::now();
        if DIRTY.swap(false, Ordering::Relaxed) || now >= next {
            let state = PANEL.get().unwrap().lock().unwrap().clone();
            terminal.draw(|frame| {
                let area = frame.area();
                let mut lines = render(
                    &state,
                    port,
                    start.elapsed(),
                    area.width.into(),
                    area.height.into(),
                    &mut scroll,
                );
                if confirm {
                    lines[0] = Line::from("Restart hub? Interrupt ALL MCP calls. Y=yes Esc=no")
                        .yellow()
                        .bold();
                } else if let Some(msg) = state.restart {
                    lines[0] = Line::from(msg).yellow();
                }
                frame.render_widget(Paragraph::new(lines), area);
            })?;
            next = now + Duration::from_secs(1);
        }
        let until = Instant::now() + Duration::from_millis(80);
        while Instant::now() < until
            && event::poll(until.saturating_duration_since(Instant::now()))?
        {
            let input = event::read()?;
            if let Event::Key(key) = input
                && key.kind == KeyEventKind::Press
                && !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                if confirm {
                    confirm = false;
                    DIRTY.store(true, Ordering::Relaxed);
                    if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                        let hub = hub.clone();
                        update(|s| s.restart = Some(" Restarting MCPHub...".into()));
                        tokio::spawn(async move {
                            let op = begin("hub/restart");
                            let result = hub.restart().await;
                            op.end(result.is_err());
                            let msg = match result {
                                Ok(_) => " MCPHub ready. Catalogs cleared.".into(),
                                Err(e) => format!(" Restart failed: {e}"),
                            };
                            update(|s| s.restart = Some(msg.clone()));
                            tokio::time::sleep(Duration::from_secs(6)).await;
                            update(|s| {
                                if s.restart.as_ref() == Some(&msg) {
                                    s.restart = None
                                }
                            });
                        });
                    }
                    continue;
                }
                if matches!(key.code, KeyCode::Char('r' | 'R'))
                    && PANEL.get().unwrap().lock().unwrap().restart.is_none()
                {
                    confirm = true;
                    DIRTY.store(true, Ordering::Relaxed);
                    continue;
                }
            }
            if !scroll.handle(input) {
                return Ok(());
            }
        }
    }
    Ok(())
}
#[cfg(windows)]
pub fn sample(hub: &crate::hub::Hub) {
    if let Ok((ram, count, summary)) = processes::snapshot(hub) {
        if active() {
            update(|s| s.resources = summary)
        } else {
            eprintln!(
                "{} STATS http_ram={:.1}MiB launcher_processes={count}",
                jiff::Timestamp::now().strftime("%H:%M:%SZ"),
                ram as f64 / 1048576.
            )
        }
    }
}

fn duration(ms: f64) -> String {
    if ms >= 1000. {
        format!("{:.1}s", ms / 1000.)
    } else {
        format!("{ms:.0}ms")
    }
}
fn count(n: u64, c: Color) -> Span<'static> {
    format!("{n:>5}").fg(if n == 0 { Color::DarkGray } else { c })
}
fn render(
    s: &State,
    port: u16,
    elapsed: Duration,
    width: usize,
    height: usize,
    scroll: &mut Scroll,
) -> Vec<Line<'static>> {
    let mut rows: Vec<_> = s.rows.iter().collect();
    rows.sort_unstable_by_key(|(_, r)| std::cmp::Reverse(r.order));
    let (mut ok, mut err, mut run, mut timed, mut ms) = (0, 0, 0, 0, 0.);
    for (_, r) in &rows {
        ok += r.ok;
        err += r.errors;
        run += r.running;
        if r.last.is_some() {
            timed += r.ok + r.errors;
            ms += r.total.as_secs_f64() * 1000.;
        }
    }
    let avg = if timed > 0 {
        duration(ms / timed as f64)
    } else {
        "-".into()
    };
    let cache = if s.hits + s.misses > 0 {
        format!("{:.0}%", 100. * s.hits as f64 / (s.hits + s.misses) as f64)
    } else {
        "-".into()
    };
    let t = elapsed.as_secs();
    let mut lines = Vec::new();
    if height >= 6 {
        lines.push(Line::from(vec![
            " MCPHubSTDIO ".bold().cyan(),
            " ONLINE ".green().bold(),
            format!(
                " http://127.0.0.1:{port}/mcp   uptime {:02}:{:02}:{:02}  R: restart",
                t / 3600,
                t / 60 % 60,
                t % 60
            )
            .into(),
        ]));
    }
    if height >= 12 && width >= 62 {
        let mut resources = s.resources.lines();
        for (name, value, label, stat) in [
            (
                "Processes",
                "  Count       RAM    ",
                "Events",
                (ok + err + run).to_string(),
            ),
            (
                "Launchers",
                resources.next().unwrap_or("  ..."),
                "Active",
                run.to_string(),
            ),
            (
                "MCPHub",
                resources.next().unwrap_or("  ..."),
                "Errors",
                err.to_string(),
            ),
            (
                "Backends",
                resources.next().unwrap_or("  ..."),
                "Avg latency",
                avg,
            ),
            (
                "Total",
                resources.next().unwrap_or("  ..."),
                "Cache hit",
                cache,
            ),
        ] {
            lines.push(Line::from(vec![
                format!(" {name:<10}{value:<22}   {label:<12}").into(),
                format!("{stat:>11}").fg(match label {
                    "Errors" if err > 0 => Color::Red,
                    "Active" if run > 0 => Color::Yellow,
                    _ => Color::Cyan,
                }),
            ]));
        }
    } else if height >= 6 {
        lines.push(Line::from(format!(
            " Events {}  Active {run}  Errors {err}  Avg {avg}  Cache {cache}",
            ok + err + run
        )));
    }
    let wide = width >= 64;
    let col = width.saturating_sub(if wide { 42 } else { 25 }).max(5);
    let times = if wide { "     Last     Avg" } else { "" };
    lines.push(
        Line::from(format!(
            " UTC      {:col$}   OK  ERR  RUN{times}",
            "Operation"
        ))
        .bold()
        .cyan(),
    );
    let free = height.saturating_sub(lines.len());
    let take = if rows.len() > free && free > 1 {
        free.saturating_sub(1)
    } else {
        free
    };
    let hidden = rows.len().saturating_sub(take);
    scroll.page = take;
    scroll.offset = scroll.offset.min(hidden);
    let total = rows.len();
    for (name, r) in rows.into_iter().skip(scroll.offset).take(take) {
        let color = if r.running > 0 {
            Color::Yellow
        } else if r.last_error {
            Color::Red
        } else {
            Color::Green
        };
        let mut spans = vec![
            format!(" {} ", r.time).into(),
            format!("{name:col$.col$}").fg(color),
            count(r.ok, Color::Green),
            count(r.errors, Color::Red),
            count(r.running, Color::Yellow),
        ];
        if wide {
            let (last, avg) = match r.last {
                Some(last) => (
                    duration(last.as_secs_f64() * 1000.),
                    duration(r.total.as_secs_f64() * 1000. / (r.ok + r.errors) as f64),
                ),
                None => ("-".into(), "-".into()),
            };
            spans.push(format!("{last:>9}{avg:>8}").into());
        }
        lines.push(Line::from(spans))
    }
    if hidden > 0 && free > 1 {
        lines.push(
            Line::from(format!(
                " {}-{}/{total}  ({hidden} hidden)  ↑↓  PgUp/PgDn  Home/End",
                scroll.offset + 1,
                scroll.offset + take
            ))
            .dark_gray(),
        )
    }
    lines
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn concurrent_calls_and_events() {
        let mut s = State {
            hits: 3,
            misses: 1,
            ..Default::default()
        };
        s.begin("x.run");
        s.begin("x.run");
        s.finish("x.run", false, Some(Duration::from_millis(40)));
        assert_eq!(s.rows["x.run"].running, 1);
        s.begin("HTTP 401");
        s.finish("HTTP 401", true, None);
        s.finish("x.run", true, Some(Duration::from_millis(80)));
        let lines = render(&s, 31322, Duration::ZERO, 80, 21, &mut Scroll::default());
        assert!(lines[5].to_string().contains("75%"));
        assert!(lines[4].to_string().contains("60ms"));
        let row = lines[7].to_string();
        assert!(
            row.contains("x.run") && row.ends_with("    1    1    0     80ms    60ms"),
            "{row}"
        );
        assert_eq!(lines[7].spans[1].style.fg, Some(Color::Red));
        assert!(lines[8].to_string().contains("HTTP 401"));
    }
    #[test]
    fn compact_view_keeps_latest() {
        let mut s = State::default();
        for i in 0..10 {
            s.begin(&format!("tool{i}"));
        }
        let lines = render(&s, 31322, Duration::ZERO, 48, 6, &mut Scroll::default());
        assert_eq!(lines.len(), 6);
        assert!(lines[3].to_string().contains("tool9"));
        assert_eq!(lines[3].spans[1].style.fg, Some(Color::Yellow));
        assert!(lines[5].to_string().contains("8 hidden"));
        assert!(lines[3].width() <= 48);
    }

    #[test]
    fn scroll_tracks_position_across_live_sort_and_resize() {
        use ratatui::crossterm::event::{KeyEvent, MouseEvent};
        let mut s = State::default();
        for i in 0..15 {
            s.begin(&format!("item{i}"));
        }
        let mut scroll = Scroll::default();
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        let wheel = |kind| {
            Event::Mouse(MouseEvent {
                kind,
                column: 0,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })
        };
        let view =
            |s: &State, scroll: &mut Scroll| render(s, 31322, Duration::ZERO, 80, 12, scroll);
        let first = view(&s, &mut scroll);
        assert_eq!(scroll.page, 4);
        scroll.handle(key(KeyCode::PageDown));
        let second = view(&s, &mut scroll);
        assert_eq!(&first[..7], &second[..7]);
        assert!(second[7].to_string().contains("item10 "));
        s.begin("new");
        assert!(view(&s, &mut scroll)[7].to_string().contains("item11 "));
        scroll.handle(wheel(MouseEventKind::ScrollDown));
        assert_eq!(scroll.offset, 7);
        scroll.handle(wheel(MouseEventKind::ScrollUp));
        scroll.handle(key(KeyCode::Up));
        assert_eq!(scroll.offset, 3);
        scroll.handle(key(KeyCode::End));
        assert!(view(&s, &mut scroll)[11].to_string().contains("13-16/16"));
        scroll.handle(Event::Resize(100, 30));
        let full = render(&s, 31322, Duration::ZERO, 100, 30, &mut scroll);
        assert_eq!(scroll.offset, 0);
        assert_eq!(full.len(), 23);
        assert!(full[7].to_string().contains("new"));
        assert!(!scroll.handle(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL
        ))));
    }
}
