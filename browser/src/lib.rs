#![cfg(target_arch = "wasm32")]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::time::Duration;

mod event;
#[path = "../../src/model.rs"]
mod model;
#[cfg_attr(feature = "local", path = "local.rs")]
#[cfg_attr(not(feature = "local"), path = "sample.rs")]
mod session;
#[path = "../../src/tui.rs"]
mod tui;

mod cleanup {
    pub const COUNTDOWN: std::time::Duration = std::time::Duration::from_secs(3);
}

const SAMPLE: bool = !cfg!(feature = "local");

#[derive(Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Scanning,
    Ready,
    Refreshing,
    Updated,
}

pub enum TimelinePreview {
    Pending(u32),
    Ready(Option<Box<model::View>>),
}

#[derive(serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    Idle,
    Running {
        #[serde(default)]
        percent: u8,
    },
    Finished(Receipt),
}

#[derive(Clone, serde::Deserialize)]
pub struct Receipt {
    pub id: String,
    pub success: bool,
    pub message: String,
    #[serde(default)]
    pub detail: String,
}

#[derive(serde::Deserialize)]
pub struct Review {
    pub bytes: u64,
    pub kept: BTreeMap<u32, String>,
    pub protected: usize,
    pub removing: u64,
}

mod host {
    #[link(wasm_import_module = "host")]
    unsafe extern "C" {
        pub fn now() -> f64;
        pub fn unix() -> f64;
        pub fn stamp(seconds: f64, buffer: *mut u8);
        pub fn reduced() -> u32;
        pub fn pixels(x: usize, y: usize, w: usize, h: usize, buf: *const u8, iw: usize, ih: usize);
        pub fn sectors(x: usize, y: usize, w: usize, h: usize, buf: *const f32, count: usize);
        pub fn cells(ptr: *const u32, length: usize);
        pub fn error(ptr: *const u8, length: usize);
        #[cfg(feature = "local")]
        pub fn permit_start(deadline_ms: f64) -> u32;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct Instant(Duration);

impl Instant {
    fn now() -> Self {
        Self(Duration::from_secs_f64(unsafe { host::now() } / 1000.0))
    }

    fn elapsed(self) -> Duration {
        Self::now().saturating_duration_since(self)
    }

    fn saturating_duration_since(self, earlier: Self) -> Duration {
        self.0.saturating_sub(earlier.0)
    }

    fn ready_to_start(self) -> bool {
        if Self::now() < self {
            return false;
        }
        // A delayed worker wake must not substitute for a visible, post-deadline tick.
        #[cfg(feature = "local")]
        if unsafe { host::permit_start(self.0.as_secs_f64() * 1000.0) } == 0 {
            return false;
        }
        true
    }
}

impl std::ops::Add<Duration> for Instant {
    type Output = Self;

    fn add(self, rhs: Duration) -> Self {
        Self(self.0 + rhs)
    }
}

fn unix_seconds() -> u64 {
    unsafe { host::unix() as u64 }
}

fn localtime(seconds: u64) -> String {
    if seconds == 0 {
        return "Unknown".into();
    }
    let mut buffer = [0; 16];
    unsafe { host::stamp(seconds as f64, buffer.as_mut_ptr()) };
    String::from_utf8_lossy(&buffer).into_owned()
}

thread_local! {
    static COPY: RefCell<String> = const { RefCell::new(String::new()) };
    static PASTE: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn copy_text(text: &str) {
    COPY.with_borrow_mut(|s| {
        s.clear();
        s.push_str(text);
    });
}

#[unsafe(no_mangle)]
pub fn copy_len() -> usize {
    COPY.with_borrow(String::len)
}

#[unsafe(no_mangle)]
pub fn copy_ptr() -> *const u8 {
    COPY.with_borrow(|s| s.as_ptr())
}

#[unsafe(no_mangle)]
pub fn paste_buffer(size: usize) -> *mut u8 {
    PASTE.with_borrow_mut(|s| {
        s.resize(size, 0);
        s.as_mut_ptr()
    })
}
