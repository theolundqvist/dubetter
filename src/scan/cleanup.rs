use super::os::{self, Directory, Mount};
use crate::{model::Entry, session::Session};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(crate) const COUNTDOWN: Duration = Duration::from_secs(3);
pub(crate) const VALIDITY: Duration = Duration::from_secs(600);

pub(crate) fn nonce() -> io::Result<String> {
    let mut bytes = [0; 24];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub(crate) struct Outcome {
    pub removed: Vec<Vec<u8>>,
    pub success: bool,
    pub message: String,
    pub detail: String,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Review {
    pub bytes: u64,
    pub removing: u64,
    pub protected: usize,
    pub kept: std::collections::BTreeMap<u32, String>,
}

pub(crate) struct Plan {
    ids: Vec<u32>,
    targets: Vec<Target>,
    mount: Mount,
    pub review: Review,
    pub expires: Instant,
    pub deadline: Option<Instant>,
    approved: (i64, i64),
}

struct Target {
    parent: u64,
    inode: u64,
    entry: Entry,
    name: CString,
}

fn changed() -> io::Error {
    io::Error::other("The selection changed during review. Press D to review again.")
}

fn protected(path: &Path) -> bool {
    let home = std::env::var_os("HOME");
    let homes = ["/home", "/Users"];
    let system = [
        "/bin",
        "/boot",
        "/dev",
        "/etc",
        "/lib",
        "/lib64",
        "/proc",
        "/run",
        "/sbin",
        "/sys",
        "/usr",
        "/var/lib",
        "/var/db",
        "/System",
        "/Library",
        "/private/etc",
        "/private/var/db",
    ];
    path.parent()
        .is_none_or(|p| p == Path::new("/") || homes.iter().any(|h| p == Path::new(h)))
        || system.iter().any(|dir| path.starts_with(dir))
        || home.as_deref().is_some_and(|h| {
            let home = Path::new(h);
            home.starts_with(path)
                || [".ssh", ".gnupg", ".aws"]
                    .iter()
                    .any(|p| path.starts_with(home.join(p)))
                || [".config", "Library", ".local"]
                    .iter()
                    .any(|p| path == home.join(p))
        })
        || std::env::current_dir().is_ok_and(|cwd| cwd.starts_with(path))
}

fn protection(s: &os::Inspection, mount: Mount) -> Option<String> {
    if s.meta.mount != mount {
        return Some("The selection crosses a mount point.".into());
    }
    if s.owner != unsafe { libc::geteuid() } {
        return Some(format!(
            "This item belongs to another user (UID {}).",
            s.owner
        ));
    }
    let kind = match s.stamp.kind {
        libc::S_IFDIR | libc::S_IFREG | libc::S_IFLNK => return None,
        libc::S_IFSOCK => "Unix socket",
        libc::S_IFIFO => "named pipe",
        libc::S_IFCHR => "character device",
        libc::S_IFBLK => "block device",
        _ => "special file",
    };
    Some(format!("This {kind} is protected."))
}

struct Walk<'a> {
    root: &'a Path,
    mount: Mount,
    approved: (i64, i64),
    path: PathBuf,
    entries: u64,
    bytes: u64,
    removed: Vec<Vec<u8>>,
    kept: usize,
    failed: usize,
    detail: String,
    /// Removing one hard link updates the change time of the others.
    unlinked: HashSet<u64>,
    total: u64,
    percent: u8,
    progress: &'a File,
}

impl Walk<'_> {
    fn keep(&mut self, reason: &str) {
        self.kept += 1;
        if self.kept <= 5 {
            let path = super::display(self.path.as_os_str().as_bytes());
            self.detail.push_str(&format!("{path}\n{reason}\n"));
        }
    }

    fn fail(&mut self, reason: &str) {
        self.failed += 1;
        self.keep(reason);
    }

    fn retire(&mut self, path: &Path) {
        let relative = path.strip_prefix(self.root).unwrap();
        self.removed.push(relative.as_os_str().as_bytes().to_vec());
    }

    /// Returns whether the item is gone. A failure never stops its siblings.
    fn remove(
        &mut self,
        parent: &OwnedFd,
        name: &CStr,
        inode: Option<u64>,
        touched: bool,
        depth: usize,
    ) -> bool {
        self.path.push(OsStr::from_bytes(name.to_bytes()));
        let gone = self
            .try_remove(parent, name, inode, touched, depth)
            .unwrap_or_else(|error| {
                let gone = error.raw_os_error() == Some(libc::ENOENT);
                if !gone {
                    self.fail(&reason(&error));
                }
                gone
            });
        self.path.pop();
        gone
    }

    fn try_remove(
        &mut self,
        parent: &OwnedFd,
        name: &CStr,
        inode: Option<u64>,
        touched: bool,
        depth: usize,
    ) -> io::Result<bool> {
        let item = os::inspect::<true>(parent.as_raw_fd(), name)?;
        if inode.is_some_and(|inode| inode != item.meta.inode) {
            return Err(changed());
        }
        if let Some(reason) = protection(&item, self.mount) {
            self.keep(&reason);
            return Ok(false);
        }
        // A moved file keeps its creation time, but moving it updates its change time and the folder.
        let late = item.stamp.created > self.approved || (touched && item.changed > self.approved);
        if late && !self.unlinked.contains(&item.meta.inode) {
            self.fail("Added after you confirmed.");
            return Ok(false);
        }
        let mut names = Vec::new();
        if item.meta.dir {
            if depth > 256 {
                return Err(io::Error::other("Folder too deep to remove safely"));
            }
            let fd = os::child(parent, name, self.mount, item.meta.inode)?;
            os::make_writable(&fd)?;
            // Finish reading first: unlinking during readdir can skip entries.
            let mut reader = Directory::from_fd(fd.try_clone()?)?;
            while let Some(child) = reader.next()? {
                if child != c"." && child != c".." {
                    names.push(child.to_owned());
                }
            }
            drop(reader);
            let touched = os::inspect::<false>(fd.as_raw_fd(), c"")?.modified > self.approved;
            let count = names.len();
            names.retain(|child| self.remove(&fd, child, None, touched, depth + 1));
            if names.len() < count {
                self.retire_children(&names);
                return Ok(false);
            }
        }
        let flags = if item.meta.dir { libc::AT_REMOVEDIR } else { 0 };
        if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), flags) } != 0 {
            let error = io::Error::last_os_error();
            self.retire_children(&names);
            return Err(error);
        }
        if item.meta.linked && !item.meta.dir {
            self.unlinked.insert(item.meta.inode);
        } else {
            self.bytes += item.meta.bytes;
        }
        self.entries += 1;
        // The review counts come from the scan, so the folder may hold more by now.
        let percent = (self.entries * 100 / self.total).min(99) as u8;
        if percent > self.percent {
            self.percent = percent;
            let _ = self.progress.write_at(&[percent], 0);
        }
        Ok(true)
    }

    fn retire_children(&mut self, names: &[CString]) {
        for name in names {
            let path = self.path.join(OsStr::from_bytes(name.to_bytes()));
            self.retire(&path);
        }
    }
}

impl Target {
    fn prepare(
        entry: Entry,
        indexed: &Entry,
        root: &Path,
        mount: Mount,
        review: &mut Review,
    ) -> io::Result<Option<Self>> {
        let path = Path::new(&entry.path);
        if entry.id == 0 || !path.starts_with(root) {
            return Err(changed());
        }
        let parent = os::open_root(path.parent().ok_or_else(changed)?)?;
        let name = CString::new(path.file_name().ok_or_else(changed)?.as_bytes())?;
        let item = os::inspect::<false>(parent.as_raw_fd(), &name)?;
        let reason = if protected(path) {
            Some("This location is protected.".into())
        } else {
            protection(&item, mount)
        };
        if let Some(reason) = reason {
            let path = super::display(path.as_os_str().as_bytes());
            review.protected += 1;
            review.kept.insert(indexed.id, format!("{path}\n{reason}"));
            return Ok(None);
        }
        review.bytes = review.bytes.saturating_add(indexed.bytes);
        review.removing += 1 + indexed.files + indexed.dirs;
        Ok(Some(Self {
            parent: os::metadata(&parent)?.inode,
            inode: item.meta.inode,
            entry,
            name,
        }))
    }

    fn remove(&self, walk: &mut Walk) {
        let path = Path::new(&self.entry.path);
        let directory = path.parent().unwrap();
        walk.path = directory.to_owned();
        let parent = os::open_root(directory).and_then(|fd| {
            let meta = os::metadata(&fd)?;
            if meta.inode != self.parent || meta.mount != walk.mount {
                return Err(changed());
            }
            Ok(fd)
        });
        let gone = match parent {
            Ok(parent) => walk.remove(&parent, &self.name, Some(self.inode), false, 0),
            Err(error) => {
                walk.path = path.to_owned();
                walk.fail(&reason(&error));
                false
            }
        };
        if gone {
            walk.retire(path);
        }
    }
}

pub(crate) fn reason(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::DirectoryNotEmpty => {
            "New items appeared during cleanup. They were left untouched.".into()
        }
        io::ErrorKind::PermissionDenied => {
            "Permission denied. Check access before reviewing again.".into()
        }
        io::ErrorKind::ReadOnlyFilesystem => "This disk is read-only.".into(),
        io::ErrorKind::NotFound => "An item moved or was already removed.".into(),
        io::ErrorKind::ResourceBusy => {
            "An item is in use. Close the app using it before reviewing again.".into()
        }
        _ => error.to_string(),
    }
}

impl Plan {
    /// Reads only the selected items themselves; their contents are checked as they are removed.
    pub(crate) fn prepare(root: &Path, entries: Vec<(Entry, &Entry)>) -> io::Result<Self> {
        let mount = os::metadata(&os::open_root(root)?)?.mount;
        let mut review = Review::default();
        let mut ids = Vec::with_capacity(entries.len());
        let mut targets = Vec::with_capacity(entries.len());
        for (entry, indexed) in entries {
            ids.push(entry.id);
            if let Some(target) = Target::prepare(entry, indexed, root, mount, &mut review)? {
                targets.push(target);
            }
        }
        if targets.is_empty() {
            let reasons = review.kept.into_values().collect::<Vec<_>>().join("\n\n");
            return Err(io::Error::other(format!(
                "Nothing can be deleted.\n{reasons}"
            )));
        }
        Ok(Self {
            ids,
            targets,
            mount,
            review,
            expires: Instant::now() + VALIDITY,
            deadline: None,
            approved: (0, 0),
        })
    }

    pub(crate) fn projection(&self, root: &Path) -> Vec<Vec<u8>> {
        self.targets
            .iter()
            .map(|target| {
                let path = Path::new(&target.entry.path).strip_prefix(root).unwrap();
                path.as_os_str().as_bytes().to_vec()
            })
            .collect()
    }

    pub(crate) fn confirm(&mut self, now: Instant) {
        self.deadline = Some(now + COUNTDOWN);
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        self.approved = (time.as_secs() as i64, i64::from(time.subsec_nanos()));
    }

    pub(crate) fn begin(&self, scan: &mut Session, interrupted: bool) -> io::Result<()> {
        let now = Instant::now();
        if self.deadline.is_none_or(|deadline| now < deadline) || now >= self.expires {
            return Err(io::Error::other("Review expired or countdown incomplete"));
        }
        scan.begin_cleanup(&self.ids, &self.projection(scan.root()), interrupted)
    }

    pub(crate) fn execute(self, scan: &mut Session, progress: &File) -> Outcome {
        let before = scan.space().ok();
        let directory = scan.root().to_owned();
        let paths = self.projection(&directory);
        let mut walk = Walk {
            root: &directory,
            mount: self.mount,
            approved: self.approved,
            path: PathBuf::new(),
            entries: 0,
            bytes: 0,
            removed: Vec::new(),
            kept: 0,
            failed: 0,
            detail: String::new(),
            unlinked: HashSet::new(),
            total: self.review.removing,
            percent: 0,
            progress,
        };
        for target in &self.targets {
            target.remove(&mut walk);
        }
        let kept = walk.kept + self.review.protected;
        let mut success = walk.failed == 0 && walk.entries > 0;
        let mut message = if walk.entries == 0 {
            "Nothing deleted".to_owned()
        } else {
            let noun = if walk.entries == 1 {
                "entry"
            } else {
                "entries"
            };
            format!(
                "Deleted {} · {} {noun}",
                crate::tui::bytes(walk.bytes),
                crate::tui::number(walk.entries)
            )
        };
        if kept > 0 {
            message.push_str(&format!(" · kept {kept}"));
        }
        let mut detail = walk.detail;
        if walk.kept > 5 {
            detail.push_str(&format!("+ {} more kept\n", walk.kept - 5));
        }
        for reason in self.review.kept.values() {
            detail.push_str(reason);
            detail.push('\n');
        }
        if let Some((_, before)) = before
            && let Ok((_, after)) = scan.space()
            && after > before
        {
            let gained = crate::tui::bytes(after - before);
            detail.push_str(&format!("Free space so far: +{gained}\n"));
        }
        if let Err(e) = scan.finish_cleanup(&paths, &walk.removed) {
            success = false;
            message.push_str(" · List not saved");
            detail.push_str(&format!("Could not save the remaining selection: {e}"));
        }
        Outcome {
            removed: walk.removed,
            success,
            message,
            detail: detail.trim_end().to_owned(),
        }
    }
}
