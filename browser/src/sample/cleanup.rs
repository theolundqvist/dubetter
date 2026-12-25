use super::{Disk, Session, unix_time};
use crate::Instant;
use crate::cleanup::COUNTDOWN;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::io;
use std::rc::Rc;
use std::time::Duration;

pub(crate) use crate::{Receipt, Review, Status};

pub(crate) struct Preparation(Option<Plan>);

pub(crate) struct Plan {
    disk: Rc<RefCell<Disk>>,
    ids: Vec<u32>,
    revision: u32,
    pub review: Review,
    pub expires: Instant,
    pub deadline: Option<Instant>,
}

fn changed() -> io::Error {
    io::Error::other("Collector changed; review again")
}

impl Preparation {
    pub fn start(scan: &mut Session, ids: &[u32]) -> io::Result<Self> {
        let disk = scan.disk.borrow();
        if ids.is_empty() || ids.contains(&0) || disk.marks != ids {
            return Err(changed());
        }
        let mut review = Review {
            bytes: 0,
            kept: Default::default(),
            protected: 0,
            removing: 0,
        };
        for &id in ids {
            let entry = disk.entry(id);
            review.bytes += entry.bytes;
            review.removing += 1 + entry.files + entry.dirs;
        }
        Ok(Self(Some(Plan {
            disk: Rc::clone(&scan.disk),
            ids: ids.to_vec(),
            revision: disk.revision,
            review,
            expires: Instant::now() + Duration::from_secs(600),
            deadline: None,
        })))
    }

    pub fn try_ready(&mut self) -> io::Result<Option<Plan>> {
        Ok(self.0.take())
    }
}

impl Plan {
    pub fn confirm(&mut self) -> io::Result<Instant> {
        let now = Instant::now();
        let deadline = now + COUNTDOWN;
        if self.deadline.is_some() || deadline >= self.expires {
            return Err(io::Error::other("Review expired or already confirmed"));
        }
        self.deadline = Some(deadline);
        Ok(now)
    }

    pub fn start(self) -> io::Result<()> {
        let now = Instant::now();
        if self.deadline.is_none_or(|at| now < at) || now >= self.expires {
            return Err(io::Error::other("Review expired or countdown incomplete"));
        }
        let mut disk = self.disk.borrow_mut();
        if disk.revision != self.revision || disk.marks != self.ids {
            return Err(changed());
        }
        let count = self.ids.len();
        let noun = if count == 1 { "item" } else { "items" };
        let paths = disk.paths(&self.ids);
        disk.remove(&self.ids, unix_time());
        disk.marks.clear();
        disk.receipt = Some(Receipt {
            id: format!("sample-{}", disk.revision),
            success: true,
            message: format!(
                "{} freed on sample disk",
                crate::tui::bytes(self.review.bytes)
            ),
            detail: format!(
                "Removed {count} {noun} from the sample. Reload to restore it.\n\n{paths}"
            ),
        });
        Ok(())
    }
}

impl Disk {
    fn remove(&mut self, ids: &[u32], now: u64) {
        let mut changed = BTreeSet::new();
        for &id in ids {
            self.nodes[id as usize].removed = true;
            let mut parent = self.node(id).parent;
            self.nodes[parent as usize].edited = now;
            while changed.insert(parent) && parent != 0 {
                parent = self.node(parent).parent;
            }
        }
        // Preorder IDs put every changed child after its parent.
        for id in changed.into_iter().rev() {
            let mut members = std::mem::take(&mut self.nodes[id as usize].members);
            members.retain(|&child| !self.node(child).removed);
            self.summarize(id, members);
        }
        self.revision += 1;
    }
}

impl Session {
    pub fn cleanup_status(&self) -> io::Result<Status> {
        let disk = self.disk.borrow();
        Ok(match &disk.receipt {
            Some(receipt) => Status::Finished(receipt.clone()),
            None => Status::Idle,
        })
    }

    pub fn ack_cleanup(&self, id: &str) -> io::Result<()> {
        let mut disk = self.disk.borrow_mut();
        if disk.receipt.as_ref().is_some_and(|r| r.id == id) {
            disk.receipt = None;
        }
        Ok(())
    }
}
