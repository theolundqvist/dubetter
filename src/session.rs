pub(crate) mod cleanup;
mod collector;
mod preview;
mod timeline;
pub(crate) use preview::Preview;
pub(crate) use timeline::TimelinePreview;

use crate::model::{Entry, Query, View};
use crate::scan::{Scan, identity};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::fs::{self, DirBuilder, File};
use std::hash::{Hash, Hasher};
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_AGE: Duration = Duration::from_secs(900);
const IDLE: Duration = Duration::from_secs(3600);

#[derive(Serialize, Deserialize)]
enum Request {
    Open {
        relative: Vec<u8>,
        identity: (u64, u64),
    },
    View(Query),
    Browse(Query),
    Timeline(Query),
    CancelTimeline,
    Stage(Vec<Vec<u8>>),
    Hide,
    Settle(Vec<Vec<u8>>),
    Collect(Vec<u32>),
    Selected(Vec<u32>),
    Resolve(Vec<Vec<u8>>),
    Refresh,
    Status,
    Latest,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Scanning,
    Ready,
    Refreshing,
    Updated,
}

fn send(stream: &mut UnixStream, data: &impl Serialize) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(data)?;
    bytes.push(b'\n');
    stream.write_all(&bytes)
}

fn receive<T: DeserializeOwned>(input: &mut BufReader<UnixStream>) -> io::Result<T> {
    let mut bytes = Vec::new();
    if input.read_until(b'\n', &mut bytes)? == 0 {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "index disconnected",
        ));
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn worker_command() -> io::Result<Command> {
    #[cfg(target_os = "linux")]
    let executable = "/proc/self/exe";
    #[cfg(not(target_os = "linux"))]
    let executable = std::env::current_exe()?;
    Ok(Command::new(executable))
}

fn detached(command: &mut Command) -> io::Result<Child> {
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}

fn private_dir() -> io::Result<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    // Older clients must share the same index sockets, cleanup locks and receipts.
    let dir = PathBuf::from(format!("/tmp/diskbloom-{uid}"));
    match DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other("unsafe index socket directory"));
    }
    Ok(dir)
}

fn endpoint(dir: &Path, root: &Path, id: (u64, u64)) -> PathBuf {
    let mut key = DefaultHasher::new();
    const INDEX_PROTOCOL: &str = "0.14.0";
    (INDEX_PROTOCOL, root, id).hash(&mut key);
    dir.join(format!("{:016x}.sock", key.finish()))
}

fn rpc<T: DeserializeOwned>(input: &mut BufReader<UnixStream>, req: Request) -> io::Result<T> {
    send(input.get_mut(), &req)?;
    receive::<Result<T, String>>(input)?.map_err(io::Error::other)
}

pub struct Session {
    input: BufReader<UnixStream>,
    as_of: u64,
    root: PathBuf,
    identity: (u64, u64),
    relative: Vec<u8>,
    pending: Option<Vec<collector::Mark>>,
    shown: std::collections::HashMap<u32, crate::scan::Stamp>,
}

impl Session {
    fn connect(
        stream: UnixStream,
        root: &Path,
        worker: &Path,
        identity: (u64, u64),
    ) -> io::Result<Option<Self>> {
        let mut input = BufReader::new(stream);
        let relative = root
            .strip_prefix(worker)
            .map_err(io::Error::other)?
            .as_os_str()
            .as_bytes();
        let Some(as_of) = rpc(
            &mut input,
            Request::Open {
                relative: relative.to_vec(),
                identity,
            },
        )?
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            input,
            as_of,
            root: root.to_owned(),
            identity,
            relative: relative.to_vec(),
            pending: None,
            shown: Default::default(),
        }))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn open(root: &Path, start: bool, fresh: bool) -> io::Result<Option<Self>> {
        let dir = private_dir()?;
        let lock = File::open(&dir)?;
        lock.lock()?;
        let id = identity(root)?;
        for path in root.ancestors() {
            if fresh && root != path {
                break;
            }
            let path_id = if path == root { id } else { identity(path)? };
            if path_id.0 != id.0 {
                break;
            }
            let socket = endpoint(&dir, path, path_id);
            let stream = match UnixStream::connect(&socket) {
                Ok(stream) => stream,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => {
                    fs::remove_file(socket)?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            if let Some(mut session) = Self::connect(stream, root, path, id)? {
                drop(lock);
                if fresh {
                    session.refresh()?;
                }
                return Ok(Some(session));
            }
        }
        if !start {
            return Ok(None);
        }
        let socket = endpoint(&dir, root, id);
        let listener = UnixListener::bind(&socket)?;
        let stream = UnixStream::connect(&socket)?;
        let mut command = worker_command()?;
        command
            .arg("--worker")
            .arg(root)
            .current_dir("/")
            .stdin(Stdio::from(OwnedFd::from(listener)))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        detached(&mut command)?;
        drop(lock);
        let session = Self::connect(stream, root, root, id)?
            .ok_or_else(|| io::Error::other("directory changed while opening index"))?;
        Ok(Some(session))
    }

    fn call<T: DeserializeOwned>(&mut self, req: Request) -> io::Result<T> {
        rpc(&mut self.input, req)
    }

    fn worker_root(&self) -> &Path {
        let path = Path::new(std::ffi::OsStr::from_bytes(&self.relative));
        self.root
            .ancestors()
            .nth(path.components().count())
            .unwrap()
    }

    pub fn space(&self) -> io::Result<(u64, u64)> {
        crate::scan::CheckedRoot::open(&self.root, self.identity)?.space()
    }

    pub fn view(&mut self, query: &Query) -> io::Result<Option<View>> {
        self.read_view(Request::Browse(query.clone()))
    }

    pub fn indexed_view(&mut self, query: &Query) -> io::Result<Option<View>> {
        self.read_view(Request::View(query.clone()))
    }

    fn read_view(&mut self, request: Request) -> io::Result<Option<View>> {
        let mut view: Option<View> = self.call(request)?;
        if let Some(view) = &mut view {
            (view.capacity, view.available) = self.space()?;
        }
        Ok(view)
    }

    pub fn collect(&mut self, ids: Vec<u32>) -> io::Result<Vec<Entry>> {
        self.call(Request::Collect(ids))
    }

    pub fn reveal(&mut self, id: u32) -> io::Result<()> {
        let (_, path) = self
            .selected(vec![id])?
            .pop()
            .ok_or_else(|| io::Error::other("Item no longer in this map"))?;
        crate::scan::CheckedRoot::open(&self.root, self.identity)?.stamp(&path)?;
        let item = if path.is_empty() {
            self.root.clone()
        } else {
            self.root.join(std::ffi::OsStr::from_bytes(&path))
        };
        crate::desktop::reveal(&item)
    }

    pub fn copy_paths(&mut self, ids: Vec<u32>) -> io::Result<&'static str> {
        let entries = self.selected(ids)?;
        let mut text = Vec::new();
        for (_, path) in entries {
            if !text.is_empty() {
                text.push(b'\n');
            }
            text.extend_from_slice(self.root.as_os_str().as_bytes());
            if !path.is_empty() {
                if text.last() != Some(&b'/') {
                    text.push(b'/');
                }
                text.extend_from_slice(&path);
            }
        }
        crate::desktop::copy(&text)
    }

    pub fn refresh(&mut self) -> io::Result<State> {
        self.call(Request::Refresh)
    }

    pub fn status(&mut self) -> io::Result<State> {
        let state = self.call(Request::Status)?;
        if matches!(state, State::Ready | State::Updated) && self.renewal_pending()? {
            return Ok(State::Refreshing);
        }
        Ok(state)
    }

    pub fn as_of(&self) -> u64 {
        self.as_of
    }

    pub fn latest(&mut self) -> io::Result<State> {
        let (state, as_of) = self.call(Request::Latest)?;
        self.as_of = as_of;
        if state != State::Scanning {
            self.pending = None;
            self.shown.clear();
        }
        Ok(state)
    }
}

struct Store {
    root: PathBuf,
    current: Arc<Scan>,
    next: Option<Arc<Scan>>,
    previews: preview::Previews,
    idle: Instant,
}

impl Store {
    fn promote(&mut self) {
        if self.next.as_ref().is_some_and(|s| s.complete()) {
            self.current = self.next.take().unwrap();
        }
    }

    fn refresh(&mut self) -> io::Result<()> {
        if self.next.is_none() && self.current.complete() {
            if self.current.scope(&[], identity(&self.root)?).is_none() {
                return Err(io::Error::other("scan root replaced; reopen DuBetter"));
            }
            let next = Arc::new(Scan::start(self.root.clone())?);
            self.previews.register(&next);
            self.next = Some(next);
        }
        Ok(())
    }

    fn state(&self, scan: &Arc<Scan>) -> State {
        if !Arc::ptr_eq(scan, &self.current) {
            State::Updated
        } else if self.next.is_some() {
            State::Refreshing
        } else if !scan.complete() {
            State::Scanning
        } else {
            State::Ready
        }
    }
}

fn reply<T: Serialize>(stream: &mut UnixStream, result: io::Result<T>) -> io::Result<()> {
    send(stream, &result.map_err(|e| e.to_string()))
}

fn serve(stream: UnixStream, shared: &Mutex<Store>) -> io::Result<()> {
    let mut input = BufReader::new(stream);
    let Request::Open { relative, identity } = receive(&mut input)? else {
        return Err(io::Error::other("missing index scope"));
    };
    let mut scan = {
        let mut store = shared.lock().unwrap();
        store.promote();
        store.current.clone()
    };
    let Some(mut scope) = scan.scope(&relative, identity) else {
        return reply(input.get_mut(), Ok(None::<u64>));
    };
    let mut staged = None;
    let mut handoff = None;
    let mut timeline = None;
    // Keep the cutoff stable while paging or extending a selection.
    let mut as_of = unix_time();
    reply(input.get_mut(), Ok(Some(as_of)))?;
    loop {
        let req = receive(&mut input)?;
        let out = input.get_mut();
        match req {
            Request::Open { .. } => return Err(io::Error::other("already opened")),
            Request::View(mut q) => {
                q.as_of = as_of;
                reply(out, Ok(scan.scoped_view(scope, &mut q)))?;
            }
            Request::Browse(mut q) => {
                q.as_of = as_of;
                reply(
                    out,
                    Ok(timeline::browse(
                        timeline.as_ref(),
                        scan.visible(),
                        scope,
                        &mut q,
                    )),
                )?;
            }
            Request::Timeline(mut q) => {
                q.as_of = as_of;
                reply(out, timeline::poll(&mut timeline, scan.visible(), scope, q))?;
            }
            Request::CancelTimeline => {
                timeline = None;
                reply(out, Ok(()))?;
            }
            Request::Stage(mut paths) => {
                if staged.is_some() || handoff.is_some() || paths.is_empty() {
                    return reply::<()>(out, Err(io::Error::other("Invalid cleanup selection")));
                }
                for path in &mut paths {
                    if path
                        .split(|&b| b == b'/')
                        .any(|p| p.is_empty() || p == b"." || p == b"..")
                    {
                        return reply::<()>(out, Err(io::Error::other("Invalid cleanup path")));
                    }
                    if !relative.is_empty() {
                        path.splice(..0, relative.iter().chain(b"/").copied());
                    }
                }
                staged = Some(paths);
                reply(out, Ok(()))?;
            }
            Request::Hide => {
                let Some(paths) = staged.take() else {
                    return reply::<()>(out, Err(io::Error::other("No reviewed cleanup")));
                };
                handoff = Some(preview::Handoff::begin(shared, paths));
                reply(out, Ok(()))?;
            }
            Request::Settle(mut removed) => {
                let Some(job) = handoff.take() else {
                    return reply::<()>(out, Err(io::Error::other("No active cleanup")));
                };
                if !relative.is_empty() {
                    for path in &mut removed {
                        path.splice(..0, relative.iter().chain(b"/").copied());
                    }
                }
                job.finish(removed);
                reply(out, Ok(()))?;
            }
            Request::Collect(mut ids) => {
                reply(out, Ok(scan.visible().scoped_collect(scope, &mut ids)))?
            }
            Request::Selected(ids) => reply(out, Ok(scan.selected(scope, ids)))?,
            Request::Resolve(paths) => reply(out, Ok(scan.resolve(scope, &paths)))?,
            Request::Status | Request::Refresh | Request::Latest => {
                let state = (|| {
                    let mut store = shared.lock().unwrap();
                    store.promote();
                    if matches!(req, Request::Refresh) && Arc::ptr_eq(&scan, &store.current) {
                        store.refresh()?;
                    }
                    if matches!(req, Request::Latest) && !Arc::ptr_eq(&scan, &store.current) {
                        scope = store
                            .current
                            .scope(&relative, identity)
                            .ok_or_else(|| io::Error::other("folder no longer indexed"))?;
                        timeline = None;
                        scan = store.current.clone();
                        as_of = unix_time();
                    }
                    Ok(store.state(&scan))
                })();
                if matches!(req, Request::Latest) {
                    reply(out, state.map(|state| (state, as_of)))?;
                } else {
                    reply(out, state)?;
                }
            }
        }
    }
}

pub fn worker(root: PathBuf, listener: UnixListener) -> io::Result<()> {
    let socket = listener
        .local_addr()?
        .as_pathname()
        .ok_or_else(|| io::Error::other("missing index socket"))?
        .to_owned();
    let current = Arc::new(Scan::start(root.clone())?);
    let mut previews = preview::Previews::default();
    previews.register(&current);
    let store = Arc::new(Mutex::new(Store {
        current,
        root,
        next: None,
        previews,
        idle: Instant::now(),
    }));
    let mut fd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        match unsafe { libc::poll(&mut fd, 1, 30_000) } {
            -1 => {
                let e = io::Error::last_os_error();
                if e.kind() != ErrorKind::Interrupted {
                    return Err(e);
                }
            }
            0 => {
                let mut state = store.lock().unwrap();
                state.promote();
                if Arc::strong_count(&store) == 1
                    && state.next.is_none()
                    && state.current.complete()
                    && state.idle.elapsed() >= IDLE
                {
                    drop(state);
                    let lock = File::open(socket.parent().unwrap())?;
                    lock.lock()?;
                    if unsafe { libc::poll(&mut fd, 1, 0) } == 0 {
                        fs::remove_file(socket)?;
                        return Ok(());
                    }
                }
            }
            _ => {
                let (stream, _) = listener.accept()?;
                let store = store.clone();
                std::thread::Builder::new().spawn(move || {
                    let _ = serve(stream, &store);
                    store.lock().unwrap().idle = Instant::now();
                })?;
            }
        }
    }
}

pub fn stale(view: &View) -> bool {
    !view.scanning && unix_time().saturating_sub(view.started_at) >= MAX_AGE.as_secs()
}

pub fn unix_time() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
