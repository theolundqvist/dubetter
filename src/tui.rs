#[cfg_attr(target_arch = "wasm32", path = "tui/chart.rs")]
mod chart;
#[cfg(target_arch = "wasm32")]
#[path = "../browser/src/display.rs"]
mod display;
#[cfg_attr(target_arch = "wasm32", path = "tui/layout.rs")]
mod layout;
#[cfg_attr(target_arch = "wasm32", path = "tui/motion.rs")]
mod motion;
#[cfg_attr(target_arch = "wasm32", path = "tui/paint.rs")]
mod paint;
#[cfg_attr(target_arch = "wasm32", path = "tui/timeline.rs")]
mod timeline;

use std::io;
use std::time::Duration;

#[cfg(target_arch = "wasm32")]
use crate::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
#[cfg(target_arch = "wasm32")]
use crate::{Instant, SAMPLE};
#[cfg(not(target_arch = "wasm32"))]
use crossterm::{
    cursor::{Hide, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    execute,
    terminal::{self, DisableLineWrap, EnableLineWrap, EnterAlternateScreen, LeaveAlternateScreen},
};

#[cfg(not(target_arch = "wasm32"))]
use std::{
    io::Write,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

#[cfg(not(target_arch = "wasm32"))]
const SAMPLE: bool = false;

use crate::cleanup::COUNTDOWN;
use crate::model::{Entry, Query, View};
use crate::session::cleanup::{Plan, Preparation, Receipt, Status};
use crate::session::{Session, State, stale};
use chart::{Chart, Slot};
use layout::{Layout, Zones};
use motion::{Motion, Phase};
use paint::Canvas;
use timeline::Timeline;

const SORTS: [&str; 4] = ["size", "name", "modified", "files"];
const REFRESH: Duration = Duration::from_millis(180);
const MAX_MARKS: usize = 500;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Split,
    List,
    Chart,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Row(usize),
    Mark(usize),
    Arc(Slot),
    Up,
    Go(u32),
    Key(KeyCode),
    Seek(usize),
    Day(u32),
}

enum Popup {
    Help,
    Info(Entry),
    Preparing { prep: Preparation, ids: Vec<u32> },
    Delete { plan: Plan, drawn: bool },
    Report(String),
}

#[derive(Default, Clone, Copy)]
struct Cursor {
    index: usize,
    top: usize,
}

impl Cursor {
    fn fit(&mut self, count: usize, page: usize) {
        self.index = self.index.min(count.saturating_sub(1));
        self.top = self.top.min(count.saturating_sub(page)).min(self.index);
        self.top = self.top.max((self.index + 1).saturating_sub(page));
    }
}

struct Outcome {
    receipt: Receipt,
    pending: bool,
    until: Option<Instant>,
}

struct Scope {
    scan: Session,
    outcome: Option<Outcome>,
}

struct Arrival {
    name: Vec<u8>,
    id: Option<u32>,
}

#[derive(Default)]
struct Place {
    query: Query,
    cursor: Cursor,
    scope: Option<Box<Scope>>,
}

impl Place {
    fn read(&mut self, scan: &mut Session) -> io::Result<View> {
        let missing = || io::Error::other("Unknown directory");
        let view = scan.view(&self.query)?.ok_or_else(missing)?;
        if self.query.id != view.current.id {
            self.query.id = view.current.id;
            self.cursor = Cursor::default();
            if self.query.offset != 0 {
                self.query.offset = 0;
                return scan.view(&self.query)?.ok_or_else(missing);
            }
        }
        Ok(view)
    }

    fn open(&mut self, scan: &mut Session) -> io::Result<(View, State)> {
        let view = self.read(scan)?;
        let state = if stale(&view) {
            scan.refresh()?
        } else {
            scan.status()?
        };
        Ok((view, state))
    }
}

struct App {
    scan: Session,
    state: State,
    view: View,
    here: Place,
    back: Vec<Place>,
    future: Vec<Place>,
    chart: Chart,
    release: Option<Chart>,
    arrival: Option<Arrival>,
    arc: Option<Slot>,
    hover: Option<Hit>,
    mode: Mode,
    editing: Option<usize>,
    timeline: Option<Timeline>,
    pending_g: Option<Instant>,
    manager: Option<&'static str>,
    marks: Vec<Entry>,
    marks_loaded: bool,
    deleting: bool,
    cleaned: u8,
    outcome: Option<Outcome>,
    review: bool,
    review_cursor: Cursor,
    anchor: Option<usize>,
    pulse_ids: Vec<u32>,
    popup: Option<Popup>,
    scroll: usize,
    notice: Option<(String, Instant)>,
    page: usize,
    wide: bool,
    pixels: bool,
    motion: Motion,
    quit: bool,
}

impl App {
    fn new(mut scan: Session, older_than: Option<u32>) -> io::Result<Self> {
        let mut here = Place::default();
        here.query.older_than = older_than;
        let (view, state) = here.open(&mut scan)?;
        #[cfg(not(target_arch = "wasm32"))]
        let manager = crate::desktop::manager();
        #[cfg(target_arch = "wasm32")]
        let manager = scan.manager();
        let mut chart = Chart::default();
        chart.update(&view, here.query.depth);
        let mut app = Self {
            scan,
            state,
            view,
            here,
            back: Vec::new(),
            future: Vec::new(),
            chart,
            release: None,
            arrival: None,
            arc: None,
            hover: None,
            mode: Mode::Split,
            editing: None,
            timeline: None,
            pending_g: None,
            manager,
            marks: Vec::new(),
            marks_loaded: false,
            deleting: false,
            cleaned: 0,
            outcome: None,
            review: false,
            review_cursor: Cursor::default(),
            anchor: None,
            pulse_ids: Vec::new(),
            popup: None,
            scroll: 0,
            notice: None,
            page: 1,
            wide: true,
            pixels: supports_graphics(),
            motion: Motion::new(),
            quit: false,
        };
        app.poll_cleanup();
        Ok(app)
    }

    fn notify(&mut self, msg: impl Into<String>) {
        self.notice = Some((msg.into(), Instant::now() + Duration::from_secs(2)));
    }

    fn cursor(&self) -> Cursor {
        if self.review {
            self.review_cursor
        } else {
            self.here.cursor
        }
    }

    fn cursor_mut(&mut self) -> &mut Cursor {
        if self.review {
            &mut self.review_cursor
        } else {
            &mut self.here.cursor
        }
    }

    fn count(&self) -> usize {
        if self.review {
            self.marks.len()
        } else {
            self.view.total
        }
    }

    fn chart_bytes(&self) -> u64 {
        self.view.matched_bytes.unwrap_or(self.view.current.bytes)
    }

    fn row(&self, index: usize) -> Option<&Entry> {
        if self.review {
            self.marks.get(index)
        } else {
            self.view.items.get(index.checked_sub(self.view.offset)?)
        }
    }

    fn selection(&self) -> Option<std::ops::Range<usize>> {
        let anchor = self.anchor?;
        let cursor = self.cursor().index;
        Some(anchor.min(cursor)..anchor.max(cursor) + 1)
    }

    fn start_selection(&mut self) -> bool {
        if self.anchor.is_some() {
            return true;
        }
        if self.hover == Some(Hit::Up) {
            self.notify("Select a list row");
            return false;
        }
        if let Some(slot) = self.arc {
            let id = self.chart.get(slot).id;
            let Some(i) = self.view.items.iter().position(|e| e.id == id) else {
                self.notify("Tab to list · select a row");
                return false;
            };
            self.here.cursor.index = self.here.query.offset + i;
            self.arc = None;
        }
        if !self.review && self.mode == Mode::Chart {
            self.mode = Mode::Split;
        }
        let index = self.cursor().index;
        if self.row(index).is_none() {
            return false;
        }
        self.anchor = Some(index);
        if matches!(self.motion.phase, Phase::Pick | Phase::Undo) {
            self.motion.phase = Phase::Still;
        }
        true
    }

    fn selected(&self) -> Option<&Entry> {
        if let Some(Popup::Info(entry)) = &self.popup {
            Some(entry)
        } else if let Some(slot) = self.arc {
            Some(self.chart.entry(&self.view, slot))
        } else if self.hover == Some(Hit::Up) {
            Some(&self.view.current)
        } else {
            self.row(self.cursor().index)
        }
    }

    fn path_id(&self) -> Option<u32> {
        self.selected().map(|e| e.id).or_else(|| {
            (!self.review
                && self.here.query.older_than.is_none()
                && self.here.query.search.is_empty())
            .then_some(self.view.current.id)
        })
    }

    fn visible_arc(&self) -> Option<Slot> {
        self.arc.or_else(|| self.chart.find(self.selected()?.id))
    }

    fn plot_chart(&self) -> &Chart {
        self.release.as_ref().unwrap_or(&self.chart)
    }

    fn load(&mut self, track: Option<u32>) -> io::Result<()> {
        self.reload(track, false)
    }

    fn set_view(&mut self, view: View, changed: bool) -> View {
        fn same_arcs(a: &[Entry], b: &[Entry]) -> bool {
            a.len() == b.len()
                && a.iter().zip(b).all(|(a, b)| {
                    a.id == b.id && a.bytes == b.bytes && same_arcs(&a.children, &b.children)
                })
        }

        let arc = self.arc.map(|s| self.chart.get(s).id);
        let rebuild = changed
            || self.view.scanning
            || self.view.current.id != view.current.id
            || self.chart.depth() != self.here.query.depth
            || self.view.current.bytes != view.current.bytes
            || self.view.matched_bytes != view.matched_bytes
            || !same_arcs(&self.view.chart, &view.chart);
        let old = std::mem::replace(&mut self.view, view);
        if rebuild {
            self.chart.update(&self.view, self.here.query.depth);
            if matches!(self.motion.phase, Phase::Pick | Phase::Undo) {
                self.chart.highlight(&self.pulse_ids);
            }
            self.arc = arc.and_then(|id| self.chart.find(id));
        }
        old
    }

    fn reload(&mut self, track: Option<u32>, changed: bool) -> io::Result<()> {
        let scanning = self.view.scanning;
        let scanned = self.view.scanned;
        let view = self.here.read(&mut self.scan)?;
        self.set_view(view, changed);
        if scanning
            && (!self.view.scanning || scanned != self.view.scanned)
            && self.anchor.take().is_some()
        {
            self.notify("Scan changed · select again");
        }
        self.track(track);
        self.focus_child()?;
        if (changed || scanning)
            && let Some(Popup::Info(entry)) = &mut self.popup
            && let Some(live) = self.scan.collect(vec![entry.id])?.pop()
        {
            *entry = live;
        }
        if scanning && !self.view.scanning {
            self.restore_marks();
            self.state = self.scan.status()?;
        }
        self.hover = None;
        Ok(())
    }

    fn track(&mut self, id: Option<u32>) {
        if let Some(index) = id.and_then(|id| self.view.items.iter().position(|e| e.id == id)) {
            self.here.cursor.index = self.here.query.offset + index;
        }
    }

    fn focus_child(&mut self) -> io::Result<()> {
        let Some(arrival) = &mut self.arrival else {
            return Ok(());
        };
        if arrival.id.is_none() {
            arrival.id = self
                .scan
                .resolve(vec![arrival.name.clone()])?
                .pop()
                .flatten();
        }
        let id = arrival.id;
        if !self.view.scanning {
            self.arrival = None;
        }
        let Some(id) = id else {
            return Ok(());
        };
        self.focus_id(id)
    }

    fn focus_id(&mut self, id: u32) -> io::Result<()> {
        if let Some(i) = self.view.items.iter().position(|row| row.id == id) {
            self.here.cursor.index = self.here.query.offset + i;
            return Ok(());
        }
        if self.view.items.len() == self.view.total {
            return Ok(());
        }
        let query = Query {
            depth: 0,
            limit: 1,
            focus: Some(id),
            ..self.here.query.clone()
        };
        if let Some(page) = self.scan.view(&query)?
            && page.items.first().is_some_and(|row| row.id == id)
        {
            self.here.cursor.index = page.offset;
        }
        Ok(())
    }

    fn update(&mut self, requested: bool) -> io::Result<bool> {
        let previous = self.state;
        self.state = if requested {
            match self.scan.refresh() {
                Err(error) if cfg!(target_arch = "wasm32") => {
                    self.notify(format!("Cannot refresh index: {error}"));
                    return Ok(true);
                }
                state => state?,
            }
        } else {
            self.scan.status()?
        };
        if self.state != State::Updated {
            return Ok(self.state != previous);
        }
        let root = self.view.ancestors.first().unwrap_or(&self.view.current);
        let relative = |entry: &Entry| {
            let path = std::path::Path::new(&entry.path)
                .strip_prefix(&root.path)
                .ok()?
                .to_str()?;
            (!path.contains('\\')).then(|| path.as_bytes().to_vec())
        };
        let mut paths: Vec<_> = self
            .view
            .ancestors
            .iter()
            .skip(1)
            .chain([&self.view.current])
            .filter(|entry| entry.id != 0)
            .filter_map(relative)
            .collect();
        let focus = self.selected().and_then(relative);
        let focused = focus.is_some();
        paths.extend(focus);
        self.finish_reflow();
        self.state = self.scan.latest()?;
        let mut ids = self.scan.resolve(paths)?;
        let focus = if focused { ids.pop().flatten() } else { None };
        let mut ancestors = ids.into_iter().rev().flatten();
        self.view = loop {
            self.here.query.id = ancestors.next().unwrap_or(0);
            let view = self.here.read(&mut self.scan)?;
            if view.current.dir {
                break view;
            }
        };
        for history in [&mut self.back, &mut self.future] {
            let boundary = history.iter().rposition(|p| p.scope.is_some());
            history.truncate(boundary.map_or(0, |i| i + 1));
        }
        self.hover = None;
        self.anchor = None;
        if matches!(self.motion.phase, Phase::Pick | Phase::Undo) {
            self.motion.phase = Phase::Still;
        }
        self.chart.update(&self.view, self.here.query.depth);
        if self.arc.is_some() {
            self.arc = focus.and_then(|id| self.chart.find(id));
        } else if !self.review {
            self.track(focus);
        }
        if matches!(self.popup, Some(Popup::Info(_))) {
            self.popup = match focus {
                Some(id) => self.scan.collect(vec![id])?.pop().map(Popup::Info),
                None => None,
            };
        }
        self.marks.clear();
        self.restore_marks();
        Ok(true)
    }

    fn refresh(&mut self) -> io::Result<()> {
        let cur = self.here.cursor;
        let track = (cur.index != 0 || self.hover.is_some())
            .then(|| {
                self.view
                    .items
                    .get(cur.index.checked_sub(self.here.query.offset)?)
                    .map(|e| e.id)
            })
            .flatten();
        self.load(track)?;
        if self.view.scanning && !self.marks.is_empty() {
            self.marks = self.scan.collect(self.mark_ids())?;
        }
        Ok(())
    }

    fn fit(&mut self, page: usize, returning: bool) -> io::Result<()> {
        self.page = page.max(1);
        if self.reviewing_delete() || self.timeline.is_some() {
            return Ok(());
        }
        if self.review {
            self.review_cursor.fit(self.marks.len(), self.page);
            return Ok(());
        }
        if returning {
            let cached = self.page.min(self.view.items.len()).max(1);
            self.here.cursor.fit(self.view.total, cached);
            return Ok(());
        }
        self.here.cursor.fit(self.view.total, self.page);
        let top = self.here.cursor.top;
        let end = (top + self.page).min(self.view.total);
        let q = &mut self.here.query;
        if top < q.offset || end > q.offset + self.view.items.len() {
            q.limit = 150.max(self.page + 80);
            q.offset = top.saturating_sub(40);
            self.load(None)?;
        }
        Ok(())
    }

    fn reset_filter(&mut self) -> io::Result<()> {
        self.finish_reflow();
        self.anchor = None;
        self.here.query.offset = 0;
        self.here.cursor = Cursor::default();
        self.arc = None;
        self.load(None)
    }

    fn close_layers(&mut self) {
        self.finish_reflow();
        self.arrival = None;
        self.anchor = None;
        self.review = false;
        self.popup = None;
        self.editing = None;
        self.arc = None;
        self.hover = None;
    }

    fn depart(&mut self) -> Option<(Chart, Option<Slot>)> {
        let old = if self.motion.reduced() || self.mode == Mode::List {
            None
        } else {
            let focus = self.visible_arc();
            self.motion.phase = Phase::Still;
            Some((self.chart.depart(), focus))
        };
        self.close_layers();
        old
    }

    fn navigate(&mut self, next: &mut Place, track: Option<u32>) -> io::Result<()> {
        let from = self.depart();
        std::mem::swap(&mut self.here, next);
        self.load(track)?;
        if let Some((old, focus)) = from {
            self.chart.zoom_from(old, focus, self.visible_arc(), None);
        }
        Ok(())
    }

    fn visit(&mut self, id: u32) -> io::Result<()> {
        if id == self.here.query.id {
            self.close_layers();
            return Ok(());
        }
        let mut next = Place::default();
        next.query.id = id;
        next.query.depth = self.here.query.depth;
        next.query.older_than = self.here.query.older_than;
        next.query.sort.clone_from(&self.here.query.sort);
        self.navigate(&mut next, Some(self.here.query.id))?;
        self.back.push(next);
        self.future.clear();
        Ok(())
    }

    fn switch_scope(&mut self, place: &mut Place) -> io::Result<()> {
        let mut scope = place.scope.take().unwrap();
        let (view, state) = match place.open(&mut scope.scan) {
            Ok(opened) => opened,
            Err(error) => {
                place.scope = Some(scope);
                return Err(error);
            }
        };
        let had_collector = self.deleting || !self.marks.is_empty();
        let from = self.depart();
        std::mem::swap(&mut self.here, place);
        std::mem::swap(&mut self.scan, &mut scope.scan);
        std::mem::swap(&mut self.outcome, &mut scope.outcome);
        place.scope = Some(scope);
        let previous = std::mem::replace(&mut self.view, view);
        self.state = state;
        self.motion.phase = Phase::Still;
        self.chart.update(&self.view, self.here.query.depth);
        if let Some((old, focus)) = from {
            self.chart.zoom_from(
                old,
                focus,
                self.visible_arc(),
                Some((&previous, &self.view)),
            );
        }
        self.pulse_ids.clear();
        self.marks.clear();
        self.marks_loaded = false;
        self.deleting = false;
        self.review_cursor = Cursor::default();
        self.notice = None;
        self.poll_cleanup();
        if self.notice.is_none()
            && self.visible_outcome().is_none()
            && (had_collector || self.deleting || !self.marks.is_empty())
        {
            let root = self.view.ancestors.first().unwrap_or(&self.view.current);
            self.notify(format!("Collector for {}", root.path));
        }
        Ok(())
    }

    fn history_stack(&mut self, forward: bool) -> &mut Vec<Place> {
        if forward {
            &mut self.future
        } else {
            &mut self.back
        }
    }

    fn history(&mut self, forward: bool) -> io::Result<()> {
        let Some(mut place) = self.history_stack(forward).pop() else {
            return Ok(());
        };
        if place.scope.is_some() {
            if let Err(error) = self.switch_scope(&mut place) {
                self.history_stack(forward).push(place);
                self.notify(format!("Cannot open folder: {error}"));
                return Ok(());
            }
        } else {
            self.navigate(&mut place, None)?;
        }
        self.history_stack(!forward).push(place);
        Ok(())
    }

    fn can_ascend(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        if self.scan.root().parent().is_some() {
            return true;
        }
        !self.view.ancestors.is_empty()
    }

    fn parent(&mut self) -> io::Result<()> {
        if let Some(parent) = self.view.ancestors.last() {
            if self.back.last().is_some_and(|p| {
                p.scope.is_none()
                    && p.query.id == parent.id
                    && p.query.older_than == self.here.query.older_than
            }) {
                self.history(false)?;
            } else {
                self.visit(parent.id)?;
            }
            return Ok(());
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(parent) = self.scan.root().parent() {
            let opened = Session::open(parent, true, false)
                .and_then(|scan| scan.ok_or_else(|| io::Error::other("No parent index")));
            let result = opened.and_then(|scan| {
                let mut next = Place::default();
                next.query.depth = self.here.query.depth;
                next.query.older_than = self.here.query.older_than;
                next.query.sort.clone_from(&self.here.query.sort);
                next.scope = Some(Box::new(Scope {
                    scan,
                    outcome: None,
                }));
                let child = self.scan.root().file_name().map(|name| Arrival {
                    name: name.as_encoded_bytes().to_vec(),
                    id: None,
                });
                self.switch_scope(&mut next)?;
                self.arrival = child;
                self.back.push(next);
                self.future.clear();
                Ok(())
            });
            if let Err(error) = result {
                self.notify(format!("Cannot open parent: {error}"));
            } else if let Err(error) = self.focus_child() {
                self.notify(format!("Cannot focus folder: {error}"));
            }
        }
        Ok(())
    }

    fn open(&mut self) -> io::Result<()> {
        if self.hover == Some(Hit::Up) {
            self.parent()?;
        } else if let Some(entry) = self.selected() {
            if entry.dir {
                self.visit(entry.id)?;
            } else {
                self.info(entry.id)?;
            }
        }
        Ok(())
    }

    fn info(&mut self, id: u32) -> io::Result<()> {
        if let Some(entry) = self.scan.collect(vec![id])?.pop() {
            self.popup = Some(Popup::Info(entry));
            self.scroll = 0;
        }
        Ok(())
    }

    fn reveal(&mut self) -> io::Result<()> {
        let Some(entry) = self.selected() else {
            return Ok(());
        };
        let id = entry.id;
        let hidden = self.view.modified_before.is_some_and(|before| {
            entry.modified >= before || (entry.dir && (self.view.scanning || entry.errors > 0))
        });
        let q = Query {
            id,
            limit: 1,
            depth: 1,
            ..Query::default()
        };
        if let Some(view) = self.scan.view(&q)?
            && let Some(parent) = view.ancestors.last()
        {
            self.visit(parent.id)?;
            if hidden || !self.here.query.search.is_empty() {
                if hidden {
                    self.here.query.older_than = None;
                }
                self.here.query.search.clear();
                self.reset_filter()?;
            }
            self.focus_id(id)?;
        }
        Ok(())
    }

    fn mark_ids(&self) -> Vec<u32> {
        self.marks.iter().map(|e| e.id).collect()
    }

    fn restore_marks(&mut self) {
        match self.scan.saved() {
            Ok(marks) => {
                self.marks = marks;
                self.marks_loaded = true;
            }
            Err(error) => {
                self.marks_loaded = false;
                self.notify(format!("Cannot load collector: {error}"));
            }
        }
    }

    fn save_marks(&mut self, ids: Option<Vec<u32>>, phase: Phase) -> bool {
        let result = match ids {
            Some(ids) => self.scan.save_visible(ids),
            None => self.scan.save(Vec::new()),
        };
        let marks = match result {
            Ok(marks) => marks,
            Err(error) => {
                self.notify(format!("Collector not saved: {error}"));
                return false;
            }
        };
        let (from, to) = if phase == Phase::Pick {
            (&self.marks, &marks)
        } else {
            (&marks, &self.marks)
        };
        self.pulse_ids.clear();
        let mut amount = 0u64;
        for entry in to {
            if !from.iter().any(|e| e.id == entry.id) {
                self.pulse_ids.push(entry.id);
                amount = amount.saturating_add(entry.bytes);
            }
        }
        if phase == Phase::Pick && to.len() < from.len() + self.pulse_ids.len() {
            for old in from {
                if !to.iter().any(|e| e.id == old.id) {
                    amount = amount.saturating_sub(old.bytes);
                }
            }
        }
        self.marks = marks;
        if self.pulse_ids.is_empty() {
            self.motion.phase = Phase::Still;
            self.notify("Already included");
        } else {
            self.chart.highlight(&self.pulse_ids);
            self.motion.play(phase, amount);
        }
        true
    }

    /// Whether Backspace would take the current selection out of the collector.
    fn collected(&self) -> bool {
        let marked = |id| self.marks.iter().any(|e| e.id == id);
        match self.selection() {
            Some(range) => {
                let offset = self.here.query.offset;
                let rows = self.view.items.iter().enumerate();
                range.len() <= self.marks.len()
                    && rows
                        .filter(|(i, _)| range.contains(&(offset + i)))
                        .all(|(_, e)| marked(e.id))
            }
            None => self.selected().is_some_and(|e| marked(e.id)),
        }
    }

    fn collect(&mut self) -> io::Result<()> {
        let range = self.selection();
        self.anchor = None;
        if !self.marks_loaded {
            self.restore_marks();
            if !self.marks_loaded || self.review {
                return Ok(());
            }
        }
        if range.as_ref().is_some_and(|r| r.len() > MAX_MARKS) {
            self.notify("Select at most 500 rows");
            return Ok(());
        }
        let mut ids = self.mark_ids();
        let can_overlap = if let Some(range) = range {
            if self.review {
                ids.drain(range);
                self.save_marks(Some(ids), Phase::Undo);
                return Ok(());
            }
            let offset = self.here.query.offset;
            let page;
            let rows = if range.start >= offset && range.end <= offset + self.view.items.len() {
                &self.view.items[range.start - offset..range.end - offset]
            } else {
                let query = Query {
                    offset: range.start,
                    limit: range.len(),
                    depth: 0,
                    ..self.here.query.clone()
                };
                page = self.scan.view(&query)?;
                let Some(page) = page.as_ref().filter(|v| {
                    v.items.len() == range.len()
                        && v.scanned == self.view.scanned
                        && v.scanning == self.view.scanning
                        && v.total == self.view.total
                }) else {
                    self.notify("Scan changed · select again");
                    return Ok(());
                };
                &page.items[..]
            };
            if rows.iter().all(|e| ids.contains(&e.id)) {
                ids.retain(|id| rows.iter().all(|e| e.id != *id));
                self.save_marks(Some(ids), Phase::Undo);
                return Ok(());
            }
            ids.extend(rows.iter().map(|e| e.id));
            !self.marks.is_empty() || !self.here.query.search.is_empty()
        } else {
            let Some(id) = self.selected().map(|e| e.id) else {
                return Ok(());
            };
            if let Some(pos) = ids.iter().position(|&old| old == id) {
                ids.remove(pos);
                self.save_marks(Some(ids), Phase::Undo);
                return Ok(());
            }
            if self.here.query.older_than.is_some() && id == self.view.current.id {
                self.notify("Clear the age filter to collect the whole folder");
                return Ok(());
            }
            ids.push(id);
            false
        };
        if can_overlap || ids.len() > MAX_MARKS {
            let marks = self.scan.collect(ids)?;
            if marks.len() > MAX_MARKS {
                self.notify("Collector full · 500 paths max");
                return Ok(());
            }
            if marks
                .iter()
                .map(|e| e.id)
                .eq(self.marks.iter().map(|e| e.id))
            {
                self.notify("Already included");
                return Ok(());
            }
            ids = marks.iter().map(|e| e.id).collect();
        }
        self.save_marks(Some(ids), Phase::Pick);
        Ok(())
    }

    fn reviewing_delete(&self) -> bool {
        matches!(
            self.popup,
            Some(Popup::Preparing { .. } | Popup::Delete { .. })
        )
    }

    fn report(&mut self, message: String) {
        self.editing = None;
        self.scroll = 0;
        self.motion.phase = Phase::Still;
        self.popup = Some(Popup::Report(message));
    }

    fn begin_delete(&mut self) {
        // Collected items may have been moved or deleted elsewhere since.
        self.restore_marks();
        if !self.marks_loaded {
            return;
        }
        if self.marks.is_empty() {
            self.notify("Nothing collected · Backspace collects");
            return;
        }
        let ids = self.mark_ids();
        self.scroll = 0;
        self.motion.phase = Phase::Still;
        self.popup = Some(match Preparation::start(&mut self.scan, &ids) {
            Ok(prep) => Popup::Preparing { prep, ids },
            Err(error) => Popup::Report(format!("Cannot delete: {error}")),
        });
    }

    fn poll_review(&mut self) -> bool {
        if let Some(Popup::Delete { plan, .. }) = &self.popup
            && plan.deadline.is_none()
            && Instant::now() + COUNTDOWN >= plan.expires
        {
            self.report("Review expired. Press D to review again.".into());
            return true;
        }
        let Some(Popup::Preparing { prep, ids }) = &mut self.popup else {
            return false;
        };
        self.popup = Some(match prep.try_ready() {
            Ok(None) => return false,
            Ok(Some(plan)) => {
                ids.retain(|id| !plan.review.kept.contains_key(id));
                if self.view.ancestors.iter().any(|p| ids.contains(&p.id)) {
                    self.chart.highlight(&[self.view.current.id]);
                } else {
                    self.chart.highlight(ids);
                }
                self.motion.play(Phase::Review, plan.review.bytes);
                self.review = false;
                self.mode = Mode::Split;
                Popup::Delete { plan, drawn: false }
            }
            Err(error) => Popup::Report(format!("Cannot delete: {error}")),
        });
        true
    }

    fn deadline(&self) -> Option<Instant> {
        match &self.popup {
            Some(Popup::Delete { plan, .. }) => plan.deadline,
            _ => None,
        }
    }

    fn start_due(&mut self) -> bool {
        let Some(deadline) = self.deadline() else {
            return false;
        };
        #[cfg(not(target_arch = "wasm32"))]
        let due = Instant::now() >= deadline;
        #[cfg(target_arch = "wasm32")]
        let due = deadline.ready_to_start();
        if !due {
            return false;
        }
        let Some(Popup::Delete { mut plan, .. }) = self.popup.take() else {
            unreachable!();
        };
        self.scroll = 0;
        self.motion.phase = Phase::Still;
        let kept = std::mem::take(&mut plan.review.kept);
        match plan.start() {
            Ok(()) => {
                self.deleting = true;
                self.cleaned = 0;
                self.outcome = None;
                let reflow = kept.len() < self.marks.len();
                self.marks.retain(|e| kept.contains_key(&e.id));
                self.review_cursor = Cursor::default();
                let arc = self.arc.take().map(|slot| self.chart.get(slot).id);
                self.hover = None;
                if reflow {
                    self.motion.play(Phase::Done, self.motion.amount);
                    if self.motion.active() {
                        self.release = self.chart.prepare_reflow(&self.view);
                    }
                }
                let track = self.row(self.here.cursor.index).map(|e| e.id);
                if let Err(error) = self.reload(track, true) {
                    self.chart.update(&self.view, self.here.query.depth);
                    self.notify(format!("Cannot update view: {error}"));
                }
                self.arc = arc.and_then(|id| self.chart.find(id));
            }
            Err(error) => self.report(format!("Cannot delete: {error}")),
        }
        true
    }

    /// Progress only. The result waits until the review closes.
    fn poll_progress(&mut self) -> bool {
        if !self.deleting {
            return false;
        }
        let percent = match self.scan.cleanup_status() {
            Ok(Status::Running { percent }) => percent,
            Ok(_) => 100,
            Err(_) => return false,
        };
        std::mem::replace(&mut self.cleaned, percent) != percent
    }

    fn poll_cleanup(&mut self) -> bool {
        let was_running = self.deleting;
        let status = self.scan.cleanup_status();
        self.deleting = matches!(status, Ok(Status::Running { .. }));
        let reload =
            was_running || matches!(status, Ok(Status::Running { .. } | Status::Finished(_)));
        match status {
            Ok(Status::Running { percent }) if was_running => {
                return std::mem::replace(&mut self.cleaned, percent) != percent;
            }
            Ok(Status::Running { percent }) => {
                self.cleaned = percent;
                self.outcome = None;
            }
            Ok(Status::Finished(receipt)) => {
                self.outcome = Some(Outcome {
                    receipt,
                    pending: true,
                    until: None,
                });
            }
            Ok(Status::Idle) => {}
            Err(error) => self.notify(format!("Cannot check cleanup: {error}")),
        }
        if reload {
            let track = self.row(self.here.cursor.index).map(|e| e.id);
            match self.reload(track, true).and_then(|_| self.scan.status()) {
                Ok(state) => self.state = state,
                Err(error) => self.notify(format!("Cannot update view: {error}")),
            }
        }
        self.restore_marks();
        true
    }

    fn visible_outcome(&self) -> Option<&Receipt> {
        let result = self.outcome.as_ref()?;
        (self.notice.is_none()
            && self.editing.is_none()
            && self.timeline.is_none()
            && self.popup.is_none()
            && self.anchor.is_none()
            && (result.pending || result.until.is_some()))
        .then_some(&result.receipt)
    }

    fn finish_reflow(&mut self) {
        self.release = None;
        if self.motion.phase == Phase::Done {
            self.motion.phase = Phase::Still;
        }
    }

    fn copy(&mut self, all: bool) {
        let ids = if all {
            if self.marks.is_empty() {
                self.notify("Collector is empty");
                return;
            }
            self.mark_ids()
        } else if let Some(id) = self.path_id() {
            vec![id]
        } else {
            self.notify("No path selected");
            return;
        };
        match self.scan.copy_paths(ids) {
            Ok(message) => self.notify(message),
            Err(error) => self.notify(format!("Cannot copy: {error}")),
        }
    }

    fn show_in_manager(&mut self) {
        let Some(manager) = self.manager else {
            self.notify(if SAMPLE {
                "Sample disk · y shows the path"
            } else {
                "No desktop here · y copies the path"
            });
            return;
        };
        let Some(id) = self.path_id() else {
            self.notify("No path selected");
            return;
        };
        if let Err(error) = self.scan.reveal(id) {
            self.notify(format!("Cannot reveal in {manager}: {error}"));
        }
    }

    fn move_by(&mut self, delta: isize) {
        if self.popup.is_some() {
            self.scroll = self.scroll.saturating_add_signed(delta);
        } else if let Some(slot) = self.arc {
            self.arc = Some(self.chart.next(slot, delta));
        } else {
            let cur = self.cursor_mut();
            cur.index = cur.index.saturating_add_signed(delta);
        }
    }

    fn wheel(&mut self, delta: isize) {
        if self.popup.is_some() || self.arc.is_some() {
            self.move_by(delta);
        } else {
            let page = self.page;
            let count = self.count();
            let cur = self.cursor_mut();
            cur.top = cur
                .top
                .saturating_add_signed(delta)
                .min(count.saturating_sub(page));
            cur.index = cur.index.clamp(cur.top, cur.top + page - 1);
        }
    }

    fn change_sort(&mut self, reverse: bool) -> io::Result<()> {
        let sort = &mut self.here.query.sort;
        if reverse {
            if sort.starts_with('-') {
                sort.remove(0);
            } else {
                sort.insert(0, '-');
            }
        } else {
            let pos = SORTS
                .iter()
                .position(|s| *s == sort.trim_start_matches('-'))
                .unwrap_or(0);
            *sort = SORTS[(pos + 1) % SORTS.len()].into();
        }
        self.reset_filter()
    }

    fn edit(&mut self, key: KeyEvent) -> io::Result<()> {
        use KeyCode::*;
        let pos = self.editing.as_mut().unwrap();
        let s = &mut self.here.query.search;
        let prev = s[..*pos].char_indices().next_back().map_or(0, |(i, _)| i);
        let next = *pos + s[*pos..].chars().next().map_or(0, char::len_utf8);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            Char('u') if ctrl => {
                s.clear();
                *pos = 0;
            }
            Char(c) if !ctrl && !c.is_control() => {
                s.insert(*pos, c);
                *pos += c.len_utf8();
            }
            Backspace => {
                s.replace_range(prev..*pos, "");
                *pos = prev;
            }
            Delete => {
                s.replace_range(*pos..next, "");
            }
            Esc => {
                s.clear();
                self.editing = None;
            }
            Left | Right | Home | End => {
                *pos = match key.code {
                    Left => prev,
                    Right => next,
                    Home => 0,
                    _ => s.len(),
                };
                return Ok(());
            }
            Enter | Tab => {
                self.editing = None;
                return Ok(());
            }
            Up | Down | PageUp | PageDown => {
                let step = if matches!(key.code, PageUp | PageDown) {
                    self.page as isize
                } else {
                    1
                };
                self.move_by(if matches!(key.code, PageUp | Up) {
                    -step
                } else {
                    step
                });
                return Ok(());
            }
            _ => return Ok(()),
        }
        self.reset_filter()
    }

    fn paste(&mut self, text: &str) -> io::Result<()> {
        self.pending_g = None;
        if self.timeline.is_some() {
            self.paste_days(text);
        } else if let Some(pos) = &mut self.editing {
            let clean;
            let insert = if text.chars().any(char::is_control) {
                clean = text.chars().filter(|c| !c.is_control()).collect::<String>();
                &clean
            } else {
                text
            };
            self.here.query.search.insert_str(*pos, insert);
            *pos += insert.len();
            self.reset_filter()?;
        }
        Ok(())
    }

    fn key(&mut self, mut key: KeyEvent) -> io::Result<()> {
        use KeyCode::*;
        #[cfg(not(target_arch = "wasm32"))]
        if key.kind == KeyEventKind::Release {
            return Ok(());
        }
        let pending_g = self.pending_g.take();
        if key.modifiers == KeyModifiers::CONTROL && key.code == Char('c') {
            self.quit = true;
            return Ok(());
        }
        if self.timeline.is_some() {
            if key.modifiers.is_empty()
                && !(key.kind == KeyEventKind::Repeat
                    && matches!(key.code, Enter | Char('f' | 'x')))
            {
                self.timeline_key(key.code);
            }
            return Ok(());
        }
        if key.kind == KeyEventKind::Repeat
            && (self.reviewing_delete()
                || (self.editing.is_none()
                    && key.modifiers != KeyModifiers::CONTROL
                    && matches!(
                        key.code,
                        Backspace
                            | Char('v' | 'V' | 'd' | 'D' | 'x' | 'X' | 'c' | 'C')
                            | Char('f' | 'g' | 'o' | 'y' | 'Y')
                    )))
        {
            return Ok(());
        }
        if self.editing.is_none()
            && self.popup.is_none()
            && key.modifiers.is_empty()
            && key.code == Char('g')
        {
            if pending_g.is_none_or(|start| start.elapsed() > Duration::from_millis(800)) {
                self.pending_g = Some(Instant::now());
                return Ok(());
            }
            key.code = Home;
        }
        self.arrival = None;
        self.notice = None;
        if self.editing.is_some() {
            self.edit(key)?;
        } else if key.modifiers == KeyModifiers::CONTROL && self.popup.is_none() {
            let half = (self.page / 2).max(1) as isize;
            let full = self.page as isize;
            let delta = match key.code {
                Char('d') => half,
                Char('u') => -half,
                Char('f') => full,
                Char('b') => -full,
                _ => return Ok(()),
            };
            self.arc = None;
            let cur = self.cursor_mut();
            cur.index = cur.index.saturating_add_signed(delta);
            cur.top = cur.top.saturating_add_signed(delta);
        } else if key.modifiers == KeyModifiers::ALT
            && matches!(key.code, Left | Right)
            && self.popup.is_none()
        {
            self.history(key.code == Right)?;
        } else if (key.modifiers - KeyModifiers::SHIFT).is_empty() {
            if key.modifiers == KeyModifiers::SHIFT
                && matches!(key.code, Up | Down)
                && self.popup.is_none()
            {
                if self.start_selection() {
                    self.move_by(if key.code == Up { -1 } else { 1 });
                }
            } else if key.modifiers == KeyModifiers::SHIFT
                && let Char(c @ ('v' | 'g' | 'y')) = key.code
            {
                self.command(Char(c.to_ascii_uppercase()))?;
            } else if key.modifiers.is_empty() || !matches!(key.code, Enter | Backspace) {
                self.command(key.code)?;
            }
        }
        self.hover = None;
        Ok(())
    }

    fn command(&mut self, key: KeyCode) -> io::Result<()> {
        use KeyCode::*;
        if matches!(self.popup, Some(Popup::Preparing { .. })) {
            match key {
                Esc => self.popup = None,
                Char('q') => self.quit = true,
                _ => {}
            }
            return Ok(());
        }
        if let Some(Popup::Delete { drawn, plan }) = &mut self.popup {
            match key {
                Esc => {
                    self.popup = None;
                    self.motion.play(Phase::Cancel, self.motion.amount);
                }
                Up => self.move_by(-1),
                Down => self.move_by(1),
                PageUp => self.move_by(-(self.page as isize)),
                PageDown => self.move_by(self.page as isize),
                Home => self.scroll = 0,
                End => self.scroll = usize::MAX,
                Char('q') => self.quit = true,
                Enter if *drawn && plan.deadline.is_none() => match plan.confirm() {
                    Ok(start) => {
                        self.motion.play(Phase::Drain, self.motion.amount);
                        self.motion.start = start;
                    }
                    Err(error) => self.report(format!("Cannot delete: {error}")),
                },
                _ => {}
            }
            return Ok(());
        }
        if self.anchor.is_some() {
            match key {
                Esc | Char('v') => {
                    self.anchor = None;
                    return Ok(());
                }
                Char('d' | 'D' | 'x' | 'X' | 'f' | ' ') => return Ok(()),
                Backspace | Up | Down | PageUp | PageDown | Home | End | Char('G' | 'j' | 'k') => {}
                _ => self.anchor = None,
            }
        }
        match key {
            Char('q') => self.quit = true,
            Up | Char('k') => self.move_by(-1),
            Down | Char('j') => self.move_by(1),
            PageUp => self.move_by(-(self.page as isize)),
            PageDown => self.move_by(self.page as isize),
            Home | End | Char('G') => {
                let last = matches!(key, End | Char('G'));
                if self.popup.is_some() {
                    self.scroll = if last { usize::MAX } else { 0 };
                } else {
                    self.arc = None;
                    self.cursor_mut().index = if last {
                        self.count().saturating_sub(1)
                    } else {
                        0
                    };
                }
            }
            Esc | Char('?') if self.popup.is_some() => self.popup = None,
            Enter if matches!(self.popup, Some(Popup::Report(_))) => self.popup = None,
            _ if matches!(self.popup, Some(Popup::Help | Popup::Report(_))) => {}
            Char('y' | 'Y') => self.copy(key == Char('Y')),
            Char('o') => self.show_in_manager(),
            Backspace => self.collect()?,
            Char('p') => self.reveal()?,
            Enter | Right | Char('l') if self.popup.is_some() => {
                if self.selected().is_some_and(|e| e.dir) {
                    self.open()?;
                } else {
                    self.popup = None;
                }
            }
            Left | Char('i') if self.popup.is_some() => self.popup = None,
            _ if self.popup.is_some() => {}
            Char('?') | F(1) => {
                self.popup = Some(Popup::Help);
                self.scroll = 0;
            }
            Char('i') => {
                if let Some(id) = self.path_id() {
                    self.info(id)?;
                }
            }
            Char('I') => self.info(self.view.current.id)?,
            Char('e') => {
                if let Some(result) = &mut self.outcome {
                    let receipt = &result.receipt;
                    let message = if receipt.detail.is_empty() {
                        receipt.message.clone()
                    } else {
                        format!("{}\n\n{}", receipt.message, receipt.detail)
                    };
                    result.until = None;
                    self.popup = Some(Popup::Report(message));
                    self.scroll = 0;
                } else {
                    self.notify("No cleanup result yet");
                }
            }
            Char('c' | 'C') => {
                if !self.marks_loaded {
                    self.restore_marks();
                }
                self.arc = None;
                self.review = !self.review;
            }
            Char('v') => {
                self.start_selection();
            }
            Char('d' | 'D') => self.begin_delete(),
            Enter => self.open()?,
            Left | Esc | Char('h') if self.review => self.review = false,
            Char('x' | 'X') if self.review && self.marks_loaded && !self.marks.is_empty() => {
                if self.save_marks(None, Phase::Undo) {
                    self.notify("List cleared · files stay on disk");
                }
            }
            _ if self.review => {}
            Char('[') => self.history(false)?,
            Char(']') => self.history(true)?,
            Char('R') => {
                self.update(true)?;
            }
            Char('f') => self.open_timeline(),
            Char('/') => {
                if self.mode == Mode::Chart {
                    self.mode = Mode::Split;
                }
                self.arc = None;
                self.editing = Some(self.here.query.search.len());
            }
            Esc if !self.here.query.search.is_empty() => {
                self.here.query.search.clear();
                self.reset_filter()?;
            }
            Esc if self.here.query.older_than.is_some() => {
                self.here.query.older_than = None;
                self.reset_filter()?;
            }
            Left | Char('h') if self.arc.is_some() => {
                self.arc = self.chart.inner(self.arc.unwrap())
            }
            Right | Char('l') if self.arc.is_some() => {
                if let Some(outer) = self.chart.outer(self.arc.unwrap()) {
                    self.arc = Some(outer);
                } else {
                    self.open()?;
                }
            }
            Right | Char('l') => self.open()?,
            Left | Esc | Char('h') => self.parent()?,
            Char('~') => self.visit(0)?,
            Tab | BackTab => {
                if self.arc.is_some() {
                    self.arc = None;
                    if self.mode == Mode::Chart {
                        self.mode = if self.wide { Mode::Split } else { Mode::List };
                    }
                } else {
                    self.arc = self.visible_arc().or_else(|| self.chart.first());
                    if !self.wide {
                        self.mode = Mode::Chart;
                    } else if self.mode == Mode::List {
                        self.mode = Mode::Split;
                    }
                }
            }
            Char('s') => self.change_sort(false)?,
            Char('r') => self.change_sort(true)?,
            Char('-' | '+' | '=') => {
                let delta = if key == Char('-') { -1 } else { 1 };
                let depth = &mut self.here.query.depth;
                let next = depth.saturating_add_signed(delta).clamp(1, 6);
                if *depth != next {
                    *depth = next;
                    self.finish_reflow();
                    self.load(None)?;
                }
            }
            Char('V') => {
                self.arc = None;
                self.mode = match self.mode {
                    Mode::Split if self.wide => Mode::List,
                    Mode::Chart => Mode::Split,
                    _ => Mode::Chart,
                };
            }
            Char('t') if supports_graphics() => self.pixels = !self.pixels,
            _ => {}
        }
        Ok(())
    }

    fn mouse(&mut self, mouse: MouseEvent, zones: &Zones) -> io::Result<bool> {
        use MouseEventKind::*;
        let hit = zones.pick(mouse.column as usize, mouse.row as usize, self);
        if self.timeline.is_some() {
            return Ok(self.timeline_mouse(mouse, hit, zones));
        }
        if self.reviewing_delete() {
            match mouse.kind {
                ScrollUp => self.move_by(-1),
                ScrollDown => self.move_by(1),
                Down(MouseButton::Left) => {
                    if let Some(Hit::Key(key)) = hit {
                        self.command(key)?;
                    }
                }
                _ => return Ok(false),
            }
            return Ok(true);
        }
        if self.anchor.is_some() {
            match mouse.kind {
                Moved | Drag(_) if !matches!(hit, Some(Hit::Seek(_))) => return Ok(false),
                Down(_) if !matches!(hit, Some(Hit::Key(_) | Hit::Seek(_))) => {
                    self.anchor = None;
                }
                _ => {}
            }
        }
        if matches!(mouse.kind, Up(_)) || (mouse.kind == Moved && self.hover == hit) {
            return Ok(false);
        }
        if hit.is_some() || mouse.kind != Moved {
            self.arrival = None;
        }
        if matches!(mouse.kind, ScrollUp | ScrollDown) {
            if !matches!(hit, Some(Hit::Arc(_))) {
                self.arc = None;
            }
            let step = if self.arc.is_some() { 1 } else { 3 };
            self.wheel(if mouse.kind == ScrollUp { -step } else { step });
            self.hover = None;
            return Ok(true);
        }
        if matches!(self.hover, Some(Hit::Arc(_))) {
            self.arc = None;
        }
        self.hover = hit;
        match hit {
            Some(Hit::Row(i) | Hit::Mark(i)) => {
                self.cursor_mut().index = i;
                self.arc = None;
            }
            Some(Hit::Arc(slot)) => self.arc = Some(slot),
            _ => {}
        }
        if mouse.kind == Down(MouseButton::Right) {
            if matches!(hit, Some(Hit::Row(_) | Hit::Mark(_) | Hit::Arc(_))) {
                self.collect()?;
            }
        } else if matches!(
            mouse.kind,
            Down(MouseButton::Left) | Drag(MouseButton::Left)
        ) {
            if self.editing.is_some()
                && let Some(Hit::Key(
                    key @ (KeyCode::Enter | KeyCode::Esc | KeyCode::Up | KeyCode::Down),
                )) = hit
            {
                self.edit(KeyEvent::new(key, KeyModifiers::NONE))?;
                self.hover = None;
                return Ok(true);
            }
            self.editing = None;
            self.notice = None;
            match hit {
                Some(Hit::Seek(i)) => self.cursor_mut().index = i,
                _ if matches!(mouse.kind, Drag(_)) => {}
                Some(Hit::Mark(_)) => self.collect()?,
                Some(Hit::Row(_) | Hit::Arc(_)) => self.open()?,
                Some(Hit::Go(id)) => self.visit(id)?,
                Some(Hit::Up) => self.parent()?,
                Some(Hit::Key(key)) => self.command(key)?,
                Some(Hit::Day(_)) | None => {}
            }
            self.hover = None;
        }
        Ok(true)
    }
}

pub(crate) fn number(n: u64) -> String {
    let mut s = n.to_string();
    let mut at = s.len();
    while at > 3 {
        at -= 3;
        s.insert(at, ',');
    }
    s
}

pub(crate) fn bytes(value: u64) -> String {
    let mut size = value as f64;
    for unit in ["B", "KB", "MB", "GB", "TB", "PB", "EB"] {
        if size < 999.5 {
            let precision = usize::from(size < 100.0) + usize::from(size < 10.0);
            let scale = [1.0, 10.0, 100.0][precision];
            let rounded = (size * scale).round() / scale;
            return format!("{rounded} {unit}");
        }
        size /= 1000.0;
    }
    unreachable!()
}

#[cfg(target_arch = "wasm32")]
fn supports_graphics() -> bool {
    true
}

#[cfg(not(target_arch = "wasm32"))]
fn supports_graphics() -> bool {
    let term = std::env::var("TERM").unwrap_or_default();
    !term.starts_with("screen")
        && !term.starts_with("tmux")
        && term != "dumb"
        && (matches!(term.as_str(), "xterm-kitty" | "xterm-ghostty")
            || (std::env::var_os("TMUX").is_none()
                && (std::env::var_os("KITTY_WINDOW_ID").is_some()
                    || std::env::var("TERM_PROGRAM")
                        .is_ok_and(|s| s.eq_ignore_ascii_case("ghostty")))))
}

#[cfg(not(target_arch = "wasm32"))]
static STOP: AtomicBool = AtomicBool::new(false);

#[cfg(not(target_arch = "wasm32"))]
extern "C" fn stop(signal: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
    if signal == libc::SIGHUP {
        // crossterm's poll never returns once the terminal is gone, so SIGALRM ends the process.
        unsafe { libc::alarm(1) };
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct Terminal {
    renderer: chart::Renderer,
    handlers: [(libc::c_int, libc::sighandler_t); 3],
}

#[cfg(not(target_arch = "wasm32"))]
impl Terminal {
    fn enter() -> io::Result<Self> {
        STOP.store(false, Ordering::Relaxed);
        terminal::enable_raw_mode()?;
        let handlers = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP].map(|signal| {
            // Restore termios from the event loop, not a signal.
            (signal, unsafe {
                libc::signal(signal, stop as *const () as libc::sighandler_t)
            })
        });
        let terminal = Self {
            renderer: chart::Renderer::default(),
            handlers,
        };
        execute!(
            io::stdout(),
            EnterAlternateScreen,
            Hide,
            DisableLineWrap,
            EnableMouseCapture,
            EnableBracketedPaste
        )?;
        Ok(terminal)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Terminal {
    fn drop(&mut self) {
        let mut out = io::stdout().lock();
        let _ = self.renderer.clear(&mut out);
        let _ = out.write_all(b"\x1b[?2026l\x1b[0m");
        let _ = execute!(
            out,
            DisableBracketedPaste,
            DisableMouseCapture,
            EnableLineWrap,
            Show,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
        for (signal, handler) in self.handlers {
            if handler != libc::SIG_ERR {
                unsafe { libc::signal(signal, handler) };
            }
        }
    }
}

struct Screen {
    app: App,
    metrics: layout::Metrics,
    frame: Canvas,
    zones: Zones,
    out: Vec<u8>,
    refresh: Instant,
    dirty: bool,
    picking: bool,
}

impl Screen {
    fn new(app: App, metrics: layout::Metrics) -> Self {
        Self {
            app,
            metrics,
            frame: Canvas::default(),
            zones: Zones::default(),
            out: Vec::new(),
            refresh: Instant::now() + REFRESH,
            dirty: true,
            picking: false,
        }
    }

    fn resize(&mut self, metrics: layout::Metrics) -> io::Result<()> {
        self.metrics = metrics;
        self.zones.reset();
        self.dirty = true;
        let app = &mut self.app;
        app.pending_g = None;
        app.hover = None;
        app.wide = metrics.wide();
        if let Some(Popup::Delete { drawn, .. }) = &mut app.popup {
            *drawn = false;
        }
        if !metrics.visible()
            && (app.deadline().is_some()
                || (cfg!(target_arch = "wasm32") && app.reviewing_delete()))
        {
            app.command(KeyCode::Esc)?;
        }
        Ok(())
    }

    fn draw(&mut self, renderer: &mut chart::Renderer) -> io::Result<()> {
        let app = &mut self.app;
        let now = Instant::now();
        let started = app.start_due();
        self.dirty |= started || app.poll_review();
        if cfg!(target_arch = "wasm32") && started {
            self.refresh = now;
        }
        if (self.picking || cfg!(target_arch = "wasm32"))
            && app.preview_at().is_some_and(|at| now >= at)
        {
            self.dirty |= app.preview_days();
        }
        let returning = self.picking && app.timeline.is_none();
        if returning {
            self.refresh = now + REFRESH;
        }
        if now >= self.refresh {
            if app.timeline.is_some() {
                app.refresh_timeline(now);
            } else if app.reviewing_delete() {
                self.dirty |= app.poll_progress() || app.deadline().is_some();
            } else if app.deleting && app.poll_cleanup() {
                self.dirty = true;
            } else if app.view.scanning && app.anchor.is_none() {
                app.refresh()?;
                self.dirty = true;
            } else if !app.view.scanning && app.state == State::Scanning {
                app.restore_marks();
                app.state = app.scan.status()?;
                self.dirty = true;
            } else if app.anchor.is_none()
                && app.motion.phase != Phase::Done
                && matches!(app.state, State::Refreshing | State::Updated)
            {
                self.dirty |= app.update(false)?;
            }
            self.refresh = Instant::now() + REFRESH;
        }
        if app.timeline.is_some() || app.review || app.popup.is_some() || app.mode == Mode::List {
            app.chart.settle();
        }
        let drawing = app.motion.active();
        if !drawing
            && (app.motion.phase == Phase::Cancel
                || (matches!(app.motion.phase, Phase::Pick | Phase::Undo)
                    && app.motion.time() >= 1.35))
        {
            app.motion.phase = Phase::Still;
            self.dirty = true;
        }
        if app.motion.phase == Phase::Done && !drawing {
            app.finish_reflow();
            self.dirty = true;
        } else if app.motion.phase != Phase::Done {
            app.release = None;
        }
        if let Some(result) = &mut app.outcome
            && result.until.is_some_and(|until| now >= until)
        {
            result.until = None;
            self.dirty = true;
        }
        if (drawing || app.chart.zooming()) && now >= app.motion.next {
            self.dirty = true;
        }
        if app.notice.as_ref().is_some_and(|(_, until)| now >= *until) {
            app.notice = None;
            self.dirty = true;
        }
        if self.dirty {
            self.picking = app.timeline.is_some();
            app.wide = self.metrics.wide();
            let interval = if cfg!(target_arch = "wasm32") {
                16
            } else if app.pixels {
                42
            } else {
                30
            };
            app.motion.next = Instant::now() + Duration::from_millis(interval);
            let layout = Layout::new(app, self.metrics);
            app.fit(layout.page(), returning)?;
            app.release
                .as_mut()
                .unwrap_or(&mut app.chart)
                .animate(&app.motion);
            self.frame.reset(self.metrics.w, self.metrics.h);
            self.zones.reset();
            self.out.clear();
            #[cfg(not(target_arch = "wasm32"))]
            self.out.extend_from_slice(b"\x1b[?2026h");
            layout.draw(
                app,
                &mut self.frame,
                &mut self.zones,
                renderer,
                &mut self.out,
            )?;
        }
        Ok(())
    }

    fn sent(&mut self) {
        self.dirty = false;
        let app = &mut self.app;
        if self.metrics.visible()
            && app.visible_outcome().is_some()
            && let Some(result) = &mut app.outcome
            && result.pending
        {
            result.pending = false;
            let millis = if result.receipt.success { 3800 } else { 9000 };
            result.until = Some(Instant::now() + Duration::from_millis(millis));
            if let Err(error) = app.scan.ack_cleanup(&result.receipt.id) {
                app.notify(format!("Cannot dismiss result: {error}"));
                self.dirty = true;
            }
        }
    }

    fn wake(&self) -> Option<Instant> {
        let app = &self.app;
        let now = Instant::now();
        let polling = !cfg!(target_arch = "wasm32")
            || app.deleting
            || app.deadline().is_some()
            || (!app.reviewing_delete()
                && app.anchor.is_none()
                && (app.view.scanning
                    || matches!(
                        app.state,
                        State::Scanning | State::Refreshing | State::Updated
                    )));
        let review = match &app.popup {
            Some(Popup::Preparing { .. }) => Some(now + Duration::from_millis(20)),
            Some(Popup::Delete { plan, .. }) if plan.deadline.is_none() => {
                Some(now + plan.expires.saturating_duration_since(now + COUNTDOWN))
            }
            _ => None,
        };
        let animate = app.chart.zooming()
            || app.motion.active()
            || matches!(app.motion.phase, Phase::Cancel | Phase::Done);
        [
            self.dirty.then_some(now),
            polling.then_some(self.refresh),
            app.deadline(),
            app.preview_at(),
            review,
            app.notice.as_ref().map(|(_, until)| *until),
            app.outcome.as_ref().and_then(|result| result.until),
            animate.then_some(app.motion.next),
            matches!(app.motion.phase, Phase::Pick | Phase::Undo)
                .then(|| app.motion.start + Duration::from_millis(1350)),
        ]
        .into_iter()
        .flatten()
        .min()
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn run(scan: Session, older_than: Option<u32>) -> io::Result<()> {
    let app = App::new(scan, older_than)?;
    let mut term = Terminal::enter()?;
    let mut screen = Screen::new(app, layout::Metrics::read()?);
    let mut last = Canvas::default();
    while !screen.app.quit && !STOP.load(Ordering::Relaxed) {
        screen.draw(&mut term.renderer)?;
        if screen.dirty {
            screen.frame.draw(&mut screen.out, &last)?;
            if screen.app.start_due() {
                continue;
            }
            screen.out.extend_from_slice(b"\x1b[?2026l");
            let mut stdout = io::stdout().lock();
            stdout.write_all(&screen.out)?;
            stdout.flush()?;
            std::mem::swap(&mut last, &mut screen.frame);
            screen.sent();
        }
        if let Some(Popup::Delete { drawn, .. }) = &mut screen.app.popup
            && !*drawn
        {
            // A buffered Enter from before the review frame cannot confirm it.
            *drawn = screen.metrics.visible() && !event::poll(Duration::ZERO)?;
        }
        let wake = screen.wake().unwrap_or(screen.refresh);
        if !event::poll(wake.saturating_duration_since(Instant::now()))? {
            continue;
        }
        screen.dirty = true;
        let app = &mut screen.app;
        let event = event::read()?;
        if !matches!(event, Event::Key(_)) {
            app.pending_g = None;
        }
        if app.start_due()
            && matches!(
                event,
                Event::Mouse(_)
                    | Event::Key(KeyEvent {
                        code: KeyCode::Esc | KeyCode::Enter,
                        ..
                    })
            )
        {
            continue;
        }
        match event {
            Event::Key(key) => app.key(key)?,
            Event::Mouse(mouse) => screen.dirty = app.mouse(mouse, &screen.zones)?,
            Event::Paste(text) => app.paste(&text)?,
            Event::Resize(_, _) => {
                screen.resize(layout::Metrics::read()?)?;
                last = Canvas::default();
                term.renderer.clear(&mut io::stdout())?;
            }
            _ => {}
        }
    }
    if screen.app.timeline.is_some() {
        screen.app.scan.cancel_timeline()?;
    }
    Ok(())
}
