use super::{Request, Session, State};
use crate::model::Entry;
use crate::scan::{CheckedRoot, Stamp};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::hash::{DefaultHasher, Hasher};
use std::io::{self, ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const LIMIT: usize = 500;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Mark {
    path: Vec<u8>,
    stamp: Stamp,
}

impl Mark {
    fn relative(&self) -> &Path {
        Path::new(OsStr::from_bytes(&self.path))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    root: Vec<u8>,
    marks: Vec<Mark>,
    /// Approved items a cleanup is still removing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deleting: Vec<Mark>,
}

impl Saved {
    /// Returns whatever a cleanup left behind to the collector.
    fn reclaim(&mut self) {
        for mark in std::mem::take(&mut self.deleting) {
            if self.marks.len() < LIMIT
                && !self
                    .marks
                    .iter()
                    .any(|m| mark.relative().starts_with(m.relative()))
            {
                self.marks
                    .retain(|m| !m.relative().starts_with(mark.relative()));
                self.marks.push(mark);
            }
        }
    }
}

struct StateFile {
    dir: File,
    path: PathBuf,
}

fn changed() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidInput,
        "collector changed; reload and review it",
    )
}

impl StateFile {
    fn open(root: &Path, write: bool) -> io::Result<Option<Self>> {
        let base = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| std::env::home_dir().map(|home| home.join(".local/state")))
            .ok_or_else(|| io::Error::other("no user state directory"))?;
        // This directory also locks the collector across versions.
        let path = base.join("diskbloom");
        if write {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&path)?;
        }
        let dir = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&path)
        {
            Err(e) if !write && e.kind() == ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let meta = dir.metadata()?;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o700 {
            return Err(io::Error::other("unsafe collector directory"));
        }
        if write {
            dir.lock()?;
        }
        let mut key = DefaultHasher::new();
        key.write(root.as_os_str().as_bytes());
        Ok(Some(Self {
            dir,
            path: path.join(format!("{:016x}.json", key.finish())),
        }))
    }

    fn read(&self, root: &Path) -> io::Result<Saved> {
        let root = root.as_os_str().as_bytes();
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
        {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(Saved {
                    root: root.to_vec(),
                    marks: Vec::new(),
                    deleting: Vec::new(),
                });
            }
            result => result?,
        };
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o7777 != 0o600
            || meta.nlink() != 1
        {
            return Err(io::Error::other("unsafe collector file"));
        }
        let saved: Saved = serde_json::from_reader(io::BufReader::new(file))?;
        if saved.root != root || saved.marks.len() > LIMIT || saved.deleting.len() > LIMIT {
            return Err(io::Error::new(ErrorKind::InvalidData, "invalid collector"));
        }
        Ok(saved)
    }

    fn write(&self, saved: &Saved) -> io::Result<()> {
        let tmp = self
            .path
            .with_extension(format!("{}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        let result = (|| {
            file.write_all(&serde_json::to_vec(saved)?)?;
            file.sync_all()?;
            fs::rename(&tmp, &self.path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result?;
        self.dir.sync_all()
    }
}

impl Session {
    /// Items belong to a cleanup only while its lock is held, even if it was interrupted.
    fn read_saved(&self, file: &StateFile) -> io::Result<Saved> {
        let mut saved = file.read(&self.root)?;
        if !saved.deleting.is_empty()
            && !matches!(
                self.cleanup_status()?,
                super::cleanup::Status::Running { .. }
            )
        {
            saved.reclaim();
        }
        Ok(saved)
    }

    fn read_marks(&self) -> io::Result<Vec<Mark>> {
        match StateFile::open(&self.root, false)? {
            Some(file) => Ok(self.read_saved(&file)?.marks),
            None => Ok(Vec::new()),
        }
    }

    pub(crate) fn begin_cleanup(
        &mut self,
        ids: &[u32],
        paths: &[Vec<u8>],
        interrupted: bool,
    ) -> io::Result<()> {
        let file = StateFile::open(&self.root, true)?.unwrap();
        let mut saved = file.read(&self.root)?;
        if interrupted && !saved.deleting.is_empty() {
            saved.reclaim();
            file.write(&saved)?;
        }
        self.check_saved(ids)?;
        let (deleting, marks): (Vec<_>, Vec<_>) = saved
            .marks
            .into_iter()
            .partition(|m| paths.contains(&m.path));
        if deleting.len() != paths.len() {
            return Err(changed());
        }
        saved.deleting.extend(deleting);
        saved.marks = marks;
        file.write(&saved)
    }

    pub(crate) fn finish_cleanup(
        &mut self,
        paths: &[Vec<u8>],
        removed: &[Vec<u8>],
    ) -> io::Result<()> {
        let file = StateFile::open(&self.root, true)?.unwrap();
        let mut saved = file.read(&self.root)?;
        let (done, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut saved.deleting)
            .into_iter()
            .partition(|m| paths.contains(&m.path));
        saved.deleting = done;
        saved.deleting.retain(|m| !removed.contains(&m.path));
        saved.reclaim();
        saved.deleting = waiting;
        file.write(&saved)
    }

    pub(super) fn selected(&mut self, ids: Vec<u32>) -> io::Result<Vec<(Entry, Vec<u8>)>> {
        self.call::<Option<_>>(Request::Selected(ids))?
            .ok_or_else(changed)
    }

    pub fn resolve(&mut self, paths: Vec<Vec<u8>>) -> io::Result<Vec<Option<u32>>> {
        self.call(Request::Resolve(paths))
    }

    fn restore(&mut self, marks: Vec<Mark>) -> io::Result<(Vec<Entry>, Vec<Mark>)> {
        if marks.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let scanning = self.status()? == State::Scanning;
        let ids = self.resolve(marks.iter().map(|m| m.path.clone()).collect())?;
        let root = CheckedRoot::open(&self.root, self.identity)?;
        let mut resolved = HashMap::new();
        let mut visible = Vec::new();
        let mut pending = Vec::new();
        for (mark, id) in marks.into_iter().zip(ids) {
            if !root
                .stamp(&mark.path)
                .is_ok_and(|stamp| stamp == mark.stamp)
            {
                continue;
            }
            if let Some(id) = id {
                resolved.insert(id, mark);
                visible.push(id);
            } else if scanning {
                pending.push(mark);
            }
        }
        let mut entries = self.collect(visible)?;
        entries.retain(|entry| {
            let Some(mark) = resolved.remove(&entry.id) else {
                return false;
            };
            if mark.stamp.is_dir() != entry.dir {
                return false;
            }
            self.shown.insert(entry.id, mark.stamp);
            true
        });
        pending.extend(resolved.into_values());
        Ok((entries, pending))
    }

    pub fn saved(&mut self) -> io::Result<Vec<Entry>> {
        let marks = self.read_marks()?;
        self.shown.clear();
        let (entries, pending) = self.restore(marks)?;
        self.pending = Some(pending);
        Ok(entries)
    }

    pub fn save(&mut self, ids: Vec<u32>) -> io::Result<Vec<Entry>> {
        self.update_marks(ids, true)
    }

    pub fn save_visible(&mut self, ids: Vec<u32>) -> io::Result<Vec<Entry>> {
        self.update_marks(ids, false)
    }

    fn update_marks(&mut self, mut ids: Vec<u32>, clear: bool) -> io::Result<Vec<Entry>> {
        if ids.len() > LIMIT {
            return Err(changed());
        }
        let file = StateFile::open(&self.root, true)?.unwrap();
        let mut saved = self.read_saved(&file)?;
        if clear && ids.is_empty() {
            saved.marks.clear();
            file.write(&saved)?;
            self.pending = Some(Vec::new());
            self.shown.clear();
            return Ok(Vec::new());
        }
        let mut pending = Vec::new();
        if let Some(seen) = &self.pending {
            let hidden = seen
                .iter()
                .filter(|m| saved.marks.contains(m))
                .cloned()
                .collect();
            let (found, unresolved) = self.restore(hidden)?;
            ids.extend(found.into_iter().map(|entry| entry.id));
            pending = unresolved;
        } else if !saved.marks.is_empty() && self.status()? == State::Scanning {
            pending = self.restore(saved.marks.clone())?.1;
        }
        let selected = self.selected(ids)?;
        let root = CheckedRoot::open(&self.root, self.identity)?;
        let mut entries = Vec::with_capacity(selected.len());
        let mut marks = Vec::with_capacity(selected.len() + pending.len());
        for (entry, path) in selected {
            let stamp = root.stamp(&path).map_err(|_| changed())?;
            if stamp.is_dir() != entry.dir
                || self.shown.get(&entry.id).is_some_and(|old| old != &stamp)
            {
                return Err(changed());
            }
            entries.push(entry);
            marks.push(Mark { path, stamp });
        }
        pending.retain(|p| !marks.iter().any(|m| p.relative().starts_with(m.relative())));
        if marks.len() + pending.len() + saved.deleting.len() > LIMIT {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "500 paths max, including the running cleanup",
            ));
        }
        marks.extend(pending);
        saved.marks = marks;
        file.write(&saved)?;
        self.pending = Some(saved.marks.split_off(entries.len()));
        self.shown.clear();
        self.shown.extend(
            entries
                .iter()
                .zip(saved.marks)
                .map(|(e, m)| (e.id, m.stamp)),
        );
        Ok(entries)
    }

    pub fn check_saved(&mut self, ids: &[u32]) -> io::Result<Vec<Entry>> {
        if ids.is_empty()
            || ids.len() > LIMIT
            || ids.contains(&0)
            || self.status()? == State::Scanning
        {
            return Err(changed());
        }
        let root = CheckedRoot::open(&self.root, self.identity)?;
        let mut marks = self.read_marks()?;
        marks.retain(|m| root.stamp(&m.path).is_ok_and(|stamp| stamp == m.stamp));
        if marks.len() != ids.len() {
            return Err(changed());
        }
        let selected = self.selected(ids.to_vec())?;
        if selected.len() != ids.len() {
            return Err(changed());
        }
        let mut entries = Vec::with_capacity(ids.len());
        let mut expected: HashMap<_, _> = marks.into_iter().map(|m| (m.path, m.stamp)).collect();
        for (entry, path) in selected {
            let stamp = expected.remove(&path).ok_or_else(changed)?;
            if entry.dir != stamp.is_dir()
                || entry.path.contains('\\')
                || self
                    .root
                    .join(OsStr::from_bytes(&path))
                    .as_os_str()
                    .as_bytes()
                    != entry.path.as_bytes()
                || root.stamp(&path)? != stamp
                || self.shown.get(&entry.id).is_some_and(|old| old != &stamp)
            {
                return Err(changed());
            }
            self.shown.insert(entry.id, stamp);
            entries.push(entry);
        }
        Ok(entries)
    }
}
