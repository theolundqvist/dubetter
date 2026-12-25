use crate::cleanup::{COUNTDOWN, nonce};
use crate::model::{Query, View};
use crate::session::cleanup::{Plan, Preparation, Status};
use crate::session::{Session, State, TimelinePreview};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Cursor};
use std::net::Ipv4Addr;
use std::path::{Component, Path};
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const CSP: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
const SCRIPT: &str = "text/javascript; charset=utf-8";

fn header(key: &str, value: &str) -> Header {
    Header::from_bytes(key, value).unwrap()
}

fn send(request: Request, status: u16, mime: &str, body: &[u8]) -> io::Result<()> {
    request.respond(Response::new(
        StatusCode(status),
        vec![
            header("Content-Type", mime),
            header("Cache-Control", "no-store"),
            header("Content-Security-Policy", CSP),
            header("X-Content-Type-Options", "nosniff"),
            header("Cross-Origin-Resource-Policy", "same-origin"),
            header("Referrer-Policy", "no-referrer"),
        ],
        Cursor::new(body),
        Some(body.len()),
        None,
    ))
}

fn fail(request: Request, status: u16, message: &str) -> io::Result<()> {
    send(
        request,
        status,
        "text/plain; charset=utf-8",
        message.as_bytes(),
    )
}

fn json(request: Request, data: &impl Serialize) -> io::Result<()> {
    send(request, 200, "application/json", &serde_json::to_vec(data)?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Collection {
    ids: String,
}

fn collection(query: &str) -> Option<Vec<u32>> {
    let input = serde_urlencoded::from_str::<Collection>(query).ok()?;
    parse_ids(&input.ids)
}

fn parse_ids(value: &str) -> Option<Vec<u32>> {
    if value.is_empty() {
        return Some(Vec::new());
    }
    let ids = value
        .split(',')
        .take(501)
        .map(str::parse)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    (ids.len() <= 500).then_some(ids)
}

fn saved_ids(query: &str) -> Option<Vec<u32>> {
    if !query.starts_with("ids=") || query.contains('&') {
        return None;
    }
    let input = serde_urlencoded::from_str::<Collection>(query).ok()?;
    if !input.ids.bytes().all(|c| c.is_ascii_digit() || c == b',') {
        return None;
    }
    parse_ids(&input.ids)
}

#[derive(Serialize)]
struct BrowserView<'a> {
    #[serde(flatten)]
    view: &'a View,
    epoch: &'a str,
    refreshing: bool,
    manager: Option<&'static str>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    id: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Location {
    path: String,
}

fn folder(scan: &mut Session, path: &str) -> io::Result<u32> {
    let relative = Path::new(path)
        .strip_prefix(scan.root())
        .map_err(io::Error::other)?;
    if relative
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(io::Error::other("Invalid path"));
    }
    let paths = relative
        .ancestors()
        .take(500)
        .filter_map(|p| p.to_str().filter(|s| !s.contains('\\') && !s.is_empty()))
        .map(|s| s.as_bytes().to_vec())
        .collect();
    for id in scan.resolve(paths)?.into_iter().flatten() {
        let q = Query {
            id,
            depth: 0,
            limit: 1,
            ..Query::default()
        };
        if scan.view(&q)?.is_some_and(|v| v.current.dir) {
            return Ok(id);
        }
    }
    Ok(0)
}

fn lookup(query: &str) -> Option<Vec<Vec<u8>>> {
    let paths = serde_urlencoded::from_str::<Vec<(String, String)>>(query).ok()?;
    if !(1..=500).contains(&paths.len()) {
        return None;
    }
    paths
        .into_iter()
        .map(|(key, path)| {
            (key == "path"
                && !path.contains(['\\', '\0'])
                && Path::new(&path)
                    .components()
                    .all(|p| matches!(p, Component::Normal(_))))
            .then(|| path.into_bytes())
        })
        .collect()
}

fn value<'a>(request: &'a Request, key: &'static str) -> Option<&'a str> {
    let mut headers = request.headers().iter().filter(|h| h.field.equiv(key));
    let header = headers.next()?;
    Some(if headers.next().is_none() {
        header.value.as_str()
    } else {
        ""
    })
}

fn revision(request: &Request) -> Result<Option<(&str, u64)>, ()> {
    match (
        value(request, "X-DuBetter-Writer"),
        value(request, "X-DuBetter-Revision"),
    ) {
        (None, None) => Ok(None),
        (Some(writer), Some(seq))
            if (1..=64).contains(&writer.len())
                && writer
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                && seq.bytes().all(|c| c.is_ascii_digit()) =>
        {
            Ok(Some((writer, seq.parse().map_err(|_| ())?)))
        }
        _ => Err(()),
    }
}

struct Browser {
    key: String,
    epoch: String,
    revisions: HashMap<String, u64>,
    previews: VecDeque<(Request, Query)>,
    cached_preview: Option<(String, u64)>,
    poll_at: Instant,
    checking: Option<(Request, Preparation)>,
    pending: Option<(String, Plan)>,
    reviewer: Option<(String, u64)>,
    running: bool,
    refreshing: bool,
}

impl Browser {
    fn latest(&mut self, scan: &mut Session) -> io::Result<State> {
        let epoch = nonce()?;
        let state = scan.latest()?;
        self.epoch = epoch;
        self.revisions.clear();
        self.cached_preview = None;
        for (request, _) in self.previews.drain(..) {
            let _ = fail(request, 409, "Reload the explorer to use the current index");
        }
        Ok(state)
    }

    fn busy(&self) -> bool {
        self.running || self.checking.is_some() || self.pending.is_some()
    }

    fn status(&mut self, scan: &mut Session, request: Request) -> io::Result<()> {
        self.running = matches!(scan.cleanup_status()?, Status::Running { .. });
        let mut state = scan.status()?;
        if state == State::Updated {
            if self.busy() {
                state = State::Refreshing;
            } else if value(&request, "X-DuBetter-Epoch").is_none() {
                state = self.latest(scan)?;
            }
        }
        self.refreshing = matches!(state, State::Refreshing | State::Updated);
        json(
            request,
            &serde_json::json!({
                "epoch": self.epoch,
                "state": state,
                "as_of": scan.as_of(),
                "manager": crate::desktop::manager(),
                "busy": self.busy(),
            }),
        )
    }

    fn view(&self, request: Request, view: Option<&View>) -> io::Result<()> {
        let Some(view) = view else {
            return fail(request, 404, "Unknown directory");
        };
        json(
            request,
            &BrowserView {
                view,
                epoch: &self.epoch,
                refreshing: self.refreshing,
                manager: crate::desktop::manager(),
            },
        )
    }

    fn preview(
        &mut self,
        scan: &mut Session,
        request: Request,
        query: Option<Query>,
    ) -> io::Result<()> {
        let Ok(owner) = revision(&request) else {
            return fail(request, 400, "Invalid preview revision");
        };
        if owner.is_none() && query.is_none() {
            return fail(request, 400, "Expected a preview revision");
        }
        if query.is_none()
            && let Some((writer, seq)) = owner
            && self
                .cached_preview
                .as_ref()
                .is_some_and(|(client, last)| writer == client && seq == *last)
        {
            scan.cancel_timeline()?;
            self.cached_preview = None;
        }
        if let Some((writer, seq)) = owner
            && let Some((index, last)) = self.previews.iter().enumerate().find_map(|(i, (r, _))| {
                let (client, last) = revision(r).ok()??;
                (client == writer).then_some((i, last))
            })
        {
            if seq < last {
                return if query.is_some() {
                    fail(request, 412, "Preview superseded")
                } else {
                    json(request, &serde_json::json!({}))
                };
            }
            let (_, old) = &self.previews[index];
            if index == 0
                && query.as_ref().is_none_or(|q| {
                    !q.timeline
                        || !old.timeline
                        || q.id != old.id
                        || q.sort != old.sort
                        || q.search != old.search
                })
            {
                scan.cancel_timeline()?;
            }
            if let Some(query) = query {
                let (old, _) = std::mem::replace(&mut self.previews[index], (request, query));
                return fail(old, 412, "Preview superseded");
            }
            let (old, _) = self.previews.remove(index).unwrap();
            let _ = fail(old, 412, "Preview cancelled");
        }
        let Some(query) = query else {
            return json(request, &serde_json::json!({}));
        };
        if self.previews.len() >= 32 {
            return fail(request, 503, "Too many pending previews");
        }
        self.previews.push_back((request, query));
        Ok(())
    }

    fn poll_preview(&mut self, scan: &mut Session) -> io::Result<()> {
        let Some((_, query)) = self.previews.front() else {
            return Ok(());
        };
        if Instant::now() < self.poll_at {
            return Ok(());
        }
        self.cached_preview = None;
        match scan.timeline(query) {
            Ok(TimelinePreview::Pending(checked)) => {
                self.poll_at =
                    Instant::now() + Duration::from_millis(if checked == 0 { 1 } else { 8 });
                Ok(())
            }
            Ok(TimelinePreview::Ready(view)) => {
                let (request, _) = self.previews.pop_front().unwrap();
                if let Ok(Some((writer, seq))) = revision(&request) {
                    self.cached_preview = Some((writer.to_owned(), seq));
                }
                self.view(request, view.as_deref())
            }
            Err(e) => {
                let (request, _) = self.previews.pop_front().unwrap();
                fail(request, 500, &e.to_string())
            }
        }
    }

    fn cancel_review(&mut self) {
        self.reviewer = None;
        self.pending = None;
        if let Some((request, _)) = self.checking.take() {
            let _ = fail(request, 409, "Review the collector again");
        }
    }

    fn review(&mut self) -> io::Result<()> {
        let Some((_, checking)) = &mut self.checking else {
            return Ok(());
        };
        let ready = checking.try_ready();
        if matches!(ready, Ok(None)) {
            return Ok(());
        }
        let (request, _) = self.checking.take().unwrap();
        let plan = match ready {
            Ok(Some(plan)) => plan,
            Err(e) => return fail(request, 422, &e.to_string()),
            Ok(None) => unreachable!(),
        };
        let ticket = nonce()?;
        json(
            request,
            &serde_json::json!({
                "ticket": ticket,
                "countdown_ms": COUNTDOWN.as_millis(),
                "valid_ms": plan.expires.saturating_duration_since(Instant::now()).as_millis(),
                "review": plan.review,
            }),
        )?;
        self.pending = Some((ticket, plan));
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirmation {
    ticket: String,
}

fn handle(
    request: Request,
    scan: &mut Session,
    hosts: &[String; 2],
    browser: &mut Browser,
) -> io::Result<()> {
    let get = |key| value(&request, key);
    let local = get("Host").is_some_and(|host| {
        hosts.iter().any(|h| h == host)
            && get("Origin").is_none_or(|origin| origin.strip_prefix("http://") == Some(host))
    });
    if !local {
        return fail(request, 403, "Open the local DuBetter address");
    }
    let url = request.url();
    if url.len() > 8192 {
        return fail(request, 414, "Query too long");
    }
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    if path == "/api/cleanup" && request.method() == &Method::Get && get("X-DuBetter") == Some("1")
    {
        let status = scan.cleanup_status()?;
        if matches!(status, Status::Running { .. }) {
            browser.running = true;
        } else if browser.running || matches!(status, Status::Finished(_)) {
            browser.running = false;
            browser.refreshing = matches!(scan.status()?, State::Refreshing | State::Updated);
        }
        return json(request, &status);
    }
    if path == "/api/status" && request.method() == &Method::Get && get("X-DuBetter") == Some("1") {
        if !query.is_empty() {
            return fail(request, 400, "Unexpected query");
        }
        return browser.status(scan, request);
    }
    // Keep the map pinned through receipt acknowledgement; the UI rebinds after reflow.
    let pinned = path == "/api/refresh"
        || (get("X-DuBetter-Pinned") == Some("1") && get("X-DuBetter-Epoch").is_some());
    if browser.refreshing && !browser.busy() && path.starts_with("/api/") && !pinned {
        match scan.status()? {
            State::Updated => {
                browser.refreshing = browser.latest(scan)? == State::Refreshing;
            }
            State::Ready => browser.refreshing = false,
            _ => {}
        }
    }
    let epoch = &browser.epoch;
    if request.method() == &Method::Get
        && matches!(
            path,
            "/api/view" | "/api/saved" | "/api/collect" | "/api/lookup"
        )
        && get("X-DuBetter-Epoch").is_some_and(|e| e != epoch)
    {
        return fail(request, 409, "Reload the explorer to use the current index");
    }
    if request.method() == &Method::Post
        && matches!(
            path,
            "/api/saved"
                | "/api/refresh"
                | "/api/prepare"
                | "/api/cancel-prepare"
                | "/api/confirm"
                | "/api/delete"
                | "/api/ack"
                | "/api/reveal"
        )
    {
        if get("X-DuBetter") != Some("1")
            || get("X-DuBetter-Key") != Some(&browser.key)
            || get("Origin").is_none()
        {
            return fail(request, 403, "Open the full URL printed by DuBetter");
        }
        if request.body_length().unwrap_or(0) != 0 || get("Transfer-Encoding").is_some() {
            return fail(request, 400, "Unexpected request body");
        }
        if path == "/api/ack" {
            let Ok(input) = serde_urlencoded::from_str::<Confirmation>(query) else {
                return fail(request, 400, "Expected a cleanup receipt");
            };
            scan.ack_cleanup(&input.ticket)?;
            return json(request, &serde_json::json!({}));
        }
        if get("X-DuBetter-Epoch") != Some(epoch.as_str()) {
            return fail(request, 409, "Reload the explorer to use the current index");
        }
        if path == "/api/reveal" {
            let Ok(item) = serde_urlencoded::from_str::<Item>(query) else {
                return fail(request, 400, "Expected an item in this map");
            };
            return match scan.reveal(item.id) {
                Ok(()) => json(request, &serde_json::json!({})),
                Err(error) => fail(request, 422, &error.to_string()),
            };
        }
        if path == "/api/cancel-prepare" {
            let Ok(Some((writer, seq))) = revision(&request) else {
                return fail(request, 400, "Expected a review revision");
            };
            if !query.is_empty() {
                return fail(request, 400, "Unexpected query");
            }
            let last = browser.revisions.entry(writer.to_owned()).or_default();
            *last = (*last).max(seq);
            if browser
                .reviewer
                .as_ref()
                .is_some_and(|(owner, rev)| owner == writer && *rev == seq)
            {
                browser.cancel_review();
            }
            return json(request, &serde_json::json!({}));
        }
        if path == "/api/refresh" && matches!(scan.cleanup_status()?, Status::Running { .. }) {
            return fail(request, 423, "Cleanup already in progress");
        }
        if path == "/api/refresh" {
            if !query.is_empty() {
                return fail(request, 400, "Unexpected query");
            }
            if browser.pending.is_some() || browser.checking.is_some() {
                return fail(request, 423, "Finish reviewing the collector first");
            }
            let state = scan.refresh()?;
            browser.refreshing = matches!(state, State::Refreshing | State::Updated);
            return json(request, &state);
        }
        if matches!(path, "/api/confirm" | "/api/delete") {
            let Ok(input) = serde_urlencoded::from_str::<Confirmation>(query) else {
                return fail(request, 400, "Expected a review ticket");
            };
            let Some((ticket, mut plan)) = browser.pending.take() else {
                return fail(request, 403, "Review the collector again");
            };
            let now = Instant::now();
            if input.ticket != ticket || now >= plan.expires {
                return fail(request, 403, "Review the collector again");
            }
            if path == "/api/confirm" {
                if plan.deadline.is_some() {
                    return fail(request, 403, "Review the collector again");
                }
                if let Err(e) = plan.confirm() {
                    return fail(request, 422, &e.to_string());
                }
                let ticket = nonce()?;
                let result = serde_json::json!({ "ticket": ticket });
                browser.pending = Some((ticket, plan));
                return json(request, &result);
            }
            if let Err(e) = plan.start() {
                return fail(request, 422, &e.to_string());
            }
            browser.running = true;
            return send(request, 202, "application/json", br#"{"state":"running"}"#);
        }
        let Ok(writer) = revision(&request) else {
            return fail(request, 400, "Invalid collector revision");
        };
        let Some(ids) = saved_ids(query) else {
            return fail(request, 400, "Expected up to 500 item IDs");
        };
        if let Some((key, seq)) = writer
            && browser.revisions.get(key).is_some_and(|last| *last >= seq)
        {
            if path == "/api/prepare" {
                return fail(request, 412, "Review superseded");
            }
            return match scan.saved() {
                Ok(items) => json(request, &items),
                Err(_) => fail(request, 500, "Could not read the collector"),
            };
        }
        if path == "/api/prepare" {
            browser.cancel_review();
            if let Some((key, seq)) = writer {
                browser.revisions.insert(key.to_owned(), seq);
                browser.reviewer = Some((key.to_owned(), seq));
            }
            let checking = match Preparation::start(scan, &ids) {
                Ok(p) => p,
                Err(e) => return fail(request, 422, &e.to_string()),
            };
            browser.checking = Some((request, checking));
            return Ok(());
        }
        let saved = match get("X-DuBetter-Preserve-Pending") {
            Some("1") => scan.save_visible(ids),
            None => scan.save(ids),
            _ => return fail(request, 400, "Invalid collector action"),
        };
        return match saved {
            Ok(items) => {
                browser.cancel_review();
                if let Some((key, seq)) = writer {
                    browser.revisions.insert(key.to_owned(), seq);
                }
                json(request, &items)
            }
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                fail(request, 400, "Unknown or changed collector item")
            }
            Err(_) => fail(request, 500, "Could not save the collector"),
        };
    }
    if request.method() != &Method::Get {
        return fail(request, 405, "Method not supported");
    }
    match path {
        "/" => send(
            request,
            200,
            "text/html; charset=utf-8",
            include_bytes!("../web/index.html"),
        ),
        "/app.js" => send(request, 200, SCRIPT, include_bytes!("../docs/demo/app.js")),
        "/style.css" => send(
            request,
            200,
            "text/css; charset=utf-8",
            include_bytes!("../docs/demo/style.css"),
        ),
        "/regular.woff2" => send(
            request,
            200,
            "font/woff2",
            include_bytes!("../docs/demo/regular.woff2"),
        ),
        "/bold.woff2" => send(
            request,
            200,
            "font/woff2",
            include_bytes!("../docs/demo/bold.woff2"),
        ),
        "/font-license.txt" => send(
            request,
            200,
            "text/plain; charset=utf-8",
            include_bytes!("../docs/demo/font-license.txt"),
        ),
        "/worker.js" => send(request, 200, SCRIPT, include_bytes!("../web/worker.js")),
        "/rpc.js" => send(request, 200, SCRIPT, include_bytes!("../web/rpc.js")),
        "/browser.wasm" => send(
            request,
            200,
            "application/wasm",
            include_bytes!("../web/browser.wasm"),
        ),
        "/favicon.ico" => send(request, 204, "image/x-icon", &[]),
        _ if get("X-DuBetter") != Some("1") => fail(request, 403, "Use the local explorer"),
        "/api/resolve" => {
            let Ok(location) = serde_urlencoded::from_str::<Location>(query) else {
                return fail(request, 400, "Expected a folder in this map");
            };
            match folder(scan, &location.path) {
                Ok(id) => json(request, &serde_json::json!({ "id": id, "epoch": epoch })),
                Err(_) => fail(request, 400, "Unknown folder in this map"),
            }
        }
        "/api/lookup" => {
            if get("X-DuBetter-Epoch") != Some(epoch.as_str()) {
                return fail(request, 409, "Reload the explorer to use the current index");
            }
            let Some(paths) = lookup(query) else {
                return fail(
                    request,
                    400,
                    "Expected up to 500 relative paths in this map",
                );
            };
            json(request, &scan.resolve(paths)?)
        }
        "/api/cancel-timeline" => browser.preview(scan, request, None),
        "/api/view" => {
            let Ok(q) = serde_urlencoded::from_str::<Query>(query) else {
                return fail(request, 400, "Invalid query");
            };
            if !q.valid() {
                return fail(request, 400, "Invalid page, depth, sort or age in days");
            }
            if q.timeline || get("X-DuBetter-Writer").is_some() {
                return browser.preview(scan, request, Some(q));
            }
            browser.view(request, scan.view(&q)?.as_ref())
        }
        "/api/saved" if !query.is_empty() => fail(request, 400, "Unexpected query"),
        "/api/saved" => match scan.saved() {
            Ok(items) => json(request, &items),
            Err(_) => fail(request, 500, "Could not read the collector"),
        },
        "/api/collect" => match collection(query) {
            Some(ids) => json(request, &scan.collect(ids)?),
            None => fail(request, 400, "Expected up to 500 item IDs"),
        },
        _ => fail(request, 404, "Not found"),
    }
}

fn report(result: io::Result<()>) {
    if let Err(e) = result
        && !matches!(
            e.kind(),
            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
        )
    {
        eprintln!("dubetter: {e}");
    }
}

pub fn serve(mut scan: Session, port: u16, older_than: Option<u32>) -> io::Result<()> {
    let server = Server::http((Ipv4Addr::LOCALHOST, port)).map_err(io::Error::other)?;
    let addr = server.server_addr().to_ip().unwrap();
    let hosts = [addr.to_string(), format!("localhost:{}", addr.port())];
    let mut browser = Browser {
        key: nonce()?,
        epoch: nonce()?,
        revisions: HashMap::new(),
        previews: VecDeque::new(),
        cached_preview: None,
        poll_at: Instant::now(),
        checking: None,
        pending: None,
        reviewer: None,
        running: false,
        refreshing: matches!(scan.status()?, State::Refreshing | State::Updated),
    };
    let filter = older_than.map_or_else(String::new, |days| format!("?older_than={days}"));
    println!(
        "DuBetter  http://{addr}/{filter}#key={}  ·  Keep this link private  ·  Press Ctrl-C to stop",
        browser.key
    );
    loop {
        report(browser.review());
        report(browser.poll_preview(&mut scan));
        if browser
            .pending
            .as_ref()
            .is_some_and(|(_, plan)| plan.expires <= Instant::now())
        {
            browser.pending = None;
        }
        let request = if browser.checking.is_some() || !browser.previews.is_empty() {
            let wait = if browser.previews.is_empty() {
                Duration::from_millis(16)
            } else {
                browser.poll_at.saturating_duration_since(Instant::now())
            };
            let Some(request) = server.recv_timeout(wait)? else {
                continue;
            };
            request
        } else if let Some((_, plan)) = &browser.pending {
            let Some(request) =
                server.recv_timeout(plan.expires.saturating_duration_since(Instant::now()))?
            else {
                browser.pending = None;
                continue;
            };
            request
        } else {
            server.recv()?
        };
        report(handle(request, &mut scan, &hosts, &mut browser));
    }
}
