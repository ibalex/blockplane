//! Drawing the `bp configure` screens. The main screen is one table: each array a
//! block of rows (heavy rules between arrays), its disks on the left, its volumes on
//! the right with how many snapshots and jobs each has, a Details box for whatever has
//! focus under it, and a bottom line. Red ✗ marks a problem now, yellow ! a warning;
//! the marks carry the meaning without color too. The new-array screens open as a
//! form over the table.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout as Split, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, Wrap};

use super::grid::{self, Col, Grid, Level, Src};
use super::runner::{Confirm, Job};
use super::{App, DiskRow, ENC, Item, Kind, Screen, Step, size};

const MIN_W: u16 = 80;
const MIN_H: u16 = 24;

fn focus() -> Style {
    Style::default().add_modifier(Modifier::REVERSED)
}

fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

fn bold() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

/// The one accent: teal, like a car's instrument panel. Column
/// headers, window titles and a running job only, so red and yellow still stand out.
/// Mid teal reads on dark and light backgrounds; plain cyan where the terminal has
/// no truecolor; none with NO_COLOR.
const TEAL: Color = Color::Rgb(0, 168, 168);

fn accent() -> Style {
    static C: std::sync::OnceLock<Option<Color>> = std::sync::OnceLock::new();
    let c = *C.get_or_init(|| {
        if std::env::var_os("NO_COLOR").is_some() {
            return None;
        }
        let ct = std::env::var("COLORTERM").unwrap_or_default();
        Some(if ct == "truecolor" || ct == "24bit" {
            TEAL
        } else {
            Color::Cyan
        })
    });
    match c {
        Some(c) => Style::default().fg(c),
        None => Style::default(),
    }
}

/// Column headers and window titles.
fn heading() -> Style {
    accent().add_modifier(Modifier::BOLD)
}

fn rule() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn level(l: Level) -> Style {
    match l {
        Level::Problem => Style::default().fg(Color::LightRed),
        Level::Warn => Style::default().fg(Color::Yellow),
        Level::Fine => Style::default(),
    }
}

fn mark(l: Level) -> &'static str {
    match l {
        Level::Problem => "✗ ",
        Level::Warn => "! ",
        Level::Fine => "",
    }
}

/// The JOBS cell: how many, `▶` while one of them runs, the mark of the worst.
fn jobs_count(v: &grid::VolRow) -> String {
    let run = if v.jobs.iter().any(|j| j.running.is_some()) {
        "▶"
    } else {
        ""
    };
    format!("{}{run}{}", mark(v.jobs_level), v.jobs.len())
}

fn step_title(s: Step) -> (usize, &'static str) {
    match s {
        Step::Start => (0, "Start"),
        Step::Disks => (1, "Disks"),
        Step::Layout => (2, "Layout"),
        Step::Details => (3, "Name and mount point"),
        Step::Volumes => (4, "Volumes"),
        Step::Schedules => (5, "Schedules"),
        Step::Review => (6, "Review"),
    }
}

/// The keys of the screen in front.
fn help(app: &App) -> String {
    if app.saving.is_some() {
        return "type a file name · Enter saves · Esc cancels".into();
    }
    if let Some(cf) = &app.confirm {
        return if !cf.runnable() {
            "Enter or Esc closes".into()
        } else if cf.word().is_some() {
            "type the name · Enter go on · Esc cancel · ↑↓ scroll".into()
        } else {
            "↑↓ scroll · Tab details".into()
        };
    }
    if app.want.is_some() {
        return "checking ...".into();
    }
    if app.menu.is_some() {
        return "↑↓ choose · Enter do it · Esc close".into();
    }
    if app.input.is_some() {
        return "type · Enter go on · Esc cancel".into();
    }
    let s: &str = match app.step {
        Step::Start => {
            return match app.screen {
                Screen::Main => {
                    "Enter act · Ctrl+N new · Del remove · j jobs · l log · q quit".into()
                }
                Screen::Snaps { .. } => {
                    "Enter act · Ctrl+N take one now · Del destroy · p prune · Esc back".into()
                }
                Screen::Jobs { filter, .. } => format!(
                    "Enter act · Ctrl+R run now · Del remove · Ctrl+N new job{} · Esc back",
                    if filter.is_some() { " · a all" } else { "" }
                ),
                Screen::Log { .. } => "Enter shows the output · Esc back".into(),
            };
        }
        Step::Disks => "↑↓ move · Space tick · Enter next · Esc back",
        Step::Layout => "↑↓ move · Enter pick · Esc back",
        Step::Details => "↑↓/Tab field · type to edit · ←→/Space choose · Enter next · Esc back",
        Step::Volumes => {
            "↑↓ row · Tab column · type to edit · Ctrl+N add · Ctrl+D delete · Enter next · Esc back"
        }
        Step::Schedules => {
            "↑↓ row · Tab column · Space on/off or task · type · Ctrl+N add · Ctrl+D delete · Enter next"
        }
        Step::Review => {
            if app.output.is_some() {
                "↑↓ scroll · s save the script · Esc back · q quit"
            } else {
                "↑↓ scroll · Enter run · s save as a script · Esc back · q quit"
            }
        }
    };
    s.into()
}

pub fn draw(f: &mut Frame, app: &App) {
    let area = f.area();
    if area.width < MIN_W || area.height < MIN_H {
        f.render_widget(
            Paragraph::new(format!(
                "bp configure needs at least {MIN_W}x{MIN_H}; this window is {}x{}. Make it bigger (q quits).",
                area.width, area.height
            ))
            .wrap(Wrap { trim: true }),
            area,
        );
        return;
    }
    let h = app.home();
    let g = grid::build(&h);
    let [top, main, bottom] = Split::vertical([
        Constraint::Length(1),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .areas(area);
    title_line(f, app, &g, top);
    let at = match app.screen {
        Screen::Main => main_screen(f, app, &g, main),
        Screen::Snaps { .. } => snaps_screen(f, app, &g, main),
        Screen::Jobs { .. } => jobs_screen(f, app, &g, main),
        Screen::Log { .. } => log_screen(f, app, main),
    };
    bottom_line(f, app, &g, bottom);
    if app.step != Step::Start {
        form(f, app);
    }
    if let Some((mtitle, items, sel)) = &app.menu {
        let (x, y) = at.unwrap_or((main.x + 2, main.y + 2));
        menu(f, mtitle, items, *sel, x, y);
    }
    if let Some((i, t)) = &app.input {
        input_box(f, &i.what, &i.prompt, t);
    }
    if let Some(cf) = &app.confirm {
        confirm(f, cf);
    }
    let shown = if app.watch || app.wizard_job {
        app.job.as_ref()
    } else {
        app.viewing.and_then(|i| app.runs.get(i))
    };
    if let Some(j) = shown {
        job(f, j);
    }
}

fn title_line(f: &mut Frame, app: &App, g: &Grid, area: Rect) {
    let arrays = g
        .blocks
        .iter()
        .filter(|b| matches!(b.src, Src::Array(_)))
        .count();
    let spare = g
        .blocks
        .iter()
        .find(|b| b.src == Src::Spare)
        .map(|b| b.disks.len())
        .unwrap_or(0);
    let mut left = vec![
        Span::styled(" bp configure", bold()),
        Span::styled(
            format!(
                " — {arrays} arra{} · {spare} spare disk{}",
                if arrays == 1 { "y" } else { "ys" },
                if spare == 1 { "" } else { "s" }
            ),
            dim(),
        ),
    ];
    let place = match app.screen {
        Screen::Snaps { blk, vol, .. } => g
            .blocks
            .get(blk)
            .and_then(|b| b.vols.get(vol))
            .map(|v| format!("   {} › snapshots", v.v.shown())),
        Screen::Jobs {
            filter: Some((b, r)),
            ..
        } => g.blocks.get(b).and_then(|x| x.vols.get(r)).map(|v| {
            if v.placeholder {
                format!("   {} › jobs", g.blocks[b].name)
            } else {
                format!("   {} › jobs", v.v.shown())
            }
        }),
        Screen::Jobs { filter: None, .. } => Some("   jobs".into()),
        Screen::Log { .. } => Some("   what ran".into()),
        Screen::Main => None,
    };
    if let Some(p) = place {
        left.push(Span::styled(p, bold()));
    }
    if app.dry_run {
        left.push(Span::styled("   (dry run: nothing will run)", dim()));
    }
    let right = "? keys · q quit ";
    let used: usize = left.iter().map(|s| s.content.chars().count()).sum();
    let pad = (area.width as usize).saturating_sub(used + right.len());
    left.push(Span::raw(" ".repeat(pad)));
    left.push(Span::styled(right, dim()));
    f.render_widget(Paragraph::new(Line::from(left)), area);
}

fn bottom_line(f: &mut Frame, app: &App, g: &Grid, area: Rect) {
    let keys = help(app);
    let left: Vec<Span> = match &app.message {
        Some(m) if m.starts_with('✗') => vec![Span::styled(m.clone(), level(Level::Problem))],
        Some(m) => vec![Span::styled(m.clone(), bold())],
        None => {
            let s = grid::summary(g);
            s.split(" · ")
                .enumerate()
                .flat_map(|(i, part)| {
                    let st = if part.starts_with('✗') {
                        level(Level::Problem)
                    } else if part.starts_with('!') {
                        level(Level::Warn)
                    } else {
                        Style::default()
                    };
                    let mut v = vec![];
                    if i > 0 {
                        v.push(Span::raw(" · "));
                    }
                    v.push(Span::styled(part.to_string(), st));
                    v
                })
                .collect()
        }
    };
    let used: usize = 1 + left
        .iter()
        .map(|s| s.content.chars().count())
        .sum::<usize>();
    let w = area.width as usize;
    let mut spans = vec![Span::raw(" ")];
    spans.extend(left);
    if used + keys.chars().count() + 2 <= w {
        spans.push(Span::raw(" ".repeat(w - used - keys.chars().count() - 1)));
        spans.push(Span::styled(keys, dim()));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Cut `s` to `w` characters (… at the end), padded to `w`.
fn fit(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n <= w {
        format!("{s:<w$}")
    } else if w == 0 {
        String::new()
    } else {
        let mut t: String = s.chars().take(w - 1).collect();
        t.push('…');
        t
    }
}

fn rfit(s: &str, w: usize) -> String {
    let n = s.chars().count();
    if n <= w {
        format!("{s:>w$}")
    } else {
        fit(s, w)
    }
}

/// The table's column widths for this screen width: ARRAY, DISK, VOLUME, SNAPS, JOBS.
fn widths(w: u16) -> [usize; 5] {
    let w = w as usize;
    let arr = if w >= 100 { 18 } else { 14 };
    let (disk, snaps, jobs) = (23, 7, 6);
    let vol = w.saturating_sub(arr + disk + snaps + jobs + 6).max(20);
    [arr, disk, vol, snaps, jobs]
}

/// A disk's state in a word: the backend's healthy words become `ok`.
fn disk_state(d: &super::DiskView, spare: bool) -> String {
    let s = d.state.to_lowercase();
    if spare && d.blank {
        return "blank".into();
    }
    match s.as_str() {
        _ if d.bad => d.state.to_uppercase(),
        "parity" | "data" | "spare" | "cache" | "log" | "special" => s,
        // A spare disk that holds something: a word for it (Details has it all).
        _ if spare => {
            let t = s.trim_start_matches("holds ");
            if t.contains("zfs") {
                "zfs pool".into()
            } else if t.contains("luks") || t.contains("crypt") {
                "locked".into()
            } else if t.contains("raid") {
                "md disk".into()
            } else {
                t.to_string()
            }
        }
        _ => "ok".into(),
    }
}

/// One table line in spans: each cell's text and style.
struct TLine {
    cells: Vec<(String, Style)>,
    heavy: bool,
}

/// The main screen: the table, the Details box. Returns where a menu opens (under the
/// focused cell).
fn main_screen(f: &mut Frame, app: &App, g: &Grid, area: Rect) -> Option<(u16, u16)> {
    let h = app.home();
    let (row, col) = app.focus(g);
    let (dtitle, dlines) = grid::details(g, &h, row, col);
    // The table needs rows + a rule between blocks + 4 (borders, header, its rule).
    let need = g.rows.len() + g.blocks.len().saturating_sub(1) + 4;
    let want_details = (wrapped(&dlines, area.width) + 2).max(5) as u16;
    let room = area.height.saturating_sub(want_details.min(12));
    let table_h = (need as u16).min(room).max(6);
    let details_h = area.height.saturating_sub(table_h).min(want_details);
    let [tarea, darea] =
        Split::vertical([Constraint::Length(table_h), Constraint::Length(details_h)]).areas(area);
    let at = table(f, app, g, row, col, tarea);
    details_box(f, &dtitle, &dlines, darea);
    at
}

/// How many screen lines the Details text takes at this width (title included).
fn wrapped(lines: &[(Level, String)], width: u16) -> usize {
    let w = (width as usize).saturating_sub(4).max(10);
    1 + lines
        .iter()
        .map(|(_, t)| t.chars().count().div_ceil(w).max(1))
        .sum::<usize>()
}

fn table(
    f: &mut Frame,
    app: &App,
    g: &Grid,
    row: usize,
    col: Col,
    area: Rect,
) -> Option<(u16, u16)> {
    let [wa, wd, wv, ws, wj] = widths(area.width);
    // Every body line: Some(row) or None for the rule between two blocks.
    let mut lines: Vec<Option<usize>> = vec![];
    for (i, &(b, r)) in g.rows.iter().enumerate() {
        if r == 0 && b > 0 {
            lines.push(None);
        }
        lines.push(Some(i));
    }
    let body_h = (area.height as usize).saturating_sub(4).max(1);
    let focus_line = lines.iter().position(|l| *l == Some(row)).unwrap_or(0);
    let mut top = app.top.get().min(lines.len().saturating_sub(1));
    if focus_line < top {
        top = focus_line.saturating_sub(1);
    } else if focus_line >= top + body_h {
        top = focus_line + 1 - body_h;
    }
    top = top.min(lines.len().saturating_sub(body_h));
    app.top.set(top);
    let shown: Vec<Option<usize>> = lines.iter().skip(top).take(body_h).cloned().collect();
    // The array's name goes in the middle of its block's visible rows.
    let mut name_at: std::collections::HashMap<usize, usize> = Default::default();
    for (b, blk) in g.blocks.iter().enumerate() {
        let vis: Vec<usize> = shown
            .iter()
            .flatten()
            .filter(|&&r| g.rows[r].0 == b)
            .cloned()
            .collect();
        if vis.is_empty() {
            continue;
        }
        let n = vis.len();
        let lines_needed = 1 + blk.sub.len();
        let first = if n > 2 && n >= lines_needed {
            ((n - lines_needed) / 2).min(n - lines_needed)
        } else {
            0
        };
        name_at.insert(b, vis[first]);
    }
    let mut out: Vec<Line> = vec![];
    let hr = |l: &str, m: &str, r: &str| -> Line {
        let s = format!(
            "{l}{}{m}{}{m}{}{m}{}{m}{}{r}",
            "━".repeat(wa),
            "━".repeat(wd),
            "━".repeat(wv),
            "━".repeat(ws),
            "━".repeat(wj)
        );
        Line::styled(s, rule())
    };
    out.push(hr("┏", "┯", "┓"));
    let vname = (wv / 3).clamp(12, 24);
    let vfs = 6;
    let vused = 5;
    let vmount = wv.saturating_sub(1 + vname + 1 + vfs + vused + 1);
    let head = TLine {
        cells: vec![
            (format!(" {}", fit("ARRAY", wa - 1)), heading()),
            (
                format!(
                    " {} {} {}",
                    fit("DISK", 7),
                    rfit("SIZE", 5),
                    fit("STATE", wd - 15)
                ),
                heading(),
            ),
            (
                format!(
                    " {} {} {} {}",
                    fit("VOLUME", vname),
                    fit("MOUNT", vmount),
                    fit("FS", vfs - 1),
                    rfit("USED", vused)
                ),
                heading(),
            ),
            (format!("{} ", rfit("SNAPS", ws - 1)), heading()),
            (format!("{} ", rfit("JOBS", wj - 1)), heading()),
        ],
        heavy: false,
    };
    out.push(tline(&head));
    out.push(hr("┣", "┿", "┫"));
    let mut at = None;
    for (li, l) in shown.iter().enumerate() {
        let Some(r) = *l else {
            out.push(hr("┣", "┿", "┫"));
            continue;
        };
        let (b, i) = g.rows[r];
        let blk = &g.blocks[b];
        let y = area.y + 3 + li as u16;
        // ARRAY: name (with its mark) then the kind and state under it.
        let arr = match name_at.get(&b) {
            Some(&nr) if nr <= r => {
                let k = rows_between(g, &shown, nr, r);
                if k == 0 {
                    let fresh = app.fresh.contains(&format!("b:{}", blk.name));
                    (
                        format!(
                            "{}{}",
                            if fresh { "●" } else { " " },
                            fit(&format!("{}{}", mark(blk.level), blk.name), wa - 1)
                        ),
                        level(blk.level).add_modifier(Modifier::BOLD),
                    )
                } else if let Some(s) = blk.sub.get(k - 1) {
                    let s = &if s.chars().count() > wa - 1 {
                        s.replace(" + ", "+")
                    } else {
                        s.clone()
                    };
                    let st = if k >= 2 || s.chars().all(|c| !c.is_lowercase()) {
                        level(blk.level)
                    } else {
                        dim()
                    };
                    (format!(" {}", fit(s, wa - 1)), st)
                } else {
                    (" ".repeat(wa), Style::default())
                }
            }
            _ => (" ".repeat(wa), Style::default()),
        };
        let disk = match blk.disks.get(i) {
            Some(d) => {
                let st = disk_state(d, blk.src == Src::Spare);
                let fresh = app.fresh.contains(&format!("d:{}/{}", blk.name, d.name));
                (
                    format!(
                        "{}{} {} {}",
                        if fresh { "●" } else { " " },
                        fit(&d.name, 7),
                        rfit(&d.size, 5),
                        fit(&st, wd - 15)
                    ),
                    if d.bad {
                        level(Level::Problem)
                    } else {
                        Style::default()
                    },
                )
            }
            None => (" ".repeat(wd), Style::default()),
        };
        let (vol, snaps, jobs) = match blk.vols.get(i) {
            Some(v) if v.placeholder => (
                (format!(" {}", fit("(no volumes)", wv - 1)), dim()),
                (format!("{} ", rfit("—", ws - 1)), dim()),
                (
                    format!("{} ", rfit(&jobs_count(v), wj - 1)),
                    level(v.jobs_level),
                ),
            ),
            Some(v) => {
                let fresh = app.fresh.contains(&format!("v:{}", v.v.full));
                let mount = if v.v.mount == "-" { "—" } else { &v.v.mount };
                let fs = v.v.fs.split(", ").last().unwrap_or("").to_string();
                let fs = match fs.as_str() {
                    f if f.contains("mergerfs") => "fuse".to_string(),
                    f => f.trim_start_matches("zvol: ").to_string(),
                };
                (
                    (
                        format!(
                            "{}{} {} {} {}",
                            if fresh { "●" } else { " " },
                            fit(&v.v.name, vname),
                            fit(mount, vmount),
                            fit(&fs, vfs - 1),
                            rfit(&v.v.used, vused)
                        ),
                        Style::default(),
                    ),
                    (
                        format!(
                            "{} ",
                            rfit(
                                &v.snaps
                                    .as_ref()
                                    .map(|s| s.len().to_string())
                                    .unwrap_or("—".into()),
                                ws - 1
                            )
                        ),
                        if v.snaps.is_none() {
                            dim()
                        } else {
                            Style::default()
                        },
                    ),
                    (
                        format!("{} ", rfit(&jobs_count(v), wj - 1)),
                        level(v.jobs_level),
                    ),
                )
            }
            None => (
                (" ".repeat(wv), Style::default()),
                (" ".repeat(ws), Style::default()),
                (" ".repeat(wj), Style::default()),
            ),
        };
        let mut cells = vec![arr, disk, vol, snaps, jobs];
        if r == row || (col == Col::Array && g.rows[row].0 == b && name_at.get(&b) == Some(&r)) {
            let ci = grid::COLS.iter().position(|c| *c == col).unwrap_or(0);
            let show = if col == Col::Array {
                name_at.get(&b) == Some(&r)
            } else {
                r == row
            };
            if show {
                cells[ci].1 = cells[ci].1.add_modifier(Modifier::REVERSED);
                let x = area.x
                    + 1
                    + [
                        0,
                        wa + 1,
                        wa + wd + 2,
                        wa + wd + wv + 3,
                        wa + wd + wv + ws + 4,
                    ][ci] as u16;
                at = Some((x, y));
            }
        }
        out.push(tline(&TLine {
            cells,
            heavy: false,
        }));
    }
    out.push(hr("┗", "┷", "┛"));
    f.render_widget(Paragraph::new(out), area);
    at
}

/// How many visible rows of the same block lie from `from` to `to`.
fn rows_between(g: &Grid, shown: &[Option<usize>], from: usize, to: usize) -> usize {
    let b = g.rows[from].0;
    shown
        .iter()
        .flatten()
        .filter(|&&r| g.rows[r].0 == b && r > from && r <= to)
        .count()
}

fn tline(t: &TLine) -> Line<'static> {
    let _ = t.heavy;
    let mut spans = vec![Span::styled("┃", rule())];
    for (i, (text, st)) in t.cells.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("│", rule()));
        }
        spans.push(Span::styled(text.clone(), *st));
    }
    spans.push(Span::styled("┃", rule()));
    Line::from(spans)
}

fn details_box(f: &mut Frame, title: &str, lines: &[(Level, String)], area: Rect) {
    if area.height < 3 {
        return;
    }
    let b = Block::default()
        .borders(Borders::ALL)
        .border_style(rule())
        .padding(ratatui::widgets::Padding::horizontal(1))
        .title(Span::styled(" Details ", heading()));
    let inner = b.inner(area);
    f.render_widget(b, area);
    let mut out = vec![Line::styled(title.to_string(), bold())];
    out.extend(
        lines
            .iter()
            .map(|(l, t)| Line::styled(t.clone(), level(*l))),
    );
    f.render_widget(Paragraph::new(out).wrap(Wrap { trim: false }), inner);
}

/// A list screen (snapshots, jobs, log): a header, rows, the selected one reversed,
/// with its Details box under it.
#[allow(clippy::too_many_arguments)]
fn list_screen(
    f: &mut Frame,
    area: Rect,
    head: &[(&str, u16)],
    rows: &[(Vec<String>, Style)],
    sel: usize,
    empty: &str,
    dtitle: &str,
    dlines: &[(Level, String)],
) -> Option<(u16, u16)> {
    let details_h = ((dlines.len() + 3) as u16).clamp(5, 9);
    let [tarea, darea] =
        Split::vertical([Constraint::Min(4), Constraint::Length(details_h)]).areas(area);
    let block = Block::default().borders(Borders::ALL).border_style(rule());
    let inner = block.inner(tarea);
    f.render_widget(block, tarea);
    if rows.is_empty() {
        f.render_widget(Paragraph::new(format!(" {empty}")).style(dim()), inner);
    } else {
        let widths: Vec<Constraint> = head.iter().map(|(_, w)| Constraint::Length(*w)).collect();
        let t = Table::new(
            rows.iter()
                .map(|(c, st)| Row::new(c.iter().map(|x| Cell::from(x.clone()))).style(*st)),
            widths,
        )
        .header(Row::new(head.iter().map(|(h, _)| Cell::from(*h))).style(heading()))
        .row_highlight_style(focus());
        let mut state = ratatui::widgets::TableState::default().with_selected(Some(sel));
        f.render_stateful_widget(t, inner, &mut state);
    }
    details_box(f, dtitle, dlines, darea);
    let shown = sel as u16 + 1;
    Some((
        inner.x + 2,
        (inner.y + shown).min(inner.bottom().saturating_sub(1)),
    ))
}

fn snaps_screen(f: &mut Frame, app: &App, g: &Grid, area: Rect) -> Option<(u16, u16)> {
    let Screen::Snaps { blk, vol, sel } = app.screen else {
        return None;
    };
    let h = app.home();
    let (head, rows) = app.snap_rows(g);
    let sel = sel.min(rows.len().saturating_sub(1));
    let measuring = app.sizes.is_some();
    let table: Vec<(Vec<String>, Style)> = rows
        .iter()
        .map(|r| {
            let by = match (&r.label, r.managed) {
                (Some(l), true) => l.clone(),
                _ => "other".into(),
            };
            let size = if !r.used.is_empty() {
                r.used.clone()
            } else if measuring {
                "…".into()
            } else {
                "-".into()
            };
            // "[base]" after the name of the snapshot the live data grew from.
            let name = if r.base {
                format!("{}  [base]", r.name)
            } else {
                r.name.clone()
            };
            (vec![name, r.when.clone(), size, by], Style::default())
        })
        .collect();
    let v = g.blocks.get(blk).and_then(|b| b.vols.get(vol));
    let mut lines = vec![];
    let title;
    match rows.get(sel) {
        Some(r) => {
            title = format!(
                "{} · {}",
                r.name,
                v.map(|v| v.v.shown()).unwrap_or_default()
            );
            let mut l = vec![format!("taken {}", r.when)];
            if let (Some(l2), true) = (&r.label, r.managed) {
                l.push(if l2 == "manual" {
                    "by hand".to_string()
                } else {
                    format!("by job {l2}")
                });
            } else {
                l.push("not made by bp (prune leaves it)".into());
            }
            match (r.bytes, measuring) {
                (Some(b), _) => l.push(format!("holds {} that no other snapshot shares", size(b))),
                (None, true) => l.push("measuring its size …".into()),
                (None, false) => {}
            }
            lines.push((Level::Fine, l.join(" · ")));
            let newer = sel;
            if r.backend == "btrfs" {
                lines.push((
                    Level::Fine,
                    "rolling back keeps the other snapshots; it asks whether to snapshot the current data first".into(),
                ));
            } else {
                lines.push((
                    if newer > 0 { Level::Warn } else { Level::Fine },
                    if newer > 0 {
                        format!("rolling back to it also destroys the {newer} newer snapshot(s)")
                    } else {
                        "the newest: rolling back loses only changes made since it".into()
                    },
                ));
            }
        }
        None => title = v.map(|v| v.v.shown()).unwrap_or_default(),
    }
    let total = head
        .as_ref()
        .and_then(|x| x.bytes)
        .or_else(|| v.and_then(|v| v.snap_total));
    lines.push((
        Level::Fine,
        format!(
            "{} snapshot(s){}",
            rows.len(),
            total
                .map(|t| format!(", {} in all", size(t)))
                .unwrap_or_default()
        ),
    ));
    let _ = h;
    list_screen(
        f,
        area,
        &[("SNAPSHOT", 48), ("TAKEN", 18), ("SIZE", 9), ("BY", 20)],
        &table,
        sel,
        "no snapshots yet: Ctrl+N takes one",
        &title,
        &lines,
    )
}

fn jobs_screen(f: &mut Frame, app: &App, g: &Grid, area: Rect) -> Option<(u16, u16)> {
    let Screen::Jobs { sel, .. } = app.screen else {
        return None;
    };
    let h = app.home();
    let rows = app.job_rows(g, &h);
    let sel = sel.min(rows.len().saturating_sub(1));
    let table: Vec<(Vec<String>, Style)> = rows
        .iter()
        .map(|s| {
            let last = grid::last_run(s, h.now);
            let st = if last.starts_with("FAILED") {
                level(Level::Problem)
            } else if s.running.is_some() {
                accent()
            } else {
                Style::default()
            };
            (
                vec![
                    grid::when_next(s, h.now),
                    s.id.clone(),
                    s.task.clone(),
                    if s.target.is_empty() {
                        "all".into()
                    } else {
                        s.target.clone()
                    },
                    s.when.clone(),
                    last,
                ],
                st,
            )
        })
        .collect();
    let (title, lines) = match rows.get(sel) {
        Some(s) => (
            format!(
                "{} · {} of {}",
                s.id,
                s.task,
                if s.target.is_empty() {
                    "all arrays"
                } else {
                    &s.target
                }
            ),
            vec![
                (
                    Level::Fine,
                    format!(
                        "{} · next {} · last {}",
                        s.when,
                        grid::when_next(s, h.now),
                        grid::last_run(s, h.now)
                    ),
                ),
                (
                    Level::Fine,
                    format!(
                        "runs as systemd timer blockplane-{}.timer · Enter: run now, show output, remove",
                        s.id
                    ),
                ),
            ],
        ),
        None => ("jobs".into(), vec![]),
    };
    list_screen(
        f,
        area,
        &[
            ("NEXT", 14),
            ("ID", 16),
            ("TASK", 15),
            ("ON", 16),
            ("EVERY", 14),
            ("LAST", 24),
        ],
        &table,
        sel,
        "no jobs: Ctrl+N adds one",
        &title,
        &lines,
    )
}

fn log_screen(f: &mut Frame, app: &App, area: Rect) -> Option<(u16, u16)> {
    let Screen::Log { sel } = app.screen else {
        return None;
    };
    let now = crate::timeutil::now();
    let runs: Vec<&Job> = app.runs.iter().rev().collect();
    let sel = sel.min(runs.len().saturating_sub(1));
    let table: Vec<(Vec<String>, Style)> = runs
        .iter()
        .map(|j| {
            let (r, st) = match j.done {
                Some(true) => ("ok", Style::default()),
                Some(false) => ("FAILED", level(Level::Problem)),
                None => ("running", Style::default()),
            };
            (
                vec![
                    crate::timeutil::ago(now - j.started),
                    j.what.clone(),
                    r.into(),
                    j.cmds.len().to_string(),
                ],
                st,
            )
        })
        .collect();
    let (title, lines) = match runs.get(sel) {
        Some(j) => (
            j.what.clone(),
            j.cmds
                .iter()
                .map(|c| (Level::Fine, format!("$ bp {}", c.join(" "))))
                .chain(
                    j.log
                        .iter()
                        .map(|p| (Level::Fine, format!("logged in {}", p.display()))),
                )
                .collect::<Vec<_>>(),
        ),
        None => ("".into(), vec![]),
    };
    list_screen(
        f,
        area,
        &[("WHEN", 14), ("WHAT", 50), ("RESULT", 9), ("COMMANDS", 9)],
        &table,
        sel,
        "nothing ran yet",
        &title,
        &lines,
    )
}

/// The new-array (or add-to-array) screens, as a form over the table.
fn form(f: &mut Frame, app: &App) {
    let full = f.area();
    let r = Rect {
        x: full.x,
        y: full.y + 1,
        width: full.width,
        height: full.height.saturating_sub(2),
    };
    f.render_widget(ratatui::widgets::Clear, r);
    let (n, t) = step_title(app.step);
    let title = match &app.existing {
        Some(e) => format!(" Add to {}: {t} ", e.name),
        None => format!(" New array · step {n} of 6: {t} "),
    };
    let b = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(title, heading()));
    let inner = b.inner(r);
    f.render_widget(b, r);
    let [body, msg, keys] = Split::vertical([
        Constraint::Min(3),
        Constraint::Length(2),
        Constraint::Length(1),
    ])
    .areas(inner);
    match app.step {
        Step::Start => {}
        Step::Disks => disks(f, app, body),
        Step::Layout => layout(f, app, body),
        Step::Details => details(f, app, body),
        Step::Volumes => volumes(f, app, body),
        Step::Schedules => schedules(f, app, body),
        Step::Review => review(f, app, body),
    }
    let m = match &app.saving {
        Some(p) => format!(" Save to: {p}█"),
        None => app
            .message
            .clone()
            .map(|m| format!(" {m}"))
            .unwrap_or_default(),
    };
    f.render_widget(
        Paragraph::new(m).style(bold()).wrap(Wrap { trim: false }),
        msg,
    );
    f.render_widget(Paragraph::new(format!(" {}", help(app))).style(dim()), keys);
}

/// A line being typed for an action (a size, properties, retention).
fn input_box(f: &mut Frame, what: &str, prompt: &str, text: &str) {
    let inner = window(f, what, 6);
    f.render_widget(
        Paragraph::new(vec![
            Line::raw(prompt.to_string()),
            Line::raw(""),
            Line::styled(format!("> {text}█"), bold()),
        ])
        .wrap(Wrap { trim: false }),
        inner,
    );
}

/// An action menu, its left edge at `x`, under the row at `row_y` (or above it when
/// there is no room below).
fn menu(f: &mut Frame, title: &str, items: &[Item], sel: usize, x: u16, row_y: u16) {
    let full = f.area();
    let w = items
        .iter()
        .map(|(_, l, _)| l.chars().count() as u16 + 12)
        .chain([title.chars().count() as u16 + 6])
        .max()
        .unwrap_or(20)
        .clamp(24, full.width.saturating_sub(4));
    let hgt = (items.len() as u16 + 2).min(full.height);
    let below = row_y + 1;
    let y = if below + hgt <= full.bottom().saturating_sub(3) {
        below
    } else {
        row_y.saturating_sub(hgt)
    };
    let pop = Rect {
        x: x.min(full.right().saturating_sub(w)),
        y,
        width: w,
        height: hgt,
    };
    let lines: Vec<Line> = items
        .iter()
        .enumerate()
        .map(|(i, (k, l, _))| {
            // Only keys that work are shown: Delete and Ctrl+R.
            let key = match k {
                'd' => "Del",
                'R' => "Ctrl+R",
                _ => "",
            };
            let text = format!(
                " {l:<width$} {key:>6} ",
                width = (w as usize).saturating_sub(10)
            );
            if i == sel {
                Line::styled(text, focus())
            } else {
                Line::raw(text)
            }
        })
        .collect();
    f.render_widget(ratatui::widgets::Clear, pop);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(Span::styled(format!(" {title} "), heading())),
        ),
        pop,
    );
}

/// A window in the middle of the screen, cleared, with a border and title.
fn window(f: &mut Frame, title: &str, want_h: u16) -> Rect {
    let full = f.area();
    let w = full.width.saturating_sub(6).min(100);
    let h = want_h.min(full.height.saturating_sub(4)).max(8);
    let r = Rect {
        x: full.x + (full.width - w) / 2,
        y: full.y + (full.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    };
    f.render_widget(ratatui::widgets::Clear, r);
    let b = Block::default()
        .borders(Borders::ALL)
        .padding(ratatui::widgets::Padding::new(1, 1, 0, 0))
        .title(Span::styled(format!(" {title} "), heading()));
    let inner = b.inner(r);
    f.render_widget(b, r);
    inner
}

/// What the commands would do, and the question.
fn confirm(f: &mut Frame, cf: &Confirm) {
    let lines = cf.lines();
    let title = if cf.title.is_empty() {
        &cf.what
    } else {
        &cf.title
    };
    let more = if cf.details {
        "Tab less"
    } else {
        "Tab details"
    };
    // The question, then the keys on a line of their own so they always show.
    let (q, keys): (Vec<String>, String) = if !cf.runnable() {
        (
            vec!["Nothing will run.".into()],
            format!("Esc closes · {more}"),
        )
    } else if let Some(w) = cf.word() {
        (
            vec![format!("Type {w} to erase everything on it: {}█", cf.typed)],
            format!("Enter runs it · Esc cancels · {more}"),
        )
    } else {
        // Just the question, then "Confirm [yes|NO]:", nothing else; Enter alone is no.
        let mut q: Vec<String> = match cf.asks.get(cf.asked) {
            Some(a) => a.lines().map(String::from).collect(),
            None if cf.soft_question().is_some() => vec![cf.soft_question().unwrap_or_default()],
            None if cf.tty() => vec!["Asks a passphrase on the terminal. Run it?".into()],
            None => vec!["Run it?".into()],
        };
        if cf.asks.len() > 1 {
            if let Some(last) = q.last_mut() {
                last.push_str(&format!(" ({} of {})", cf.asked + 1, cf.asks.len()));
            }
        }
        let opts = if cf.default_yes {
            "YES|no".to_string()
        } else {
            format!("{}|NO", cf.yes_word())
        };
        (q, format!("Confirm [{opts}]: {}█", cf.typed))
    };
    let width = (f.area().width as usize).saturating_sub(12).max(20);
    let qh: u16 = q
        .iter()
        .map(|l| (l.chars().count() / width + 1) as u16)
        .sum::<u16>()
        + 1;
    let inner = window(f, title, lines.len() as u16 + qh + 5);
    let [text, _, ask] = Split::vertical([
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(qh),
    ])
    .areas(inner);
    let max = (lines.len() as u16).saturating_sub(text.height);
    let body: Vec<Line> = lines
        .iter()
        .map(|l| {
            if l.starts_with("bp ") {
                Line::styled(l.clone(), bold())
            } else {
                Line::raw(l.clone())
            }
        })
        .collect();
    f.render_widget(Paragraph::new(body).scroll((cf.scroll.min(max), 0)), text);
    let mut ql: Vec<Line> = q.into_iter().map(|l| Line::styled(l, bold())).collect();
    ql.push(Line::raw(keys));
    f.render_widget(Paragraph::new(ql).wrap(Wrap { trim: false }), ask);
}

/// The commands' output as it comes, then how they ended.
fn job(f: &mut Frame, j: &Job) {
    let state = match j.done {
        None => "running",
        Some(true) => "done",
        Some(false) => "stopped",
    };
    let full = f.area();
    let inner = window(
        f,
        &format!("{} · {state}", j.what),
        full.height.saturating_sub(8),
    );
    let [text, foot] = Split::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
    let h = text.height as usize;
    // Long lines (an error from a tool) wrap instead of being cut off; a wrapped
    // line keeps the bold of its start.
    let w = (text.width as usize).max(10);
    let lines: Vec<(String, bool)> = j
        .lines
        .iter()
        .flat_map(|l| {
            let strong =
                l.starts_with("$ ") || l.starts_with("done: ") || l.starts_with("stopped: ");
            let chars: Vec<char> = l.chars().collect();
            chars
                .chunks(w)
                .map(|c| (c.iter().collect::<String>(), strong))
                .collect::<Vec<_>>()
                .into_iter()
                .chain(chars.is_empty().then(|| (String::new(), false)))
                .collect::<Vec<_>>()
        })
        .collect();
    let end = lines
        .len()
        .saturating_sub(j.back as usize)
        .max(h.min(lines.len()));
    let start = end.saturating_sub(h);
    let body: Vec<Line> = lines[start..end]
        .iter()
        .map(|(l, strong)| {
            if *strong {
                Line::styled(l.clone(), bold())
            } else {
                Line::raw(l.clone())
            }
        })
        .collect();
    f.render_widget(Paragraph::new(body), text);
    let log = j
        .log
        .as_ref()
        .map(|p| format!(" · log: {}", p.display()))
        .unwrap_or_default();
    let keys = match j.done {
        None => format!("bp is working; this stays until it ends{log}"),
        Some(_) => format!("Enter closes · ↑↓ scroll{log}"),
    };
    f.render_widget(Paragraph::new(keys).style(dim()), foot);
}

fn disks(f: &mut Frame, app: &App, area: Rect) {
    let [intro, table, foot] = Split::vertical([
        Constraint::Length(2),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(area);
    f.render_widget(
        Paragraph::new(
            "Pick the disks for the new array. Disks in use can't be picked; the note says why.",
        ),
        intro,
    );
    let rows: Vec<Row> = app
        .disks
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let tick = match (&d.why, app.picked[i]) {
                (Some(_), _) => "   ",
                (None, true) => "[x]",
                (None, false) => "[ ]",
            };
            let mut r = Row::new(vec![
                Cell::from(tick),
                Cell::from(d.name.clone()),
                Cell::from(size(d.size)),
                Cell::from(d.kind.clone()),
                Cell::from(d.model.clone()),
                Cell::from(d.serial.clone()),
                Cell::from(match (&d.why, &d.keep, &d.mounted) {
                    (Some(w), _, _) => w.clone(),
                    (None, Some(fs), Some(mp)) => {
                        format!("{fs} at {mp}, kept: pool only")
                    }
                    (None, Some(fs), None) => format!("{fs}, kept: pool only"),
                    _ => String::new(),
                }),
            ]);
            if d.why.is_some() {
                r = r.style(dim());
            }
            if i == app.cursor {
                r = r.style(focus());
            }
            r
        })
        .collect();
    let t = Table::new(
        rows,
        [
            Constraint::Length(3),
            Constraint::Length(9),
            Constraint::Length(7),
            Constraint::Length(4),
            Constraint::Length(16),
            Constraint::Length(14),
            Constraint::Min(10),
        ],
    )
    .header(Row::new(vec!["", "DISK", "SIZE", "KIND", "MODEL", "SERIAL", "NOTE"]).style(bold()));
    f.render_widget(t, table);
    let picked = app.picked_disks();
    let total: u64 = picked.iter().map(|d| d.size).sum();
    f.render_widget(
        Paragraph::new(format!(
            "picked: {} disks, {} in all",
            picked.len(),
            size(total)
        )),
        foot,
    );
}

fn layout(f: &mut Frame, app: &App, area: Rect) {
    let [intro, table] = Split::vertical([Constraint::Length(2), Constraint::Min(3)]).areas(area);
    let names: Vec<String> = app.picked_disks().iter().map(|d| d.name.clone()).collect();
    f.render_widget(
        Paragraph::new(format!(
            "How to use {} ({}). Dimmed ones can't be made now: GOOD FOR says why.",
            if names.len() == 1 {
                "this disk"
            } else {
                "these disks"
            },
            names.join(", ")
        ))
        .wrap(Wrap { trim: true }),
        intro,
    );
    let rows: Vec<Row> = app
        .layouts
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let fail = match l.fail {
                0 => "none".to_string(),
                1 => "1 disk".to_string(),
                n => format!("{n} disks"),
            };
            let about = if l.ok() {
                l.about.to_string()
            } else {
                l.reason(app.family)
            };
            let (usable, fail) = if l.usable == 0 && !l.why.is_empty() {
                (String::new(), String::new())
            } else {
                (size(l.usable), fail)
            };
            let r = Row::new(vec![l.label.clone(), usable, fail, about]);
            match (i == app.layout, l.ok()) {
                (true, true) => r.style(focus()),
                (true, false) => r.style(focus().add_modifier(Modifier::DIM)),
                (false, true) => r,
                (false, false) => r.style(dim()),
            }
        })
        .collect();
    let t = Table::new(
        rows,
        [
            Constraint::Length(22),
            Constraint::Length(9),
            Constraint::Length(10),
            Constraint::Min(20),
        ],
    )
    .header(Row::new(vec!["LAYOUT", "USABLE", "CAN FAIL", "GOOD FOR"]).style(bold()));
    f.render_widget(t, table);
}

fn field<'a>(label: &'a str, value: String, focused: bool, note: &'a str) -> Line<'a> {
    let v = if focused {
        format!("{value}█")
    } else {
        value
    };
    Line::from(vec![
        Span::styled(format!("{label:<14}"), bold()),
        Span::styled(
            format!(" {v:<40}"),
            if focused { focus() } else { Style::default() },
        ),
        Span::styled(format!("  {note}"), dim()),
    ])
}

fn details(f: &mut Frame, app: &App, area: Rect) {
    let l = app.current();
    let mut lines = vec![
        Line::from(format!(
            "{} on {} disks, {} usable.",
            l.map(|l| l.label.as_str()).unwrap_or(""),
            app.picked_disks().len(),
            size(l.map(|l| l.usable).unwrap_or(0))
        )),
        Line::from(""),
    ];
    let name_note = match app.kind() {
        Kind::Zfs => "the pool's name",
        Kind::Single => "the filesystem label",
        _ => "the array's name",
    };
    lines.push(field("Name", app.name.clone(), app.field == 0, name_note));
    if app.kind() == Kind::MdLvm {
        let fs = format!("< {} >", app.fs);
        lines.push(field(
            "Filesystem",
            fs,
            app.field == 1,
            "for the volumes: xfs or ext4",
        ));
    } else {
        let note = match app.kind() {
            Kind::Zfs => "the pool's root; datasets go below it",
            Kind::Single => "where the disk is mounted",
            _ => "the top of the filesystem; subvolumes go below it",
        };
        lines.push(field(
            "Mount point",
            app.mount.clone(),
            app.field == 1,
            note,
        ));
    }
    if app.can_encrypt() {
        let what = if matches!(app.kind(), Kind::MdLvm | Kind::MdBtrfs) {
            "on the md array"
        } else {
            "under each disk"
        };
        lines.push(field(
            "Encryption",
            format!("< {} >", ENC[app.enc]),
            app.field == 2,
            what,
        ));
    }
    if app.kind() == Kind::Pooled {
        let (parity, data) = app.pooled_roles();
        let names = |v: &[&DiskRow]| {
            v.iter()
                .map(|d| d.name.clone())
                .collect::<Vec<_>>()
                .join(", ")
        };
        lines.push(Line::from(""));
        let kept: Vec<&DiskRow> = parity
            .iter()
            .chain(&data)
            .filter(|d| d.keep.is_some())
            .copied()
            .collect();
        lines.push(Line::from(format!(
            "Parity on {}, data on {}. Empty disks are formatted XFS and mounted under /mnt; the pool goes at the mount point above.",
            names(&parity),
            names(&data)
        )));
        if !kept.is_empty() {
            lines.push(Line::from(format!(
                "Kept as they are, with their files: {} (mounted where they are, or under /mnt).",
                names(&kept)
            )));
        }
        if parity.iter().any(|d| d.keep.is_some()) {
            lines.push(Line::from(
                "The parity disk keeps its files: it needs free space as large as the biggest data disk.",
            ));
        }
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
}

fn volumes(f: &mut Frame, app: &App, area: Rect) {
    let [intro, table] = Split::vertical([Constraint::Length(3), Constraint::Min(3)]).areas(area);
    let has = match &app.existing {
        Some(e) if !e.vols.is_empty() => format!(" It has: {}.", e.vols.join(", ")),
        _ => String::new(),
    };
    let what = match app.kind() {
        Kind::Zfs => format!(
            "Datasets in {}. Leave MOUNT empty to mount below {}.{has}",
            app.name, app.mount
        ),
        Kind::MdLvm => format!(
            "Logical volumes in {}, each with {} and its own mount point.{has}",
            app.name, app.fs
        ),
        _ => format!(
            "Subvolumes in {}. Leave MOUNT empty to reach them below {}.{has}",
            app.name, app.mount
        ),
    };
    f.render_widget(Paragraph::new(what).wrap(Wrap { trim: true }), intro);
    let sized = app.sized();
    let rows: Vec<Row> = app
        .vols
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let mut cells: Vec<(String, usize)> = vec![(v.name.clone(), 0)];
            if sized {
                cells.push((v.size.clone(), 1));
            }
            let mount = if v.mount.is_empty() && i != app.cursor {
                match app.kind() {
                    Kind::MdLvm => "(not mounted)".to_string(),
                    _ => format!("({}/{})", app.mount, v.name),
                }
            } else {
                v.mount.clone()
            };
            cells.push((mount, if sized { 2 } else { 1 }));
            Row::new(
                cells
                    .into_iter()
                    .map(|(t, c)| {
                        if i == app.cursor && c == app.col {
                            Cell::from(format!("{t}█")).style(focus())
                        } else {
                            Cell::from(t)
                        }
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    let (widths, head): (Vec<Constraint>, Vec<&str>) = if sized {
        (
            vec![
                Constraint::Length(20),
                Constraint::Length(12),
                Constraint::Min(20),
            ],
            vec!["NAME", "SIZE", "MOUNT"],
        )
    } else {
        (
            vec![Constraint::Length(20), Constraint::Min(20)],
            vec!["NAME", "MOUNT"],
        )
    };
    let mut t = Table::new(rows, widths).header(Row::new(head).style(heading()));
    if app.vols.is_empty() {
        t = t.footer(Row::new(vec!["(none)", "Ctrl+N adds one"]).style(dim()));
    }
    f.render_widget(t, table);
}

fn schedules(f: &mut Frame, app: &App, area: Rect) {
    // Adding to an array: what it already runs, so the list isn't a puzzle.
    let have: Vec<String> = app
        .existing
        .as_ref()
        .and_then(|e| app.home.arrays.iter().find(|a| a.name == e.name))
        .map(|a| {
            a.scheds
                .iter()
                .map(|s| {
                    let t = if s.target.is_empty() || s.target == a.name {
                        String::new()
                    } else {
                        format!(" {}", s.target)
                    };
                    format!("{}{t} ({})", s.task, s.when)
                })
                .collect()
        })
        .unwrap_or_default();
    let h = if have.is_empty() { 2 } else { 4 };
    let [intro, table] = Split::vertical([Constraint::Length(h), Constraint::Min(3)]).areas(area);
    let mut text = vec![Line::raw(
        "Timers bp sets up (bp schedule add). WHEN is a systemd calendar: daily, weekly, monthly, Sun 03:00. KEEP: 24h 7d 4w 6m.",
    )];
    if !have.is_empty() {
        text.push(Line::styled(
            format!("Already running: {}", have.join(", ")),
            dim(),
        ));
    }
    f.render_widget(Paragraph::new(text).wrap(Wrap { trim: true }), intro);
    let rows: Vec<Row> = app
        .scheds
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let tick = if s.on { "[x]" } else { "[ ]" };
            let dash = |v: &str| {
                if v.is_empty() {
                    "-".to_string()
                } else {
                    v.to_string()
                }
            };
            let mut text = vec![
                tick.to_string(),
                s.task.to_string(),
                dash(&s.target),
                s.when.clone(),
                if s.task == "snapshot" {
                    s.keep.clone()
                } else {
                    "-".into()
                },
            ];
            if i == app.cursor && app.col >= 2 {
                text[app.col].push('█');
            }
            let mut c: Vec<Cell> = text.into_iter().map(Cell::from).collect();
            if i == app.cursor {
                let col = app.col;
                let cell = std::mem::replace(&mut c[col], Cell::from(""));
                c[col] = cell.style(focus());
            }
            c.push(Cell::from(s.id.clone()));
            c.push(Cell::from(s.about.clone()));
            let r = Row::new(c);
            if s.on { r } else { r.style(dim()) }
        })
        .collect();
    let t = Table::new(
        rows,
        [
            Constraint::Length(3),
            Constraint::Length(14),
            Constraint::Length(14),
            Constraint::Length(12),
            Constraint::Length(8),
            Constraint::Length(14),
            Constraint::Min(5),
        ],
    )
    .header(Row::new(vec!["", "TASK", "TARGET", "WHEN", "KEEP", "ID", "WHAT"]).style(bold()));
    f.render_widget(t, table);
}

fn review(f: &mut Frame, app: &App, area: Rect) {
    let [intro, body] = Split::vertical([Constraint::Length(2), Constraint::Min(3)]).areas(area);
    let n = app.commands().len();
    let intro_text = if app.ran > 0 {
        format!(
            "{n} commands; {} already ran, running again goes on from command {}.",
            app.ran,
            app.ran + 1
        )
    } else {
        format!(
            "These {n} bp commands make it, one after another. bp checks them all first and asks once."
        )
    };
    f.render_widget(Paragraph::new(intro_text).wrap(Wrap { trim: true }), intro);
    let text = super::super::script::render_blocks(&app.blocks());
    let lines: Vec<Line> = text
        .trim_start_matches('\n')
        .lines()
        .map(|l| {
            if l.starts_with('#') {
                Line::styled(l.to_string(), bold())
            } else {
                Line::from(l.to_string())
            }
        })
        .collect();
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((app.scroll, 0)),
        body,
    );
}
