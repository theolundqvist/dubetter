use super::{Request, Session, State, private_dir, receive, reply, send};
use crate::cleanup::{self, COUNTDOWN, Review, nonce};
use crate::model::Entry;
use crate::scan::Stamp;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufReader, ErrorKind, Seek, Write};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

#[derive(Serialize, Deserialize)]
struct Selection {
    root: (u64, u64),
    entries: Vec<(Stamp, Entry)>,
}

#[derive(Serialize, Deserialize, PartialEq)]
enum Action {
    Confirm,
    Start,
}

pub(crate) struct Preparation {
    channel: UnixStream,
    ready: Receiver<io::Result<Plan>>,
    pending: bool,
}

pub(crate) struct Plan {
    channel: BufReader<UnixStream>,
    pub review: Review,
    pub expires: Instant,
    pub deadline: Option<Instant>,
}

impl Preparation {
    pub fn start(scan: &mut Session, ids: &[u32]) -> io::Result<Self> {
        let entries = scan.check_saved(ids)?;
        let selection = Selection {
            root: scan.identity,
            entries: entries
                .into_iter()
                .map(|e| (scan.shown[&e.id].clone(), e))
                .collect(),
        };
        let peer = scan.input.get_ref().peer_addr()?;
        let index = UnixStream::connect(
            peer.as_pathname()
                .ok_or_else(|| io::Error::other("Missing index socket"))?,
        )?;
        let (channel, child) = UnixStream::pair()?;
        let mut command = super::worker_command()?;
        command
            .arg("--cleanup-worker")
            .arg(&scan.root)
            .arg(scan.worker_root())
            .stdin(Stdio::from(OwnedFd::from(child)))
            .stdout(Stdio::from(OwnedFd::from(index)))
            .stderr(Stdio::null());
        let mut process = super::detached(&mut command)?;
        let (tx, ready) = mpsc::sync_channel(1);
        let mut input = BufReader::new(channel.try_clone()?);
        std::thread::Builder::new().spawn(move || {
            let result = (|| {
                send(input.get_mut(), &selection)?;
                let review =
                    receive::<Result<Review, String>>(&mut input)?.map_err(io::Error::other)?;
                Ok(Plan {
                    channel: input,
                    review,
                    expires: Instant::now() + cleanup::VALIDITY,
                    deadline: None,
                })
            })();
            let _ = tx.send(result);
            let _ = process.wait();
        })?;
        Ok(Self {
            channel,
            ready,
            pending: true,
        })
    }

    pub fn try_ready(&mut self) -> io::Result<Option<Plan>> {
        match self.ready.try_recv() {
            Ok(result) => {
                self.pending = false;
                result.map(Some)
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(io::Error::other("Cleanup worker disconnected")),
        }
    }
}

impl Drop for Preparation {
    fn drop(&mut self) {
        if self.pending {
            let _ = self.channel.shutdown(Shutdown::Both);
        }
    }
}

fn action(channel: &mut BufReader<UnixStream>, action: Action) -> io::Result<()> {
    send(channel.get_mut(), &action)?;
    receive::<Result<(), String>>(channel)?.map_err(io::Error::other)
}

impl Plan {
    pub fn confirm(&mut self) -> io::Result<Instant> {
        action(&mut self.channel, Action::Confirm)?;
        let start = Instant::now();
        self.deadline = Some(start + COUNTDOWN);
        Ok(start)
    }

    pub fn start(mut self) -> io::Result<()> {
        let now = Instant::now();
        if self.deadline.is_none_or(|at| now < at) || now >= self.expires {
            return Err(io::Error::other("Review expired or countdown incomplete"));
        }
        action(&mut self.channel, Action::Start)
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Receipt {
    pub id: String,
    pub success: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Status {
    Idle,
    Running,
    Finished(Receipt),
}

fn busy() -> io::Error {
    io::Error::other("Cleanup already in progress")
}

impl Session {
    fn job_file(&self, extension: &str, create: bool) -> io::Result<File> {
        let mut key = DefaultHasher::new();
        (
            &self.root,
            self.identity,
            std::env::var_os("XDG_STATE_HOME"),
        )
            .hash(&mut key);
        let path = private_dir()?.join(format!("{:016x}.{extension}", key.finish()));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o777 != 0o600
            || meta.nlink() != 1
        {
            return Err(io::Error::other("Unsafe cleanup state"));
        }
        Ok(file)
    }

    pub(super) fn renewal_pending(&self) -> io::Result<bool> {
        let file = match self.job_file("renewal", false) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            result => result?,
        };
        match file.try_lock() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    fn rebuild(&mut self) -> io::Result<Option<File>> {
        if self.latest()? == State::Refreshing {
            // Keep clients on their pinned map until a pass started after removal.
            let pending = self.job_file("renewal", true)?;
            pending.lock_shared()?;
            return Ok(Some(pending));
        }
        self.refresh()?;
        Ok(None)
    }

    pub fn cleanup_status(&self) -> io::Result<Status> {
        let file = match self.job_file("cleanup", false) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Status::Idle),
            result => result?,
        };
        match file.try_lock_shared() {
            Err(TryLockError::WouldBlock) => return Ok(Status::Running),
            Err(TryLockError::Error(e)) => return Err(e),
            Ok(()) => {}
        }
        if file.metadata()?.len() == 0 {
            return Ok(Status::Idle);
        }
        Ok(Status::Finished(serde_json::from_reader(BufReader::new(
            file,
        ))?))
    }

    pub fn ack_cleanup(&self, id: &str) -> io::Result<()> {
        let file = self.job_file("cleanup", false)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(()),
            Err(TryLockError::Error(e)) => return Err(e),
        }
        if file.metadata()?.len() > 0
            && serde_json::from_reader::<_, Receipt>(BufReader::new(&file))?.id == id
        {
            file.set_len(0)?;
        }
        Ok(())
    }
}

fn record(file: &mut File, receipt: &Receipt) -> io::Result<()> {
    let data = serde_json::to_vec(receipt)?;
    file.rewind()?;
    file.write_all(&data)?;
    file.set_len(data.len() as u64)
}

fn prepare(scan: &mut Session, selected: Selection) -> io::Result<cleanup::Plan> {
    let visible: HashMap<_, _> = selected
        .entries
        .iter()
        .map(|(stamp, entry)| (entry.path.as_str(), (entry, stamp)))
        .collect();
    let ids: Vec<_> = scan.saved()?.into_iter().map(|e| e.id).collect();
    let entries = scan.check_saved(&ids)?;
    if entries.len() != visible.len() {
        return Err(io::Error::other("Collector changed; review again"));
    }
    let mut checked = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(&(indexed, stamp)) = visible.get(entry.path.as_str()) else {
            return Err(io::Error::other("Collector changed; review again"));
        };
        if scan.shown.get(&entry.id) != Some(stamp) {
            return Err(io::Error::other("Collector changed; review again"));
        }
        checked.push((entry, indexed));
    }
    let plan = cleanup::Plan::prepare(scan.root(), checked)?;
    scan.call::<()>(Request::Stage(plan.projection(scan.root())))?;
    Ok(plan)
}

pub(crate) fn worker(
    root: PathBuf,
    worker: PathBuf,
    control: UnixStream,
    index: UnixStream,
) -> io::Result<()> {
    if control.peer_addr()?.as_pathname().is_some() || index.peer_addr()?.as_pathname().is_none() {
        return Err(io::Error::other("Missing private cleanup connection"));
    }
    let mut input = BufReader::new(control);
    let selected: Selection = receive(&mut input)?;
    let Some(mut scan) = Session::connect(index, &root, &worker, selected.root)? else {
        return reply::<()>(
            input.get_mut(),
            Err(io::Error::other("Folder no longer indexed")),
        );
    };
    let mut plan = match prepare(&mut scan, selected) {
        Ok(plan) => plan,
        Err(e) => return reply::<()>(input.get_mut(), Err(e)),
    };
    reply(input.get_mut(), Ok(&plan.review))?;
    for expected in [Action::Confirm, Action::Start] {
        input
            .get_mut()
            .set_read_timeout(Some(plan.expires.saturating_duration_since(Instant::now())))?;
        if receive::<Action>(&mut input)? != expected || Instant::now() >= plan.expires {
            return reply::<()>(input.get_mut(), Err(io::Error::other("Review expired")));
        }
        if expected == Action::Confirm {
            plan.confirm(Instant::now());
            reply(input.get_mut(), Ok(()))?;
        }
    }
    let mut file = scan.job_file("cleanup", true)?;
    if let Err(e) = file.try_lock() {
        return reply::<()>(
            input.get_mut(),
            Err(match e {
                TryLockError::WouldBlock => busy(),
                TryLockError::Error(e) => e,
            }),
        );
    }
    let mut receipt = Receipt {
        id: nonce()?,
        success: false,
        message: "Cleanup interrupted · check the selection".into(),
        detail: "Some files may already be gone. Review the remaining paths before deleting again."
            .into(),
    };
    record(&mut file, &receipt)?;
    if let Err(e) = plan.begin(&mut scan) {
        file.set_len(0)?;
        return reply::<()>(input.get_mut(), Err(e));
    }
    if let Err(e) = scan.call::<()>(Request::Hide) {
        file.set_len(0)?;
        return reply::<()>(input.get_mut(), Err(e));
    }
    // Only the explicit Start message commits the job; the UI may exit after this point.
    let _ = reply(input.get_mut(), Ok(()));
    drop(input);
    let outcome = plan.execute(&mut scan);
    receipt.success = outcome.success;
    receipt.message = outcome.message;
    receipt.detail = outcome.detail;
    let mut renewal = None;
    let refresh = scan
        .call::<()>(Request::Settle(outcome.removed))
        .and_then(|()| scan.rebuild());
    match refresh {
        Ok(pending) => renewal = pending,
        Err(e) => {
            receipt.success = false;
            receipt.message.push_str(" · Map out of date");
            receipt
                .detail
                .push_str(&format!("\nCould not refresh the map: {e}"));
        }
    }
    record(&mut file, &receipt)?;
    drop(file);
    if let Some(_pending) = renewal {
        while scan.latest()? == State::Refreshing {
            std::thread::sleep(Duration::from_millis(200));
        }
        scan.refresh()?;
    }
    Ok(())
}
