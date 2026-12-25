use super::{Session, ids_path, rpc};
use crate::Instant;
use crate::cleanup::COUNTDOWN;
pub(crate) use crate::{Receipt, Review, Status};
use serde::Deserialize;
use std::io;
use std::time::Duration;

#[derive(Deserialize)]
struct Prepared {
    ticket: String,
    review: Review,
    countdown_ms: u64,
    valid_ms: u64,
}

#[derive(Deserialize)]
struct Confirmed {
    ticket: String,
}

pub(crate) struct Preparation(Option<rpc::Job>);

pub(crate) struct Plan {
    job: rpc::Job,
    ticket: String,
    pub review: Review,
    pub expires: Instant,
    pub deadline: Option<Instant>,
}

impl Preparation {
    pub fn start(scan: &mut Session, ids: &[u32]) -> io::Result<Self> {
        if !rpc::writable() {
            return Err(io::Error::other("Open the full URL printed by DuBetter"));
        }
        if ids.is_empty() || ids.len() > super::MAX_IDS || ids.contains(&0) {
            return Err(io::Error::other("Review the collector again"));
        }
        let job = rpc::Job::start(&scan.epoch, &ids_path("prepare", ids), true);
        Ok(Self(Some(job)))
    }

    pub fn try_ready(&mut self) -> io::Result<Option<Plan>> {
        let Some(job) = &self.0 else {
            return Ok(None);
        };
        let Some(prepared) = job.poll::<Prepared>()? else {
            return Ok(None);
        };
        if Duration::from_millis(prepared.countdown_ms) != COUNTDOWN {
            return Err(io::Error::other("Countdown changed; reload DuBetter"));
        }
        let expires = Instant::now() + Duration::from_millis(prepared.valid_ms);
        Ok(self.0.take().map(|job| Plan {
            job,
            ticket: prepared.ticket,
            review: prepared.review,
            expires,
            deadline: None,
        }))
    }
}

impl Plan {
    pub fn confirm(&mut self) -> io::Result<Instant> {
        if self.deadline.is_some() || Instant::now() + COUNTDOWN >= self.expires {
            return Err(io::Error::other("Review expired or already confirmed"));
        }
        let confirmed: Confirmed = self.job.post(&format!("confirm?ticket={}", self.ticket))?;
        self.ticket = confirmed.ticket;
        let start = Instant::now();
        self.deadline = Some(start + COUNTDOWN);
        Ok(start)
    }

    pub fn start(self) -> io::Result<()> {
        let now = Instant::now();
        if self.deadline.is_none_or(|at| now < at) || now >= self.expires {
            return Err(io::Error::other("Review expired or countdown incomplete"));
        }
        let result: Status = self.job.post(&format!("delete?ticket={}", self.ticket))?;
        if !matches!(result, Status::Running { .. }) {
            return Err(io::Error::other("Cleanup did not start"));
        }
        Ok(())
    }
}

impl Session {
    pub fn cleanup_status(&self) -> io::Result<Status> {
        rpc::get(&self.epoch, "cleanup")
    }

    pub fn ack_cleanup(&self, id: &str) -> io::Result<()> {
        if rpc::writable() {
            rpc::post::<serde::de::IgnoredAny>(&self.epoch, &format!("ack?ticket={id}"))?;
        }
        Ok(())
    }
}
