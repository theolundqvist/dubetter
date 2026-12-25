use std::io;

#[cfg(target_arch = "wasm32")]
use crate::localtime as timestamp;
#[cfg(not(target_arch = "wasm32"))]
use crossterm::terminal;

use super::COUNTDOWN;
use super::chart::{Geometry, Renderer};
use super::motion::{Phase, ease};
use super::paint::{
    BG, COLORS, Canvas, Color, FAINT, GOLD, INK, LINE, MINT, Rect, SUB, split_at_width, tail, width,
};
use super::{App, Hit, KeyCode, Mode, Popup, SAMPLE, bytes};
use crate::model::Entry;

const RED: Color = Color(255, 112, 121);
pub(super) const MAX_HEIGHT: usize = 220;

#[derive(Clone, Copy, Default)]
pub(super) struct Metrics {
    pub w: usize,
    pub h: usize,
    aspect: f32,
    cell: f32,
}

impl Metrics {
    pub fn visible(self) -> bool {
        self.w >= 22 && self.h >= 8
    }

    pub fn wide(self) -> bool {
        self.w >= 72 && self.h >= 17
    }

    #[cfg(target_arch = "wasm32")]
    pub fn browser(cols: usize, rows: usize, aspect: f32, cell: f32) -> Self {
        Self {
            w: cols.min(512),
            h: rows.min(MAX_HEIGHT),
            aspect: aspect.clamp(1.0, 3.2),
            cell: cell.clamp(4.0, 36.0),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn read() -> io::Result<Self> {
        let (cols, rows) = terminal::size()?;
        let (cell, aspect) = match terminal::window_size() {
            Ok(s) if s.columns > 0 && s.rows > 0 && s.height > 0 && s.width > 0 => {
                let w = s.width as f32 / s.columns as f32;
                let h = s.height as f32 / s.rows as f32;
                (w.clamp(6.0, 20.0), (h / w).clamp(1.0, 3.2))
            }
            _ => (10.0, 2.0),
        };
        Ok(Self {
            w: usize::from(cols).min(512),
            h: usize::from(rows).min(MAX_HEIGHT),
            aspect,
            cell,
        })
    }
}

#[derive(Default)]
pub(super) struct Zones {
    regions: Vec<(Rect, Hit)>,
    plot: Option<Geometry>,
    track: Option<Rect>,
}

impl Zones {
    pub fn reset(&mut self) {
        self.regions.clear();
        self.plot = None;
        self.track = None;
    }

    pub(super) fn day(&self, x: usize) -> Option<u32> {
        let track = self.track?;
        let span = track.w - 2;
        let col = x.saturating_sub(track.x).min(span);
        Some(((col * 365 + span / 2) / span).max(1) as u32)
    }

    fn add(&mut self, x: usize, y: usize, w: usize, action: Hit) {
        self.regions.push((Rect { x, y, w, h: 1 }, action));
    }

    fn key(&mut self, x: usize, y: usize, w: usize, key: char) {
        self.add(x, y, w, Hit::Key(KeyCode::Char(key)));
    }

    pub fn pick(&self, x: usize, y: usize, app: &App) -> Option<Hit> {
        let hit = self
            .regions
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(x, y))
            .map(|(_, hit)| *hit)
            .or_else(|| {
                self.track.filter(|r| r.contains(x, y))?;
                self.day(x).map(Hit::Day)
            })
            .or_else(|| self.plot?.hit(app.plot_chart(), x, y))?;
        match (hit, &app.release) {
            (Hit::Arc(slot), Some(old)) => old.live_slot(slot, &app.chart).map(Hit::Arc),
            (Hit::Up, _) if !app.can_ascend() => None,
            _ => Some(hit),
        }
    }
}

pub(super) struct Layout {
    screen: Metrics,
    pad: usize,
    top: usize,
    bottom: usize,
    footer: usize,
    chart: Option<Rect>,
    list: Option<Rect>,
    timeline: Option<Rect>,
    first: usize,
    rows: usize,
    detail: Option<usize>,
    spacious: bool,
}

impl Layout {
    pub fn new(app: &App, screen: Metrics) -> Self {
        let Metrics { w, h, .. } = screen;
        let spacious = h >= 32;
        let pad = if w >= 100 { 3 } else { 1 };
        let top = match h {
            0..=13 => 1,
            14..=24 => 2,
            25..=31 => 3,
            _ => 4,
        };
        let footer = h.saturating_sub(1 + usize::from(spacious));
        let bottom = footer.saturating_sub(match h {
            0..=13 => 1,
            14..=25 => 2,
            _ => 3,
        });
        let span = w.saturating_sub(2 * pad);
        let body = Rect {
            x: pad,
            y: top,
            w: span,
            h: (bottom + 1).saturating_sub(top),
        };
        let chart_ok =
            !app.review && (app.popup.is_none() || app.reviewing_delete()) && w >= 28 && h >= 13;
        let (chart, list) = if chart_ok && app.mode == Mode::Chart && app.timeline.is_none() {
            (Some(body), None)
        } else if chart_ok && app.mode != Mode::List && app.wide {
            let mid = (w * 57 / 100).min(w - pad - 33);
            let gap = if w >= 100 { 3 } else { 2 };
            let left = Rect {
                w: mid - pad - gap + 1,
                ..body
            };
            let right = Rect {
                x: mid + gap,
                w: w - pad - mid - gap,
                ..body
            };
            (Some(left), Some(right))
        } else {
            (None, Some(body))
        };
        let timeline = app.timeline.as_ref().map(|_| {
            let y = top + usize::from(chart.is_none() && h >= 11);
            Rect {
                y,
                h: (6 + usize::from(h >= 25)).min(bottom.saturating_sub(y + 1)),
                ..list.unwrap()
            }
        });
        let detail = (!app.review && (chart.is_some() || h >= 19)).then_some(
            top + if chart.is_none() {
                1 + usize::from(spacious)
            } else {
                0
            },
        );
        let first = if let Some(panel) = timeline {
            panel.y + panel.h
        } else if app.review {
            top + if spacious {
                6
            } else if h >= 15 {
                4
            } else {
                2
            }
        } else if let Some(y) = detail {
            y + if spacious {
                10
            } else if h >= 25 {
                7
            } else {
                6
            }
        } else {
            top + 2 + usize::from(h >= 15)
        };
        let rows = bottom.saturating_sub(first + usize::from(h >= 22)).max(1);
        Self {
            screen,
            pad,
            top,
            bottom,
            footer,
            chart,
            list,
            timeline,
            first,
            rows,
            detail,
            spacious,
        }
    }

    pub fn page(&self) -> usize {
        self.rows
    }

    pub fn draw(
        &self,
        app: &mut App,
        c: &mut Canvas,
        zones: &mut Zones,
        renderer: &mut Renderer,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        if !self.screen.visible() {
            renderer.clear(out)?;
            c.center(0, c.h / 2, c.w, "Resize · Ctrl-C quits", MINT, true);
            return Ok(());
        }
        self.header(app, c, zones);
        if self.chart.is_none() || !app.plot_chart().has_plot() {
            renderer.clear(out)?;
        }
        let deleting = matches!(app.popup, Some(Popup::Delete { .. }));
        if app.popup.is_some() && !app.reviewing_delete() {
            self.popup(app, c, zones);
        } else {
            if !app.review && (self.chart.is_some() || self.timeline.is_none_or(|t| t.y > self.top))
            {
                self.crumbs(app, c, zones);
            }
            if let Some(area) = self.chart {
                self.plot(app, c, zones, area, renderer, out)?;
            }
            if let Some(area) = self.list {
                if self.chart.is_some() {
                    let x = area.x - if c.w >= 100 { 3 } else { 2 };
                    for y in self.top..=self.bottom {
                        c.put(x, y, '│', LINE);
                    }
                }
                let crown = deleting && self.detail.is_some() && self.first >= self.top + 6;
                if self.timeline.is_none() {
                    if !crown && let Some(y) = self.detail {
                        self.stats(app, c, zones, area, y);
                    }
                    self.list_head(app, c, zones, area);
                }
                if !app.preview_pending() {
                    self.items(app, c, zones, area);
                }
                if deleting {
                    zones.reset();
                    self.confirmation(app, c, zones, area, crown);
                } else {
                    self.collector(app, c, zones, area);
                }
            }
            if let Some(panel) = self.timeline {
                zones.reset();
                self.timeline_panel(app, c, zones, panel);
            }
        }
        if app.reviewing_delete() {
            zones.plot = None;
            if c.h >= 14 {
                c.line(self.pad, self.footer - 1, c.w - self.pad * 2);
            }
        } else {
            self.actions(app, c, zones);
        }
        Ok(())
    }

    fn header(&self, app: &App, c: &mut Canvas, zones: &mut Zones) {
        let title = "◎ dubetter";
        let title_width = width(title);
        let v = &app.view;
        let y = usize::from(self.spacious);
        let x = self.pad;
        let end = c.w - x;
        if c.h >= 14 {
            c.line(x, y + 1, end - x);
        }
        if let Some(receipt) = app.visible_outcome() {
            let color = if receipt.success { MINT } else { GOLD };
            let details = if end - x < 36 { "e More" } else { "e Details" };
            let at = c.right(end, y, end - x, details, color);
            let mut left = x;
            if at - x >= width(&receipt.message) + title_width + 5 {
                left = c.title(x, y, title_width, title, MINT) + 3;
            }
            if receipt.success && at - left >= width(&receipt.message) + 3 {
                c.put(left, y, '✓', MINT);
                left += 2;
            }
            c.title(left, y, at - left - 1, &receipt.message, color);
            zones.key(left, y, end - left, 'e');
            return;
        }
        if let Some((notice, _)) = &app.notice
            && width(notice) + title_width + 2 > end - x
        {
            c.title(x, y, end - x, notice, MINT);
            return;
        }
        let start = c.title(x, y, title_width, title, MINT) + if c.w >= 104 { 5 } else { 2 };
        let room = end - start;
        if let Some((notice, _)) = &app.notice {
            c.right(end, y, room, notice, MINT);
            return;
        }
        let errors = v.current.errors;
        let free = bytes(v.available);
        let cap = bytes(v.capacity);
        let label = if v.scanning {
            let spin = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
            let glyph = spin[(v.elapsed_ms / 150) as usize % spin.len()];
            format!("{glyph} Scanning  {} items", number(v.scanned))
        } else {
            let stamp = timestamp(v.started_at);
            let status = match app.state {
                super::State::Refreshing => "Refreshing",
                super::State::Updated => "R: load update",
                _ => "Indexed",
            };
            let mut label = format!("{status}  {stamp}");
            if errors > 0 {
                label.push_str(&format!("  ·  {} skipped", number(errors)));
            } else if room >= 53 && v.capacity > 0 {
                label.push_str(&format!("  ·  {free} free"));
                if room >= 84 {
                    label.push_str(&format!(" / {cap}"));
                }
            }
            label
        };
        let color = if v.scanning {
            MINT
        } else if errors != 0 {
            GOLD
        } else {
            INK
        };
        let right = c.right(end, y, room, &label, color);
        let used = v.capacity.saturating_sub(v.available);
        let mut pos = start;
        if right >= pos + 46 && v.capacity > 0 {
            let disk = if SAMPLE { "Sample disk" } else { "Local disk" };
            pos = c.text(pos, y, disk.len(), disk, INK) + 3;
        }
        let size = if v.capacity != 0 {
            format!("{} used", bytes(used))
        } else if app.preview_pending() {
            return;
        } else {
            bytes(app.chart_bytes())
        };
        if right >= pos + width(&size) + 2 {
            pos = c.text(pos, y, right - pos, &size, SUB) + 3;
        }
        if right <= pos + 9 || v.capacity == 0 {
            return;
        }
        let len = right - pos - 3;
        let used_cols = (fraction(used, v.capacity) * len as f64).round() as usize;
        let mut child = 0;
        let mut accounted = v.chart.first().map_or(0, |e| e.bytes);
        for col in 0..len {
            let at = ((col as f64 + 0.5) * v.capacity as f64 / len as f64) as u64;
            while child < v.chart.len() && accounted < at {
                child += 1;
                accounted = accounted.saturating_add(v.chart.get(child).map_or(0, |e| e.bytes));
            }
            let color = if col >= used_cols {
                LINE
            } else if child < v.chart.len() {
                COLORS[child % COLORS.len()]
            } else {
                MINT.mix(SUB, 0.54)
            };
            c.shade(pos + col, y, 1, color);
        }
    }

    fn crumbs(&self, app: &App, c: &mut Canvas, zones: &mut Zones) {
        let area = self.chart.or(self.list).unwrap();
        let y = self.top;
        let mut x = area.x;
        let mut end = area.x + area.w;
        if self.timeline.is_none()
            && let Some(days) = app.here.query.older_than
        {
            let mut label = format!("Older than {days}d");
            if width(&label) + 4 > area.w {
                label = format!(">{days}d");
            }
            let at = c.right(end, y, area.w - 4, &label, MINT);
            zones.key(at, y, end - at, 'f');
            end = at - 2;
        }
        if self.chart.is_none() && !app.preview_pending() && end >= x + 20 {
            let size = bytes(app.chart_bytes());
            end = c.right(end, y, (end - x) / 2, &size, MINT) - 1;
        } else if self.chart.is_some() && end >= x + 31 {
            let n = app.here.query.depth;
            let label = if n == 1 {
                "1 ring".to_owned()
            } else {
                format!("{n} rings")
            };
            let at = c.right(end, y, 8, &label, SUB);
            zones.key(at, y, end - at, if n == 6 { '-' } else { '+' });
            end = at - 2;
        }
        if end - x >= 23 {
            for (key, icon, enabled) in [
                ('[', '‹', !app.back.is_empty()),
                (']', '›', !app.future.is_empty()),
            ] {
                c.put(x, y, icon, if enabled { MINT } else { FAINT });
                if enabled {
                    zones.key(x, y, 2, key);
                }
                x += 2;
            }
            x += 1;
        }
        let v = &app.view;
        if app.can_ascend() && end >= x + 7 {
            c.put(x, y, '↑', MINT);
            zones.add(x, y, 2, Hit::Up);
            x += 3;
        }
        let mut start = v.ancestors.len();
        let mut space = (end - x).saturating_sub(width(&v.current.name));
        while start > 0 {
            let want = width(&v.ancestors[start - 1].name) + 3;
            if want > space {
                break;
            }
            space -= want;
            start -= 1;
        }
        if start > 0 && space >= 4 {
            c.text(x, y, 4, "… › ", FAINT);
            zones.add(x, y, 2, Hit::Go(0));
            x += 4;
        }
        for node in &v.ancestors[start..] {
            let next = c.text(x, y, end - x, &node.name, SUB);
            zones.add(x, y, next - x, Hit::Go(node.id));
            x = c.text(next, y, 3, " › ", FAINT);
        }
        c.title(x, y, end - x, &v.current.name, INK);
        zones.key(x, y, end - x, 'I');
    }

    fn plot(
        &self,
        app: &App,
        c: &mut Canvas,
        zones: &mut Zones,
        area: Rect,
        renderer: &mut Renderer,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        let inset = 1 + usize::from(self.spacious && app.pixels);
        let compact = !app.pixels && self.list.is_some();
        let rect = Rect {
            y: area.y + inset,
            h: area.h - inset * 2 + usize::from(compact),
            ..area
        };
        let scale = if app.pixels {
            let limit = if app.chart.zooming() && !cfg!(target_arch = "wasm32") {
                392.0
            } else {
                900.0
            };
            self.screen
                .cell
                .min(limit / (rect.w as f32).min(rect.h as f32 * self.screen.aspect))
        } else {
            0.0
        };
        let chart = app.plot_chart();
        let g = Geometry::new(rect, self.screen.aspect, scale, chart.visible_depth());
        let current = &app.view.current;
        let entry = app.selected().unwrap_or(current);
        let active = if app.release.is_some() {
            chart.find(entry.id)
        } else {
            app.visible_arc()
        };
        let color = active.map_or(MINT, |s| chart.get(s).color);
        let middle = g.rect.y + g.rect.h / 2;
        let up = if app.can_ascend() { "↑ Up" } else { "Home" };
        let up_color = if app.hover == Some(Hit::Up) {
            MINT
        } else {
            SUB
        };
        zones.plot = Some(g);
        if chart.has_plot() {
            renderer.draw(c, out, chart, g, active)?;
            let side = ((g.hole - 0.4) * 2.0) as usize;
            let label = |c: &mut Canvas, y, n, s: &str, color, bold| {
                c.center(g.rect.x + (g.rect.w - n) / 2, y, n, s, color, bold);
            };
            let motion = &app.motion;
            let (top, size, low, tint) = match motion.phase {
                _ if app.preview_pending() => ("", "Updating…".to_owned(), "", SUB),
                Phase::Drain => ("Deleting", motion.seconds(), "Esc cancel", RED),
                Phase::Review => ("Selected", bytes(motion.amount), "", RED),
                Phase::Cancel if motion.active() => ("Kept", bytes(motion.amount), "", MINT),
                _ if app.view.matched_bytes.is_some() => {
                    ("Found", bytes(app.chart_bytes()), up, INK)
                }
                _ => (current.name.as_str(), bytes(current.bytes), up, INK),
            };
            label(c, middle, side, &size, tint, true);
            let offset = if g.rect.h.is_multiple_of(2) { 2.0 } else { 1.5 };
            let inner = (g.hole - 0.25).powi(2) - (self.screen.aspect * offset).powi(2);
            if inner > 5.0 {
                let n = (inner.sqrt() * 2.0) as usize;
                if width(top) <= n || tint == INK {
                    label(c, middle - 1, n, top, SUB, false);
                }
                if width(low) <= n {
                    label(c, middle + 1, n, low, up_color, false);
                }
            }
        } else {
            let desc = if app.preview_pending() {
                "Updating…"
            } else if app.view.scanning {
                "Scanning…"
            } else if app.view.matched_bytes.is_some() && app.view.total == 0 {
                "No matches in this folder"
            } else if current.errors > 0 {
                "No readable items"
            } else if app.view.total == 0 && app.here.query.search.is_empty() {
                "Empty folder"
            } else {
                "No allocated items"
            };
            c.center(area.x, middle - 1, area.w, &current.name, INK, true);
            c.center(area.x, middle, area.w, desc, SUB, false);
            c.center(area.x, middle + 1, area.w, up, up_color, false);
            zones.add(area.x, middle + 1, area.w, Hit::Up);
        }
        if compact || app.preview_pending() {
            return Ok(());
        }
        if self.list.is_none()
            && (!app.marks.is_empty()
                || app.deleting
                || matches!(app.motion.phase, Phase::Done | Phase::Pick | Phase::Undo))
        {
            self.collector(app, c, zones, area);
            return Ok(());
        }
        let mut path = trail(current, entry);
        if self.list.is_none() {
            if let Some(total) = app.view.matched_bytes
                && entry.id == current.id
            {
                path.push_str(&format!("   {} matched", bytes(total)));
            } else {
                path.push_str(&format!(
                    "   {}   {}",
                    bytes(entry.bytes),
                    percent(entry.bytes, app.chart_bytes())
                ));
            }
        }
        c.center(
            area.x,
            self.bottom,
            area.w,
            &tail(&path, area.w),
            color,
            true,
        );
        let key = if entry.id == current.id { 'I' } else { 'i' };
        zones.key(area.x, self.bottom, area.w, key);
        Ok(())
    }

    fn stats(&self, app: &App, c: &mut Canvas, zones: &mut Zones, area: Rect, y: usize) {
        let current = &app.view.current;
        let entry = app.selected().unwrap_or(current);
        let slot = app.visible_arc();
        let parent = slot.map(|s| app.chart.parent(&app.view, s));
        let color = slot.map_or(MINT, |s| app.chart.get(s).color);
        let step = if self.spacious { 2 } else { 1 };
        let x = area.x;
        let end = x + area.w;
        let path = trail(current, entry);
        c.text(x, y, area.w, &tail(&path, area.w), color);
        let key = if entry.id == current.id { 'I' } else { 'i' };
        zones.key(x, y, area.w, key);
        if let Some(total) = app.view.matched_bytes
            && entry.id == current.id
        {
            let size = format!("{} matched", bytes(total));
            c.title(x, y + step, area.w, &size, INK);
            let folder = format!("{} in folder", bytes(current.bytes));
            c.text(x, y + step * 2, area.w, &folder, SUB);
            c.line(x, y + step * 2 + 2, area.w);
            return;
        }
        let size = bytes(entry.bytes);
        let next = c.title(x, y + step, area.w, &size, INK);
        let share = if entry.id == current.id {
            "allocated".to_owned()
        } else if let Some(total) = app.view.matched_bytes {
            format!("{} of matches", percent(entry.bytes, total))
        } else {
            format!(
                "{} of {}",
                percent(entry.bytes, current.bytes),
                current.name
            )
        };
        c.right(end, y + step, end.saturating_sub(next + 2), &share, SUB);
        let mut desc = if entry.dir {
            format!(
                "{}  ·  {}",
                count(entry.dirs, "folder"),
                count(entry.files, "file")
            )
        } else {
            "File".to_owned()
        };
        if entry.errors != 0 {
            desc = format!("{} skipped  ·  {desc}", number(entry.errors));
        } else if let Some(parent) = parent.filter(|p| p.id != current.id) {
            let share = format!("{} of {}", percent(entry.bytes, parent.bytes), parent.name);
            let first = if entry.dir {
                count(entry.files, "file")
            } else {
                "File".to_string()
            };
            desc = format!("{first}  ·  {share}");
        }
        c.text(
            x,
            y + step * 2,
            area.w,
            &desc,
            if entry.errors > 0 { GOLD } else { SUB },
        );
        let edited = timestamp(entry.modified);
        let row = y + step * 2 + 1;
        if area.w >= 30 {
            c.text(x, row, 11, "Last edited", SUB);
            c.right(end, row, area.w - 12, &edited, INK);
        } else {
            c.text(x, row, area.w, &edited, INK);
        }
        c.line(x, row + 1, area.w);
    }

    fn timeline_panel(&self, app: &App, c: &mut Canvas, zones: &mut Zones, area: Rect) {
        let Rect { x, y, w, h } = area;
        let end = x + w;
        let q = &app.here.query;
        let timeline = app.timeline.as_ref().unwrap();
        let days = timeline.days;
        let unit = if days == 1 { "day" } else { "days" };
        let mut label = format!(" {days} {unit} ");
        if label.len() + 11 > w {
            label = format!(" {days}d ");
        }
        let title = if label.len() + 11 <= w {
            "Older than "
        } else {
            "Older "
        };
        let field = c.title(x, y, w, title, INK);
        c.shade(field, y, label.len(), BG.mix(MINT, 0.12));
        let next = c.title(field, y, label.len(), &label, MINT);
        if timeline.typing() {
            c.put(next - 1, y, '▏', MINT);
        }
        zones.add(field, y, next - field, Hit::Key(KeyCode::Insert));
        if end >= next + 12 {
            let cutoff = match app.scan.as_of().saturating_sub(u64::from(days) * 86_400) {
                0 => "1970-01-01".to_owned(),
                seconds => modified(seconds),
            };
            let prefix = if end >= next + 18 { "Before " } else { "<" };
            c.right(end, y, end - next - 1, &format!("{prefix}{cutoff}"), SUB);
        }

        let axis = y + 2 + usize::from(h == 7);
        let track = Rect {
            x,
            y: y + 1,
            w,
            h: axis - y + usize::from(h >= 5),
        };
        zones.track = Some(track);
        self.histogram(app, c, zones, track, axis);
        let mut row = axis + 1;
        if h >= 5 {
            c.text(x, row, 5, "Today", FAINT);
            zones.add(x, row, 5, Hit::Day(1));
            for (step, text) in [(1, "90d"), (2, "180d"), (3, "270d")] {
                if w < 30 && step != 2 {
                    continue;
                }
                let at = x + (w - 1) * step / 4 - 1;
                let day = step as u32 * 90;
                let color = if day == days { MINT } else { FAINT };
                c.text(at, row, text.len(), text, color);
                zones.add(at, row, text.len(), Hit::Day(day));
            }
            c.right(end, row, 4, "1yr+", if days >= 365 { MINT } else { FAINT });
            zones.add(end - 4, row, 4, Hit::Day(365));
            row += 1;
        }

        let summary = if let Some(checked) = timeline.pending {
            let activity = timeline.activity();
            if checked == 0 {
                format!("{activity}…")
            } else {
                let n = number(u64::from(checked));
                let progress = format!("{activity}…  {n} checked");
                if width(&progress) <= w {
                    progress
                } else {
                    format!("{n} checked")
                }
            }
        } else {
            let count = app.view.total as u64;
            let unit = if count == 1 { "match" } else { "matches" };
            let size = bytes(app.chart_bytes());
            let summary = format!("{} {unit} · {size}", number(count));
            if width(&summary) <= w {
                summary
            } else {
                format!("{} · {size}", number(count))
            }
        };
        let next = c.title(x, row, w, &summary, MINT);
        let (field, arrow) = order(&q.sort);
        let mut stop = end;
        if end >= next + field.len() + 4 {
            stop = c.right(end - 2, row, 8, field, SUB);
            c.put(end - 1, row, arrow, SUB);
        }
        if !q.search.is_empty() && stop > next + 5 {
            c.text(
                next + 2,
                row,
                stop - next - 3,
                &format!("/ {}", q.search),
                SUB,
            );
        }
        if h >= 6 {
            c.line(x, row + 1, w);
        }
    }

    fn histogram(&self, app: &App, c: &mut Canvas, zones: &mut Zones, track: Rect, axis: usize) {
        let bins = &app.view.timeline;
        let days = app.timeline.as_ref().unwrap().days;
        let span = track.w - 2;
        let groups = span.min(52);
        let cutoff = days.min(365) as usize;
        let position = |width: usize| {
            if cutoff == 365 {
                width
            } else {
                ((cutoff * width + 182) / 365).clamp(1, width - 1)
            }
        };
        let split = position(groups);
        let marker = position(span);
        let mut bars = [0u64; 53];
        if !bins.is_empty() {
            let mut start = 0;
            for (i, bar) in bars[..groups].iter_mut().enumerate() {
                let end = if i + 1 == split {
                    cutoff
                } else {
                    (i + 1) * 365 / groups
                };
                *bar = bins[start..end].iter().sum();
                start = end;
            }
            bars[groups] = bins[365];
        }
        let peak = *bars[..=groups].iter().max().unwrap();
        let tall = axis == track.y + 2;
        let blocks = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        let muted = Color(66, 75, 97);
        for col in 0..track.w {
            let x = track.x + col;
            if col == marker {
                for y in track.y..axis {
                    c.put(x, y, '┃', INK);
                }
                c.put(x, axis, '┻', INK);
                zones
                    .regions
                    .push((Rect { x, w: 1, ..track }, Hit::Day(days)));
                continue;
            }
            let index = if col < marker {
                col * split / marker
            } else if col == track.w - 1 {
                groups
            } else {
                split + (col - marker - 1) * (groups - split) / (span - marker)
            };
            let value = bars[index];
            let height = fraction(value, peak).sqrt() * if tall { 15.0 } else { 8.0 };
            let level = (height.round() as usize).max(usize::from(value > 0));
            let (mut color, mut line) = if col < marker {
                (muted, LINE)
            } else {
                let t = (col - marker) as f32 / track.w as f32;
                (MINT.mix(COLORS[1], t), MINT)
            };
            if days > 365 && index == groups {
                let share = if app.preview_pending() {
                    0.0
                } else {
                    fraction(app.chart_bytes(), value) as f32
                };
                color = muted.mix(color, share);
                line = LINE.mix(line, share);
            }
            if tall {
                c.put(x, axis - 2, blocks[level.saturating_sub(8)], color);
            }
            c.put(x, axis - 1, blocks[level.min(8)], color);
            c.put(x, axis, '━', line);
        }
    }

    fn list_head(&self, app: &App, c: &mut Canvas, zones: &mut Zones, area: Rect) {
        let x = area.x;
        let end = x + area.w;
        if app.review {
            let heading = format!("Collector  ·  {}", count(app.marks.len() as u64, "path"));
            c.title(x, self.top, area.w, &heading, INK);
            if app.reviewing_delete() {
                return;
            }
            let y = self.top + if self.spacious { 2 } else { 1 };
            if app.anchor.is_some() {
                c.text(x, y, area.w, "Files stay on disk.", SUB);
                return;
            }
            let color = if app.marks.is_empty() { FAINT } else { MINT };
            let next = c.title(x, y, 12, "X Clear list", color);
            if !app.marks.is_empty() {
                zones.key(x, y, next - x, 'X');
            }
            let note = if area.w >= 63 {
                "Files stay on disk. Clearing frees no space."
            } else if area.w >= 33 {
                "Files stay on disk."
            } else {
                "Files stay"
            };
            if area.w >= 24 {
                c.text(next + 2, y, end - next - 2, note, SUB);
            } else if self.first > y + 2 {
                c.text(x, y + 1, area.w, "Files stay on disk.", SUB);
            }
            if self.first > y + 1 {
                c.line(x, self.first - 1, area.w);
            }
            return;
        }
        let q = &app.here.query;
        let y = self.first
            - if self.spacious || (c.h >= 25 && self.detail.is_some()) {
                2
            } else {
                1
            };
        if let Some(pos) = app.editing {
            let start = c.title(x, y, 2, "/ ", MINT);
            let right = c.right(
                end,
                y,
                8,
                &format!("{} ×", number(app.view.total as u64)),
                SUB,
            );
            zones.add(right, y, end - right, Hit::Key(KeyCode::Esc));
            let before = tail(&q.search[..pos], right.saturating_sub(start + 2));
            let caret = c.text(start, y, width(&before), &before, INK);
            c.put(caret, y, '▏', MINT);
            c.text(
                caret + 1,
                y,
                right.saturating_sub(caret + 2),
                &q.search[pos..],
                INK,
            );
            return;
        }
        let (field, arrow) = order(&q.sort);
        let at = c.right(end - 2, y, 8, field, SUB);
        c.put(end - 1, y, arrow, MINT);
        zones.key(at, y, end - at - 2, 's');
        zones.key(end - 2, y, 2, 'r');
        let filtered = q.older_than.is_some() || !q.search.is_empty();
        let label = if !filtered {
            format!("Contents of {}", app.view.current.name)
        } else {
            let n = app.view.total as u64;
            let unit = if n == 1 { "match" } else { "matches" };
            if q.search.is_empty() {
                format!("{} {unit} · {}", number(n), bytes(app.chart_bytes()))
            } else {
                format!("{} {unit}  /  {}", number(n), q.search)
            }
        };
        let space = at - x - 1;
        c.title(x, y, space, &label, if filtered { MINT } else { INK });
        zones.key(x, y, space, '/');
    }

    fn items(&self, app: &App, c: &mut Canvas, zones: &mut Zones, area: Rect) {
        let n = app.count();
        if n == 0 {
            let msg = if app.review {
                if area.w >= 46 {
                    "Esc to browse · Backspace to collect an item"
                } else {
                    "Empty · Esc to browse"
                }
            } else if self.timeline.is_some()
                || app.here.query.older_than.is_some()
                || !app.here.query.search.is_empty()
            {
                "No matches in this folder"
            } else if app.view.scanning {
                "Scanning…"
            } else if app.view.current.errors > 0 {
                "No readable entries"
            } else {
                "This folder is empty"
            };
            c.text(area.x, self.first, area.w, msg, SUB);
            return;
        }
        let scroll = n > self.rows;
        let step = if self.rows >= n.saturating_mul(2) - 1 && c.h >= 23 {
            2
        } else {
            1
        };
        let cur = app.cursor();
        let selection = app.selection();
        let wave = app.motion.wave();
        let selected = app.selected().map(|e| e.id);
        let family = app.arc.map(|slot| app.chart.get(slot).family);
        let largest = if app.review {
            app.marks.iter().map(|e| e.bytes).max().unwrap_or(0)
        } else {
            app.view
                .chart
                .first()
                .map_or(app.chart_bytes(), |e| e.bytes)
        };
        let total = if app.review {
            collected(app)
        } else {
            app.chart_bytes()
        };
        let end = area.x + area.w - usize::from(scroll);
        let full_path = app.review
            || self.timeline.is_some()
            || app.here.query.older_than.is_some()
            || !app.here.query.search.is_empty();
        let sort = app.here.query.sort.trim_start_matches('-');
        for i in cur.top..(cur.top + self.rows).min(n) {
            let Some(entry) = app.row(i) else { continue };
            let y = self.first + (i - cur.top) * step;
            let x = area.x;
            let marked = app.review || app.marks.iter().any(|e| e.id == entry.id);
            let deleting = marked
                && matches!(&app.popup, Some(Popup::Delete { plan, .. })
                    if !plan.review.kept.contains_key(&entry.id));
            let color = if deleting {
                RED
            } else if app.review {
                COLORS[i % COLORS.len()]
            } else {
                app.chart
                    .find(entry.id)
                    .map_or(FAINT, |s| app.chart.get(s).color)
            };
            let focused = selected == Some(entry.id) || family == Some(entry.id);
            let ranged = selection.as_ref().is_some_and(|range| range.contains(&i));
            let bg = if ranged {
                BG.mix(MINT, if focused { 0.38 } else { 0.19 })
            } else if focused || deleting {
                BG.mix(color, 0.13)
            } else {
                BG
            };
            if bg != BG {
                c.shade(x - 1, y, end - x + 2, bg);
            }
            if ranged && focused {
                c.put(x - 1, y, '▌', MINT);
            }
            if matches!(wave.phase, Phase::Pick | Phase::Undo) && app.pulse_ids.contains(&entry.id)
            {
                let t = if wave.phase == Phase::Pick {
                    wave.t
                } else {
                    1.0 - wave.t
                };
                let head = t * 1.75 - 0.30 - 0.15 * (i - cur.top) as f32 / self.rows as f32;
                for col in x - 1..=end {
                    let at = (col + 1 - x) as f32 / (end + 1 - x) as f32;
                    let light = ease(1.0 - (at - head).abs() / 0.30);
                    c.shade(col, y, 1, bg.mix(MINT, 0.28 * light));
                }
            }
            c.put(
                x,
                y,
                if marked { '✓' } else { '■' },
                if marked && !deleting { MINT } else { color },
            );
            zones.add(x - 1, y, end - x + 2, Hit::Row(i));
            zones.add(x - 1, y, 3, Hit::Mark(i));
            let span = end - x;
            let mut stop = end;
            if span >= 39 {
                c.right(stop, y, 6, &percent(entry.bytes, total), SUB);
                stop -= 7;
            }
            c.right(stop, y, 9, &bytes(entry.bytes), INK);
            stop -= 10;
            if !app.review && sort == "modified" && span >= 32 {
                c.right(stop, y, 10, &modified(entry.modified), SUB);
                stop -= 12;
            } else if !app.review && sort == "files" && span >= 31 {
                let value = if entry.dir {
                    number(entry.files)
                } else {
                    "—".to_owned()
                };
                c.right(stop, y, 9, &value, SUB);
                stop -= 10;
            } else if span >= 28 {
                let len = (span / 5).min(17);
                let amount = fraction(entry.bytes, largest) * len as f64;
                for j in 0..len {
                    let fill = (amount - j as f64).clamp(0.0, 1.0);
                    let hue = if j == 0 && entry.bytes > 0 {
                        color
                    } else {
                        LINE.mix(color, fill as f32)
                    };
                    c.put(
                        stop - len + j,
                        y,
                        if fill > 0.0 && fill < 0.48 {
                            '╸'
                        } else {
                            '━'
                        },
                        hue,
                    );
                }
                stop -= len + 1;
            }
            if entry.errors > 0 {
                c.put(stop - 1, y, '!', GOLD);
                stop -= 2;
            }
            let len = stop.saturating_sub(x + 2);
            let name_len = len.saturating_sub(usize::from(entry.dir));
            let name = if full_path {
                let path = if app.review {
                    &entry.path
                } else {
                    entry
                        .path
                        .strip_prefix(&app.view.current.path)
                        .unwrap_or(&entry.path)
                        .trim_start_matches('/')
                };
                tail(path, name_len)
            } else {
                entry.name.as_str().into()
            };
            let next = if focused {
                c.title(
                    x + 2,
                    y,
                    name_len,
                    &name,
                    if ranged || color == FAINT { INK } else { color },
                )
            } else {
                c.text(x + 2, y, name_len, &name, INK)
            };
            if entry.dir && next < stop {
                c.put(next, y, '/', if focused { color } else { SUB });
            }
        }
        if scroll {
            let x = area.x + area.w;
            let thumb = (self.rows * self.rows / n).max(1);
            let at = (self.rows - thumb) * cur.top / (n - self.rows);
            for i in 0..self.rows {
                let y = self.first + i;
                c.put(
                    x,
                    y,
                    '┃',
                    if (at..at + thumb).contains(&i) {
                        SUB
                    } else {
                        LINE
                    },
                );
                zones.add(x, y, 1, Hit::Seek(i * (n - 1) / (self.rows - 1).max(1)));
            }
        }
    }

    fn confirmation(
        &self,
        app: &mut App,
        c: &mut Canvas,
        zones: &mut Zones,
        area: Rect,
        crown: bool,
    ) {
        let w = area.w;
        let x = area.x;
        let m = &app.motion;
        let on = m.phase == Phase::Drain;
        let color = RED;
        let short = w < 39;
        let pad = if short { 1 } else { 2 };
        let space = w - 2 * pad;
        let end = x + w - pad;
        let left = x + pad;
        let total = bytes(m.amount);
        let Some(Popup::Delete { plan, .. }) = &app.popup else {
            return;
        };
        let review = &plan.review;
        let summary = (review.protected != 0).then(|| {
            let noun = if review.removing == 1 {
                "entry"
            } else {
                "entries"
            };
            let removing = format!("{} {noun}", number(review.removing));
            let mut kept = format!("{} protected kept", number(review.protected as u64));
            if kept.len() > space {
                kept = format!("{} kept", review.protected);
            }
            (removing, kept)
        });
        let pinned = summary.as_ref().map_or(0, |(removing, kept)| {
            1 + usize::from(removing.len() + kept.len() >= space)
        });
        let mut lines = 0;
        let mut paths = [("", "", INK); 8];
        let limit = paths.len().min(self.bottom - self.top - 2 - pinned);
        for entry in &app.marks {
            let path = entry.path.as_str();
            let kept = review.kept.get(&entry.id);
            let (label, color) = if kept.is_some() {
                ("Keep ", GOLD)
            } else if summary.is_some() {
                ("Delete ", INK)
            } else {
                ("", INK)
            };
            let detail = kept
                .into_iter()
                .flat_map(|k| k.lines())
                .enumerate()
                .filter(|&(i, line)| i != 0 || line != path)
                .map(|(i, line)| (line, if i == 0 { "Keep " } else { "" }, GOLD));
            for (mut rest, mut prefix, color) in std::iter::once((path, label, color)).chain(detail)
            {
                while !rest.is_empty() {
                    let (line, more) = split_at_width(rest, space - prefix.len());
                    if lines < app.scroll.saturating_add(limit) {
                        paths[lines % limit] = (prefix, line, color);
                    }
                    lines += 1;
                    rest = more;
                    prefix = "";
                }
            }
        }
        let rows = limit.min(lines);
        if summary.is_some() {
            app.page = rows;
        }
        app.scroll = app.scroll.min(lines - rows);
        let bottom = if crown {
            self.top + pinned + rows + 1
        } else {
            self.bottom
        };
        let head = bottom - rows - pinned - 1;
        let track = if crown { bottom + 1 } else { head - 1 };
        let fade = if on || !m.active() {
            1.0
        } else {
            ease(m.time() / 0.22)
        };
        let bg = if crown {
            BG
        } else {
            BG.mix(color, 0.072 * fade)
        };
        c.erase(x - 1, head, area.w + 2, rows + pinned + 2, bg);
        c.erase(x - 1, track, area.w + 2, 1, BG);
        if crown {
            c.erase(x - 1, self.bottom, w + 2, 1, BG);
        }
        let title = if on {
            if self.chart.is_some() && app.chart.first().is_some() {
                format!("Deleting {total}")
            } else {
                format!("Deleting in {}", m.seconds())
            }
        } else {
            match (SAMPLE, short) {
                (true, true) => "Delete sample?",
                (true, false) => "Delete sample items?",
                (false, true) => "Delete forever?",
                (false, false) => "Delete permanently?",
            }
            .to_owned()
        };
        let title_color = BG.mix(color, 0.5 + 0.5 * fade);
        c.title(left, head, space, &title, title_color);
        let show_total = !on || self.chart.is_none() || app.chart.first().is_none();
        let fits_total = width(&title) + width(&total) < space;
        if show_total && fits_total {
            c.right(end, head, space, &total, INK);
        }
        if let Some((removing, kept)) = summary {
            c.title(left, head + 1, space, &removing, INK);
            if pinned == 1 {
                c.right(end, head + 1, space, &kept, GOLD);
            } else {
                c.title(left, head + 2, space, &kept, GOLD);
                if show_total && !fits_total && removing.len() + total.len() < space {
                    c.right(end, head + 1, space, &total, INK);
                }
            }
        }
        for i in 0..rows {
            let (prefix, s, color) = paths[(app.scroll + i) % limit];
            let a = if on || !m.active() {
                1.0
            } else {
                ease((m.time() - 0.045 * (i + 1) as f32) / 0.15)
            };
            let y = head + pinned + 1 + i;
            let tint = BG.mix(color, 0.28 + 0.68 * a);
            c.title(left, y, prefix.len(), prefix, tint);
            c.text(left + prefix.len(), y, space - prefix.len(), s, tint);
        }
        let confirm;
        let action = if on {
            "Esc Cancel"
        } else {
            confirm = if short {
                format!("↵ Delete {}s", COUNTDOWN.as_secs())
            } else {
                format!("↵ Delete in {}s", COUNTDOWN.as_secs())
            };
            &confirm
        };
        let at = if !on && !crown {
            left
        } else {
            end - width(action)
        };
        c.title(
            at,
            bottom,
            space,
            action,
            if on { INK } else { title_color },
        );
        zones.add(
            at,
            bottom,
            width(action),
            Hit::Key(if on { KeyCode::Esc } else { KeyCode::Enter }),
        );
        if !on {
            let cancel = if short { "Esc" } else { "Esc Cancel" };
            let x = if crown { left } else { end - width(cancel) };
            c.text(x, bottom, space, cancel, BG.mix(INK, 0.45 + fade * 0.55));
            zones.add(x, bottom, width(cancel), Hit::Key(KeyCode::Esc));
        }
        if lines > rows {
            let indicator = format!("↑↓ {}–{} / {lines}", app.scroll + 1, app.scroll + rows);
            c.right(
                c.w - self.pad,
                self.footer,
                c.w - 2 * self.pad,
                &indicator,
                SUB,
            );
        }
        let p = if on { 1.0 - m.wave().t } else { fade };
        for i in 0..w {
            let t = (i as f32 + 0.5) / w as f32;
            let u = (t - 0.5).abs() * 2.0;
            let bar = color.mix(Color(255, 190, 124), u);
            let fg = if u <= p {
                bar.mix(INK, (1.0 - (p - u) * 13.0).max(0.0))
            } else {
                LINE
            };
            c.put(x + i, track, if u <= p { '━' } else { '─' }, fg);
        }
    }
    fn collector(&self, app: &App, c: &mut Canvas, zones: &mut Zones, area: Rect) {
        let y = self.bottom;
        let mut end = area.x + area.w;
        if c.h >= 22 && self.list.is_some() {
            c.line(area.x, y - 1, area.w);
        }
        if matches!(app.popup, Some(Popup::Preparing { .. })) {
            zones.reset();
            let at = c.right(end, y, 10, "Esc Cancel", INK);
            zones.add(at, y, end - at, Hit::Key(KeyCode::Esc));
            return;
        }
        let m = &app.motion;
        if m.phase == Phase::Done && c.h >= 22 {
            let t = m.wave().t;
            for i in 0..area.w {
                let q = (i as f32 / area.w as f32 - 0.5).abs() * 2.0;
                let l = (1.0 - (q - t * 1.46 + 0.23).abs() * 2.3).clamp(0., 1.);
                c.put(area.x + i, y - 1, '━', LINE.mix(MINT, l));
            }
        }
        if app.deleting && app.marks.is_empty() && app.anchor.is_none() {
            c.text(area.x, y, area.w, "Background cleanup", SUB);
            return;
        }
        if let Some(range) = app.selection() {
            let count = format!("{} selected", number(range.len() as u64));
            let stop = c.title(area.x, y, area.w, &count, MINT);
            let pos = format!(
                "{} / {}",
                number((app.cursor().index + 1) as u64),
                number(app.count() as u64)
            );
            if stop + 2 + width(&pos) <= end {
                c.right(end, y, end - stop, &pos, SUB);
            }
            return;
        }
        if c.h >= 22 && !app.marks.is_empty() {
            let amount = collected(app).max(1) as f32;
            let p = if m.phase == Phase::Pick && m.active() {
                ease(m.time() / 0.44)
            } else {
                1.0
            };
            let mut start = 0;
            let mut part = 0.;
            for entry in &app.marks {
                let color = app
                    .chart
                    .find(entry.id)
                    .map_or(MINT, |slot| app.chart.get(slot).color);
                part += entry.bytes as f32 / amount;
                let end = (part * area.w as f32).round() as usize;
                let added = p < 1.0 && app.pulse_ids.contains(&entry.id);
                let base = LINE.mix(color, 0.6);
                for i in start..end.min(area.w) {
                    let fg = if added {
                        let t = (i as f32 + 0.5) / area.w as f32;
                        let light = (1.0 - (p * 1.30 - 0.15 - t).abs() * 7.0).max(0.0);
                        base.mix(INK, light)
                    } else {
                        base
                    };
                    c.put(area.x + i, y - 1, '━', fg);
                }
                start = end;
            }
        }
        if !app.marks.is_empty() && !app.deleting && self.timeline.is_none() {
            let at = end - 8;
            c.title(at, y, 8, "D Delete", RED);
            zones.key(at, y, 8, 'D');
            end = at - if area.w >= 34 { 3 } else { 1 };
        }
        zones.key(area.x, y, end - area.x, 'c');
        let room = end - area.x;
        let label = if !app.marks_loaded {
            "Retry".to_owned()
        } else if app.marks.is_empty() {
            "Empty".to_owned()
        } else {
            let size = bytes(collected(app));
            if !app.review && room >= 43 {
                format!("{} · {size} selected", app.marks.len())
            } else if room >= 40 || (app.review && room >= 25) {
                format!("{size} selected")
            } else if room >= 22 {
                format!("{} · {size}", app.marks.len())
            } else {
                size
            }
        };
        let color = if app.marks.is_empty() { SUB } else { MINT };
        let delta = collector_delta(app);
        let change = delta.is_some();
        let anim = change || (m.phase == Phase::Cancel && m.active());
        let stop = if change && room < width(&label) + 13 {
            end
        } else {
            c.right(end, y, room, &label, color)
        };
        let mut start = area.x;
        if !app.review && !anim && stop >= start + 20 {
            start = c.text(start, y, 9, "Collector", SUB) + 2;
        }
        let caption = match (app.review, stop - start) {
            (true, 0..=17) if change => "‹",
            (false, 0..=19) if change => "C",
            (true, 0..=6) => "‹",
            (true, _) => "‹ Back",
            (false, 0..=8) => "C",
            (false, _) => "C Review",
        };
        start = c.title(start, y, stop - start, caption, MINT);
        if anim && stop >= start + 10 {
            let msg = delta.as_deref().unwrap_or("Canceled");
            let a = if m.phase == Phase::Cancel { 1.0 } else { 1.35 };
            let alpha = if m.active() {
                (0.65 + 0.35 * ease(m.time() / 0.12)) * ease((a - m.time()) / 0.24)
            } else {
                1.0
            };
            c.center(start, y, stop - start, msg, BG.mix(INK, alpha), true);
        } else if !app.preview_pending() && app.count() > self.rows && stop > start + 11 {
            let indicator = format!(
                "{} / {}",
                number((app.cursor().index + 1) as u64),
                number(app.count() as u64)
            );
            if width(&indicator) + 2 <= stop - start {
                c.center(start, y, stop - start, &indicator, FAINT, false);
            }
        }
    }

    fn timeline_actions(&self, app: &App, c: &mut Canvas, zones: &mut Zones) {
        use KeyCode::*;
        let span = c.w - 2 * self.pad;
        let titles = match span {
            62.. => [
                "Presets",
                "One day",
                "Type days",
                "Apply",
                "Clear",
                "Cancel",
            ],
            48.. => ["Presets", "Day", "", "Apply", "Clear", "Cancel"],
            36.. => ["", "", "", "Apply", "Clear", "Cancel"],
            29.. => ["", "", "", "Apply", "Clear", ""],
            23.. => ["", "", "", "Apply", "", ""],
            _ => [""; 6],
        };
        let gap = if c.w >= 120 {
            5
        } else if span >= 67 {
            2
        } else {
            1
        };
        let keys = [
            ("↑↓", Down),
            ("←→", Right),
            ("0–9", Insert),
            ("↵", Enter),
            ("x", Char('x')),
            ("Esc", Esc),
        ];
        let mut x = self.pad;
        let y = self.footer;
        for ((key, action), title) in keys.into_iter().zip(titles) {
            let hit = Hit::Key(action);
            let mut end = c.title(x, y, width(key), key, MINT);
            if !title.is_empty() {
                let color = if app.hover == Some(hit) { INK } else { SUB };
                end = c.text(end + 1, y, width(title), title, color);
            }
            zones.add(x, y, end - x, hit);
            if matches!(action, Down | Right) {
                let opposite = if action == Down { Up } else { Left };
                zones.add(x, y, 1, Hit::Key(opposite));
            }
            x = end + gap;
        }
    }

    fn actions(&self, app: &App, c: &mut Canvas, zones: &mut Zones) {
        use KeyCode::*;
        if c.h >= 14 {
            c.line(self.pad, self.footer - 1, c.w - self.pad * 2);
        }
        if self.timeline.is_some() {
            self.timeline_actions(app, c, zones);
            return;
        }
        let age = ("f", if c.w >= 80 { "Filter age" } else { "Age" }, Char('f'));
        let select = if c.w >= 72 {
            "Select · Shift+↑↓"
        } else {
            "Select"
        };
        let backspace = if c.w < 28 { "⌫" } else { "Backspace" };
        let manager = app.manager.unwrap_or_default();
        let copy = if SAMPLE { "Select path" } else { "Copy path" };
        let copy_all = if SAMPLE { "Select paths" } else { "Copy paths" };
        let escape = if !app.here.query.search.is_empty() {
            "Clear search"
        } else if app.here.query.older_than.is_some() {
            "Clear filter"
        } else {
            "Up"
        };
        let actions: &[(&str, &str, KeyCode)] = match &app.popup {
            Some(Popup::Preparing { .. } | Popup::Delete { .. }) => unreachable!(),
            Some(Popup::Help | Popup::Report(_)) => &[
                ("Esc", "Close", Esc),
                ("↑", "Up", Up),
                ("↓", "Down", Down),
                ("q", "Quit", Char('q')),
            ],
            Some(Popup::Info(_)) => &[
                ("Esc", "Close", Esc),
                ("p", "Parent", Char('p')),
                ("y", copy, Char('y')),
                ("o", manager, Char('o')),
                (
                    "Backspace",
                    if app.review { "Remove" } else { "Collect" },
                    Backspace,
                ),
            ],
            None if app.editing.is_some() => &[
                ("↵", "Keep", Enter),
                ("Esc", "Cancel", Esc),
                ("↑", "Previous", Up),
                ("↓", "Next", Down),
            ],
            None if app.anchor.is_some() => &[
                (
                    if c.w >= 30 { "Backspace" } else { "⌫" },
                    if app.review { "Remove" } else { "Collect" },
                    Backspace,
                ),
                ("Esc", "Cancel", Esc),
                ("↑", "Up", Up),
                ("↓", "Down", Down),
            ],
            None if app.review => &[
                ("v", select, Char('v')),
                (backspace, "Remove", Backspace),
                ("Esc", "Back", Esc),
                ("↵", "Open", Enter),
                ("Y", copy_all, Char('Y')),
                ("o", manager, Char('o')),
            ],
            None if c.w < 55 => &[
                age,
                ("v", select, Char('v')),
                (backspace, "Collect", Backspace),
                ("C", "Review", Char('c')),
                ("?", "Help", Char('?')),
                ("q", "Quit", Char('q')),
            ],
            None if app.arc.is_some() => &[
                ("↵", "Open", Enter),
                ("v", select, Char('v')),
                ("←", "Inner", Left),
                ("→", "Outer", Right),
                age,
                ("Backspace", "Collect", Backspace),
                ("C", "Review", Char('c')),
                ("Tab", "List", Tab),
                ("i", "Details", Char('i')),
                ("o", manager, Char('o')),
                ("y", copy, Char('y')),
                ("?", "Help", Char('?')),
                ("q", "Quit", Char('q')),
            ],
            None => &[
                ("↵", "Open", Enter),
                ("v", select, Char('v')),
                ("Backspace", "Collect", Backspace),
                age,
                ("V", "View", Char('V')),
                ("/", "Find", Char('/')),
                ("C", "Review", Char('c')),
                ("Esc", escape, Esc),
                ("s", "Sort", Char('s')),
                ("o", manager, Char('o')),
                ("y", copy, Char('y')),
                ("R", "Refresh", Char('R')),
                ("?", "Help", Char('?')),
                ("q", "Quit", Char('q')),
            ],
        };
        let y = self.footer;
        let mut x = self.pad;
        let gap = if c.w >= 110 {
            4
        } else if c.w >= 76 {
            2
        } else {
            1
        };
        for &(key, title, action) in actions {
            if action == Char('o') && app.manager.is_none() {
                continue;
            }
            if action == Backspace
                && !app.review
                && app.here.query.older_than.is_some()
                && app.selected().is_none_or(|e| e.id == app.view.current.id)
            {
                continue;
            }
            if action == Esc
                && app.popup.is_none()
                && app.editing.is_none()
                && app.anchor.is_none()
                && !app.review
                && !app.can_ascend()
                && app.here.query.search.is_empty()
                && app.here.query.older_than.is_none()
            {
                continue;
            }
            let len = width(key) + width(title) + 1;
            let reserve =
                if c.w >= 55 && app.popup.is_none() && !app.review && app.editing.is_none() {
                    match action {
                        Char('?') => gap + 6,
                        Char('q') => 0,
                        _ => 12 + gap * 2,
                    }
                } else {
                    0
                };
            if x + len + reserve > c.w - self.pad {
                continue;
            }
            let hit = Hit::Key(action);
            let color = if app.hover == Some(hit) { INK } else { SUB };
            let next = c.title(x, y, len, key, MINT) + 1;
            c.text(next, y, len, title, color);
            zones.add(x, y, len, hit);
            x += len + gap;
        }
    }

    fn popup(&self, app: &mut App, c: &mut Canvas, zones: &mut Zones) {
        let span = (c.w - self.pad * 2).min(86);
        let x = (c.w - span) / 2;
        let mut lines = Vec::new();
        let title = match app.popup.as_ref().unwrap() {
            Popup::Preparing { .. } | Popup::Delete { .. } => unreachable!(),
            Popup::Report(message) => {
                for line in message.lines() {
                    lines.push(("", line.to_owned()));
                }
                "Disk cleanup"
            }
            Popup::Help => {
                for &(keys, text) in HELP {
                    lines.push((keys, text.to_owned()));
                }
                if super::supports_graphics() {
                    lines.push(("t", "Toggle pixel graphics / text".to_owned()));
                }
                "Keyboard & mouse"
            }
            Popup::Info(entry) => {
                let mut path = entry.path.as_str();
                while !path.is_empty() {
                    let (chunk, rest) = split_at_width(path, span);
                    lines.push(("", chunk.into()));
                    path = rest;
                }
                lines.push(("", String::new()));
                lines.push((
                    "Allocated",
                    format!("{}  ·  {} bytes", bytes(entry.bytes), number(entry.bytes)),
                ));
                if entry.dir {
                    lines.push((
                        "Contains",
                        format!(
                            "{}  ·  {}",
                            count(entry.dirs, "folder"),
                            count(entry.files, "file")
                        ),
                    ));
                }
                lines.push(("Last edited", timestamp(entry.modified)));
                if entry.id == app.view.current.id {
                    let state = if app.view.scanning {
                        "Scanning"
                    } else {
                        "Scanned"
                    };
                    let elapsed = app.view.elapsed_ms as f64 / 1000.0;
                    lines.push((
                        state,
                        format!("{} items  ·  {elapsed:.2} s", number(app.view.scanned)),
                    ));
                }
                if entry.errors > 0 {
                    lines.push(("Skipped", number(entry.errors)));
                }
                let status = if app.marks.iter().any(|e| e.id == entry.id) {
                    "Collected"
                } else {
                    "Not collected"
                };
                let label = if app.pulse_ids.contains(&entry.id)
                    && let Some(delta) = collector_delta(app)
                {
                    format!("{status} · {delta}")
                } else {
                    status.to_owned()
                };
                lines.push(("Collector", label));
                if entry.dir {
                    "Folder details"
                } else {
                    "File details"
                }
            }
        };
        let head = self.top;
        let start = head + if self.spacious { 2 } else { 1 };
        let rows = self.bottom + 1 - start;
        let column = if span >= 50 { 19 } else { 0 };
        let mut display = Vec::new();
        for (key, text) in &lines {
            let mut label = *key;
            let mut rest = text.as_str();
            if column == 0 && !label.is_empty() {
                display.push((label, ""));
                label = "";
            }
            let available = if key.is_empty() { span } else { span - column };
            loop {
                let (line, more) = split_at_width(rest, available);
                display.push((label, line));
                if more.is_empty() {
                    break;
                }
                label = "";
                rest = more;
            }
        }
        app.scroll = app.scroll.min(display.len().saturating_sub(rows));
        c.right(x + span, head, 3, "×", MINT);
        zones.add(x + span - 3, head, 3, Hit::Key(KeyCode::Esc));
        let mut stop = x + span - 4;
        if display.len() > rows {
            stop = c.right(
                stop,
                head,
                (span - 4) / 2,
                &format!("{} / {}", app.scroll + 1, display.len()),
                SUB,
            ) - 1;
        }
        c.title(x, head, stop - x, title, INK);
        for (i, &(key, text)) in display.iter().skip(app.scroll).take(rows).enumerate() {
            let y = start + i;
            let col = if key.is_empty() { 0 } else { column };
            c.title(x, y, if column == 0 { span } else { column }, key, MINT);
            c.text(
                x + col,
                y,
                span - col,
                text,
                if key.is_empty() { INK } else { SUB },
            );
        }
    }
}

fn order(sort: &str) -> (&'static str, char) {
    let name = sort.trim_start_matches('-');
    let field = match name {
        "name" => "Name",
        "modified" => "Modified",
        "files" => "Files",
        _ => "Size",
    };
    let arrow = if (name == "name") ^ sort.starts_with('-') {
        '↑'
    } else {
        '↓'
    };
    (field, arrow)
}

fn trail(base: &Entry, entry: &Entry) -> String {
    if entry.id == base.id {
        return base.name.clone();
    }
    let path = entry
        .path
        .strip_prefix(&base.path)
        .unwrap_or(&entry.name)
        .trim_start_matches('/');
    format!("{} / {}", base.name, path.replace('/', " / "))
}

fn collector_delta(app: &App) -> Option<String> {
    let sign = match app.motion.phase {
        Phase::Pick => '+',
        Phase::Undo => '−',
        _ => return None,
    };
    Some(format!("{sign}{}", bytes(app.motion.amount)))
}

fn collected(app: &App) -> u64 {
    app.marks.iter().map(|e| e.bytes).sum()
}

fn fraction(value: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (value as f64 / total as f64).min(1.0)
    }
}

fn percent(value: u64, total: u64) -> String {
    let part = fraction(value, total) * 100.0;
    if part > 0.0 && part < 0.1 {
        "<0.1%".to_owned()
    } else if part > 99.9 && value < total {
        ">99.9%".to_owned()
    } else {
        format!("{part:.1}%")
    }
}

fn number(n: u64) -> String {
    let mut s = n.to_string();
    let mut at = s.len();
    while at > 3 {
        at -= 3;
        s.insert(at, ',');
    }
    s
}

fn count(n: u64, thing: &str) -> String {
    format!("{} {thing}{}", number(n), if n == 1 { "" } else { "s" })
}

fn modified(seconds: u64) -> String {
    let mut stamp = timestamp(seconds);
    stamp.truncate(10);
    stamp
}

#[cfg(not(target_arch = "wasm32"))]
fn timestamp(seconds: u64) -> String {
    if seconds == 0 {
        return "Unknown".into();
    }
    let time = seconds as libc::time_t;
    let mut tm = std::mem::MaybeUninit::uninit();
    // localtime_r initializes the caller-owned tm only on success.
    let local = unsafe { libc::localtime_r(&time, tm.as_mut_ptr()) };
    if local.is_null() {
        return "Unknown".into();
    }
    let tm = unsafe { tm.assume_init() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        1900 + tm.tm_year,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

const HELP: &[(&str, &str)] = &[
    (
        "v  or  Shift+↑↓",
        "Select a range · ↑ ↓ or k j extend · v or Esc cancels",
    ),
    ("Backspace", "Collect · remove from the list in review"),
    (
        "C",
        if SAMPLE {
            "Review the sample collector · Esc returns to browsing"
        } else {
            "Review the saved collector · Esc returns to browsing"
        },
    ),
    ("X  in review", "Clear list only · files stay on disk"),
    (
        "D",
        if SAMPLE {
            "Review sample deletion · Enter starts the 3-second countdown"
        } else {
            "Review permanent deletion · Enter starts the 3-second countdown"
        },
    ),
    ("Esc", "Cancel deletion during review or countdown"),
    ("e", "Last cleanup result · full details"),
    (
        "↑ ↓  or  k j",
        "Move through entries or around the focused ring",
    ),
    ("↵  or  l", "Open a folder or inspect a file"),
    (
        "←  or  h",
        "Parent folder · click the chart center to go up",
    ),
    (
        "[  ]  ~",
        if SAMPLE {
            "Back · forward · sample root"
        } else if cfg!(target_arch = "wasm32") {
            "Back · forward · scan root"
        } else {
            "Back · forward · scan root (each has its own collector)"
        },
    ),
    ("gg  G", "First / last item · Home / End"),
    ("Ctrl+D  Ctrl+U", "Half a page down / up"),
    ("Ctrl+F  Ctrl+B", "Full page down / up · PgDn / PgUp"),
    ("Tab", "Switch between list and rings"),
    (
        "← →  on rings",
        "Step inward / outward · Enter opens any arc",
    ),
    ("+  −", "Show more / fewer rings (1–6)"),
    ("V", "Split · list · chart"),
    ("/", "Find names in this subtree · Enter keeps the results"),
    ("f", "Age timeline · filter by last modification"),
    (
        "↑ ↓  or  k j",
        "Age presets: 7, 30, 90, 180, 365 or 730 days",
    ),
    (
        "← →  or  h l",
        "Adjust by one day · drag the marker or click the timeline",
    ),
    ("0–9", "Type or paste days · Backspace edits the number"),
    (
        "↵  or  f",
        "Apply age · x clears age only · Esc cancels the preview",
    ),
    (
        "Esc",
        "Close panels · clear search, then age filter · go up",
    ),
    (
        "R",
        if SAMPLE {
            "Refresh the sample index"
        } else {
            "Refresh index · load a completed update"
        },
    ),
    (
        "s  r",
        "Sort by size, name, modified, files · reverse order",
    ),
    (
        "i  I  p",
        "Details · current folder · containing folder in DuBetter",
    ),
    (
        "o",
        if SAMPLE {
            "Reveal is unavailable on the sample disk"
        } else {
            "Reveal in Finder or File Manager (desktop only)"
        },
    ),
    (
        "y  Y",
        if SAMPLE {
            "Select sample path · all collected paths"
        } else {
            "Copy path · copy all collector paths"
        },
    ),
    (
        "Mouse",
        "Hover for details · click to open · wheel to scroll",
    ),
    ("?  q", "Help · quit"),
    ("", ""),
    (
        "Selected size",
        "Allocated bytes. Other links or snapshots can limit space freed.",
    ),
    (
        "Rings",
        "Arcs show a share of the folder, or of matching bytes with an age filter. Gaps can be small omitted items or a folder’s own allocation.",
    ),
];
