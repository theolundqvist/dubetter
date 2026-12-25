use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, UNIX_EPOCH};
use std::{fs, thread};
use tempfile::tempdir;

struct Browser {
    process: Child,
    addr: String,
    key: String,
    epoch: String,
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Browser {
    fn open(root: &Path) -> Self {
        let mut process = Command::new(env!("CARGO_BIN_EXE_dubetter"))
            .env("XDG_STATE_HOME", root.parent().unwrap().join("state"))
            .args(["--web", "--fresh"])
            .arg(root)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(process.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let url = line.split_whitespace().nth(1).unwrap();
        let (addr, key) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once("/#key=")
            .unwrap();
        let mut browser = Self {
            process,
            addr: addr.to_owned(),
            key: key.to_owned(),
            epoch: String::new(),
        };
        let view = browser.completed_view();
        browser.epoch = view["epoch"].as_str().unwrap().to_owned();
        browser
    }

    fn completed_view(&self) -> Value {
        for _ in 0..200 {
            let view = self.request("GET", "view", 200);
            if view["scanning"] == false && view["refreshing"] != true {
                return view;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("temporary folder scan did not finish");
    }

    fn request(&self, method: &str, path: &str, status: u16) -> Value {
        let mut socket = TcpStream::connect(&self.addr).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let epoch = if self.epoch.is_empty() {
            String::new()
        } else {
            format!("X-DuBetter-Epoch: {}\r\n", self.epoch)
        };
        write!(socket, "{method} /api/{path} HTTP/1.1\r\nHost: {0}\r\nOrigin: http://{0}\r\nX-DuBetter: 1\r\nX-DuBetter-Key: {1}\r\n{epoch}Content-Length: 0\r\nConnection: close\r\n\r\n", self.addr, self.key).unwrap();
        let mut reply = String::new();
        socket.read_to_string(&mut reply).unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            head.split_whitespace().nth(1).unwrap(),
            status.to_string(),
            "{body}"
        );
        if matches!(status, 200 | 202) {
            serde_json::from_str(body).unwrap()
        } else {
            Value::String(body.to_owned())
        }
    }

    fn save(&self, name: &str) -> u64 {
        let view = self.completed_view();
        let entry = view["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == name)
            .unwrap();
        let id = entry["id"].as_u64().unwrap();
        assert_eq!(
            self.request("POST", &format!("saved?ids={id}"), 200)[0]["name"],
            name
        );
        id
    }

    fn prepare(&self, id: u64) -> String {
        let plan = self.request("POST", &format!("prepare?ids={id}"), 200);
        assert_eq!(plan["countdown_ms"], 3000);
        plan["ticket"].as_str().unwrap().to_owned()
    }

    fn receipt(&self) -> Value {
        for _ in 0..3000 {
            let status = self.request("GET", "cleanup", 200);
            if status["state"] == "finished" {
                return status;
            }
            assert_eq!(status["state"], "running");
            thread::sleep(Duration::from_millis(10));
        }
        panic!("cleanup did not finish")
    }

    fn confirm_path(&self, review: &str) -> String {
        let confirmed = self.request("POST", &format!("confirm?ticket={review}"), 200);
        format!("delete?ticket={}", confirmed["ticket"].as_str().unwrap())
    }
}

#[test]
fn saved_paths_survive_reindex_but_not_replacement_and_clear_does_not_delete() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("work");
    fs::create_dir(&root).unwrap();
    let path = root.join("archive");
    fs::write(&path, "original").unwrap();
    Browser::open(&root).save("archive");
    fs::write(root.join("another"), "not selected").unwrap();
    let mut browser = Browser::open(&root);
    assert_eq!(browser.request("GET", "saved", 200)[0]["name"], "archive");
    browser.request("POST", "saved?ids=", 200);
    assert_eq!(fs::read_to_string(&path).unwrap(), "original");
    let id = browser.save("archive");
    browser.request("POST", "prepare?ids=0", 422);
    let delete = browser.confirm_path(&browser.prepare(id));
    browser.request("POST", &delete, 422);
    let key = std::mem::take(&mut browser.key);
    browser.request("POST", &format!("prepare?ids={id}"), 403);
    browser.request("POST", &format!("reveal?id={id}"), 403);
    browser.key = key;
    browser.request("POST", "reveal?path=../outside", 400);
    browser.request("POST", "reveal?id=4294967295", 422);
    fs::rename(&path, root.join("moved")).unwrap();
    fs::write(&path, "new file").unwrap();
    browser.request("POST", &format!("prepare?ids={id}"), 422);
    assert_eq!(
        Browser::open(&root).request("GET", "saved", 200),
        serde_json::json!([])
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "new file");
}

#[test]
fn protected_contents_are_named_and_stay_in_the_collector() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("work");
    let archive = root.join("archive");
    let nested = archive.join("services/state");
    fs::create_dir_all(&nested).unwrap();
    let socket = tmp.path().join("socket");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    fs::rename(socket, nested.join("control\nsocket")).unwrap();
    let browser = Browser::open(&root);
    let id = browser.save("archive");
    let delete = browser.confirm_path(&browser.prepare(id));
    thread::sleep(Duration::from_secs(3));
    browser.request("POST", &delete, 202);
    let receipt = browser.receipt();
    let detail = receipt["detail"].as_str().unwrap();
    assert!(detail.contains("Unix socket"), "{detail}");
    assert!(
        detail.contains(r"/archive/services/state/control\nsocket"),
        "{detail}"
    );
    assert_eq!(receipt["success"], false);
    assert!(nested.join("control\nsocket").exists());
    let reopened = Browser::open(&root);
    assert_eq!(reopened.request("GET", "saved", 200)[0]["name"], "archive");
}

#[test]
fn a_mixed_batch_removes_only_eligible_branches_and_keeps_protected_selections() {
    use std::os::unix::net::UnixListener;

    let tmp = tempdir().unwrap();
    let root = tmp.path().join("work");
    let archive = root.join("archive");
    let nested = archive.join("nested");
    let photos = archive.join("photos");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir(&photos).unwrap();
    let _top = UnixListener::bind(root.join("active")).unwrap();
    let _nested = UnixListener::bind(nested.join("control\nsocket")).unwrap();
    let _other = UnixListener::bind(archive.join("second")).unwrap();
    fs::write(root.join("first"), [0; 8192]).unwrap();
    fs::write(root.join("last"), []).unwrap();
    fs::write(root.join("outside"), "not selected").unwrap();
    fs::write(nested.join("discard"), [1; 32768]).unwrap();
    fs::write(photos.join("large"), [2; 65536]).unwrap();
    for n in 0..510 {
        fs::write(archive.join(format!("extra-{n}")), []).unwrap();
    }
    let browser = Browser::open(&root);
    let initial = browser.completed_view();
    let id = |name: &str| {
        initial["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == name)
            .unwrap()["id"]
            .to_string()
    };
    let ids = ["first", "active", "archive", "last"].map(id).join(",");
    browser.request("POST", &format!("saved?ids={ids}"), 200);
    let plan = browser.request("POST", &format!("prepare?ids={ids}"), 200);
    let review = &plan["review"];
    let bytes: u64 = ["first", "archive", "last"]
        .map(|name| {
            let items = initial["items"].as_array().unwrap();
            let row = items.iter().find(|row| row["name"] == name).unwrap();
            row["bytes"].as_u64().unwrap()
        })
        .iter()
        .sum();
    assert_eq!(review["protected"], 1);
    assert_eq!(review["removing"], 519);
    assert_eq!(review["bytes"], bytes);
    assert!(
        review["kept"][id("active")]
            .as_str()
            .unwrap()
            .contains("Unix socket")
    );
    assert_eq!(browser.completed_view()["total"], 5);
    assert!(photos.exists() && root.join("first").exists());
    let delete = browser.confirm_path(plan["ticket"].as_str().unwrap());
    thread::sleep(Duration::from_secs(3));
    browser.request("POST", &delete, 202);
    let state_dir = fs::File::open(tmp.path().join("state/diskbloom")).unwrap();
    state_dir.lock().unwrap();
    let during = browser.request("GET", "view?sort=name", 200);
    assert_eq!(
        during["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["active", "outside"]
    );
    assert_eq!(during["current"]["files"], 2);
    assert_eq!(during["current"]["dirs"], 0);
    assert_eq!(browser.request("GET", "view?search=extra", 200)["total"], 0);
    assert_eq!(
        browser.request("GET", "view?search=control", 200)["total"],
        0
    );
    drop(state_dir);
    let receipt = browser.receipt();
    assert_eq!(receipt["success"], true, "{receipt}");
    assert!(receipt["message"].as_str().unwrap().contains("kept 3"));
    assert!(receipt["detail"].as_str().unwrap().contains("Unix socket"));
    assert!(!root.join("first").exists() && !root.join("last").exists());
    assert!(!photos.exists() && !nested.join("discard").exists());
    assert!(nested.join("control\nsocket").exists() && archive.join("second").exists());
    assert!(root.join("active").exists());
    assert_eq!(fs::read_dir(&archive).unwrap().count(), 2);
    assert_eq!(
        fs::read_to_string(root.join("outside")).unwrap(),
        "not selected"
    );
    let reopened = Browser::open(&root);
    let saved = reopened.request("GET", "saved", 200);
    assert_eq!(saved[0]["name"], "active");
    assert_eq!(saved[1]["name"], "archive");
    assert_eq!(saved.as_array().unwrap().len(), 2);
    assert_eq!(reopened.receipt(), receipt);
}

#[test]
fn one_stubborn_item_never_stops_the_rest() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("work");
    let mode = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    for dir in ["a", "b/locked", "b/readonly", "c", "d"] {
        fs::create_dir_all(root.join(dir)).unwrap();
        fs::write(root.join(dir).join("file"), "approved").unwrap();
    }
    fs::hard_link(root.join("d/file"), root.join("d/linked")).unwrap();
    fs::write(tmp.path().join("tax.pdf"), "moved in later").unwrap();
    fs::create_dir(tmp.path().join("folder")).unwrap();
    fs::write(tmp.path().join("folder/inside"), "moved in later").unwrap();
    mode(&root.join("b/locked"), 0o000);
    mode(&root.join("b/readonly"), 0o555);
    let browser = Browser::open(&root);
    let view = browser.completed_view();
    let ids = view["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].to_string())
        .collect::<Vec<_>>()
        .join(",");
    browser.request("POST", &format!("saved?ids={ids}"), 200);
    let plan = browser.request("POST", &format!("prepare?ids={ids}"), 200);
    let delete = browser.confirm_path(plan["ticket"].as_str().unwrap());
    fs::write(root.join("a/file"), "changed after approval").unwrap();
    fs::write(root.join("c/new"), "created after approval").unwrap();
    fs::rename(tmp.path().join("tax.pdf"), root.join("d/tax.pdf")).unwrap();
    fs::rename(tmp.path().join("folder"), root.join("d/folder")).unwrap();
    thread::sleep(Duration::from_secs(3));
    browser.request("POST", &delete, 202);
    let receipt = browser.receipt();
    mode(&root.join("b/locked"), 0o700);
    assert_eq!(receipt["success"], false);
    let detail = receipt["detail"].as_str().unwrap();
    assert!(detail.contains("b/locked\nPermission denied"), "{detail}");
    assert!(detail.contains("c/new\nAdded after"), "{detail}");
    assert!(!root.join("a").exists() && !root.join("b/readonly").exists());
    assert!(!root.join("c/file").exists() && root.join("c/new").exists());
    assert!(root.join("b/locked/file").exists());
    assert!(root.join("d/tax.pdf").exists() && root.join("d/folder/inside").exists());
    assert!(!root.join("d/file").exists() && !root.join("d/linked").exists());
    let saved = Browser::open(&root).request("GET", "saved", 200);
    assert_eq!(saved.as_array().unwrap().len(), 3);
}

#[test]
fn an_interrupted_cleanup_returns_to_the_collector_and_can_be_retried() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("work");
    fs::create_dir_all(root.join("archive")).unwrap();
    for n in 0..5000 {
        fs::write(root.join(format!("archive/{n}")), []).unwrap();
    }
    let browser = Browser::open(&root);
    let id = browser.save("archive");
    let delete = browser.confirm_path(&browser.prepare(id));
    thread::sleep(Duration::from_secs(3));
    browser.request("POST", &delete, 202);
    let worker = format!("cleanup-worker .*{}", root.display());
    let killed = Command::new("pkill").args(["-9", "-f", &worker]).status();
    assert!(killed.unwrap().success());
    // The end of a longer, older receipt can survive a kill.
    let receipt = browser.receipt();
    let id = receipt["id"].as_str().unwrap();
    let uid = fs::metadata(tmp.path()).unwrap().uid();
    let file = fs::read_dir(format!("/tmp/diskbloom-{uid}"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "cleanup"))
        .find(|path| fs::read_to_string(path).is_ok_and(|text| text.contains(id)))
        .unwrap();
    let mut old = fs::OpenOptions::new().append(true).open(file).unwrap();
    old.write_all(b"older\"}").unwrap();
    let receipt = browser.receipt();
    assert!(receipt["message"].as_str().unwrap().contains("interrupted"));
    let ack = format!("ack?ticket={}", receipt["id"].as_str().unwrap());
    browser.request("POST", &ack, 200);
    assert!(root.join("archive").exists());
    drop(browser);
    let browser = Browser::open(&root);
    let saved = browser.request("GET", "saved", 200);
    let id = saved[0]["id"].as_u64().unwrap();
    let delete = browser.confirm_path(&browser.prepare(id));
    thread::sleep(Duration::from_secs(3));
    browser.request("POST", &delete, 202);
    assert_eq!(browser.receipt()["success"], true);
    assert!(!root.join("archive").exists());
}

#[test]
fn a_second_cleanup_waits_its_turn_and_reports_both() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("work");
    for dir in ["first", "second", "third", "keep"] {
        fs::create_dir_all(root.join(dir)).unwrap();
        for n in 0..if dir == "first" { 20000 } else { 4000 } {
            fs::write(root.join(format!("{dir}/{n}")), []).unwrap();
        }
    }
    let _socket = std::os::unix::net::UnixListener::bind(root.join("first/socket")).unwrap();
    let browser = Browser::open(&root);
    let signal = |name: &str| {
        let worker = format!("cleanup-worker .*{}", root.display());
        let status = Command::new("pkill").args([name, "-f", &worker]).status();
        assert!(status.unwrap().success());
    };
    for name in ["first", "second", "third"] {
        let id = browser.save(name);
        let delete = browser.confirm_path(&browser.prepare(id));
        thread::sleep(Duration::from_secs(3));
        browser.request("POST", &delete, 202);
        if name == "first" {
            signal("-STOP");
        }
        assert_eq!(browser.request("GET", "saved", 200), serde_json::json!([]));
        assert_eq!(browser.request("GET", "cleanup", 200)["state"], "running");
    }
    assert!(root.join("second/0").exists() && root.join("third/0").exists());
    signal("-CONT");
    let receipt = browser.receipt();
    let detail = receipt["detail"].as_str().unwrap();
    assert!(detail.contains("Unix socket"), "{detail}");
    assert!(!root.join("second").exists() && !root.join("third").exists());
    assert_eq!(fs::read_dir(root.join("first")).unwrap().count(), 1);
    assert_eq!(fs::read_dir(root.join("keep")).unwrap().count(), 4000);
    let saved = Browser::open(&root).request("GET", "saved", 200);
    assert_eq!(saved.as_array().unwrap().len(), 1);
    assert_eq!(saved[0]["name"], "first");
}

#[test]
fn collecting_during_cleanup_survives_its_end() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("work");
    for dir in ["archive", "later"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    for n in 0..5000 {
        fs::write(root.join(format!("archive/{n}")), []).unwrap();
    }
    let _socket = std::os::unix::net::UnixListener::bind(root.join("archive/socket")).unwrap();
    let browser = Browser::open(&root);
    let later = browser.save("later");
    let archive = browser.save("archive");
    let delete = browser.confirm_path(&browser.prepare(archive));
    thread::sleep(Duration::from_secs(3));
    browser.request("POST", &delete, 202);
    assert_eq!(browser.request("GET", "saved", 200), serde_json::json!([]));
    let saved = browser.request("POST", &format!("saved?ids={later}"), 200);
    assert_eq!(saved[0]["name"], "later");
    assert_eq!(browser.request("GET", "cleanup", 200)["state"], "running");
    browser.receipt();
    let reopened = Browser::open(&root);
    let saved = reopened.request("GET", "saved", 200);
    let names: Vec<_> = saved
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["name"])
        .collect();
    assert_eq!(names, ["later", "archive"]);
    assert!(root.join("later").exists());
}

#[test]
fn cleanup_removes_live_contents_even_when_a_nested_edit_is_newer_than_the_map() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("work");
    let folder = root.join("archive");
    let nested = folder.join("nested");
    fs::create_dir_all(&nested).unwrap();
    let file = nested.join("existing");
    fs::write(&file, [1; 8192]).unwrap();
    fs::write(root.join("keep"), "outside the selection").unwrap();
    let browser = Browser::open(&root);
    let id = browser.save("archive");
    let indexed = browser.completed_view();
    let before = indexed["current"]["modified"].as_u64().unwrap();
    fs::File::open(&file)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(before + 60))
        .unwrap();
    let latest = Browser::open(&root);
    assert_eq!(latest.completed_view()["current"]["modified"], before + 60);
    let plan = browser.request("POST", &format!("prepare?ids={id}"), 200);
    assert_eq!(browser.completed_view()["current"]["modified"], before);
    let delete = browser.confirm_path(plan["ticket"].as_str().unwrap());
    thread::sleep(Duration::from_secs(3));
    browser.request("POST", &delete, 202);
    assert_eq!(browser.receipt()["success"], true);
    assert!(!folder.exists());
    assert_eq!(
        fs::read_to_string(root.join("keep")).unwrap(),
        "outside the selection"
    );
}

#[test]
fn cleanup_keeps_files_created_after_approval_and_never_follows_a_link() {
    let tmp = tempdir().unwrap();
    let outside = tmp.path().join("keep");
    fs::write(&outside, "untouched").unwrap();
    let mut cases = Vec::new();
    for name in ["unchanged", "changed", "still reviewing"] {
        let root = tmp.path().join(name);
        let folder = root.join("archive");
        fs::create_dir_all(folder.join("nested")).unwrap();
        fs::write(folder.join("nested/data"), [7; 16384]).unwrap();
        symlink(&outside, folder.join("link")).unwrap();
        let browser = Browser::open(&root);
        let id = browser.save("archive");
        let ticket = browser.prepare(id);
        cases.push((browser, folder, ticket));
    }
    let (review, untouched, ticket) = cases.pop().unwrap();
    let (modified, folder, changed_ticket) = cases.pop().unwrap();
    let (browser, original, original_ticket) = cases.pop().unwrap();
    let path = browser.request("GET", "saved", 200)[0]["path"]
        .as_str()
        .unwrap()
        .to_owned();
    let delete = browser.confirm_path(&original_ticket);
    let confirm = modified.confirm_path(&changed_ticket);
    fs::write(folder.join("nested/new"), "created during countdown").unwrap();
    thread::sleep(Duration::from_secs(3));
    let just_confirmed = review.confirm_path(&ticket);
    review.request("POST", &just_confirmed, 422);
    assert!(untouched.join("nested/data").exists());
    modified.request("POST", &confirm, 202);
    let rejected = modified.receipt();
    assert_eq!(rejected["success"], false);
    assert!(
        rejected["detail"]
            .as_str()
            .unwrap()
            .contains("Added after you confirmed")
    );
    assert!(!folder.join("nested/data").exists() && folder.join("nested/new").exists());
    assert_eq!(
        Browser::open(folder.parent().unwrap()).request("GET", "saved", 200)[0]["name"],
        "archive"
    );
    browser.request("POST", &delete, 202);
    let result = browser.receipt();
    assert_eq!(result["success"], true);
    assert!(!original.exists());
    assert_eq!(fs::read_to_string(outside).unwrap(), "untouched");
    let mut browser = browser;
    let old = std::mem::take(&mut browser.epoch);
    assert_eq!(browser.completed_view()["total"], 0);
    browser.epoch = old;
    browser.request("POST", &delete, 409);
    browser.request("GET", "view", 409);
    let query = serde_urlencoded::to_string([("path", path)]).unwrap();
    let location = browser.request("GET", &format!("resolve?{query}"), 200);
    assert_eq!(location["id"], 0);
    browser.epoch = location["epoch"].as_str().unwrap().to_owned();
    assert_eq!(browser.request("GET", "saved", 200), serde_json::json!([]));
}

#[test]
fn cleanup_outlives_the_server_and_browsing_stays_available_until_the_receipt() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("work");
    fs::create_dir_all(root.join("projects")).unwrap();
    fs::create_dir_all(root.join("archive/nested")).unwrap();
    for n in 0..5000 {
        fs::write(root.join(format!("archive/nested/{n}")), []).unwrap();
    }
    fs::write(root.join("archive/nested/old"), [5; 8192]).unwrap();
    fs::write(root.join("projects/keep"), "still here").unwrap();
    let browser = Browser::open(&root);
    let id = browser.save("archive");
    let before = browser.completed_view();
    let old = browser.request("GET", "saved", 200)[0].clone();
    let timeline = "view?timeline=true&older_than=30&search=old";
    browser.request("GET", "view?timeline=true", 400);
    let preview = browser.request("GET", timeline, 200);
    assert_eq!(
        preview["timeline"][0],
        fs::metadata(root.join("archive/nested/old"))
            .unwrap()
            .blocks()
            * 512
    );
    let nested = browser.request("GET", &format!("view?id={id}"), 200)["items"][0]["id"].clone();
    let delete = browser.confirm_path(&browser.prepare(id));
    thread::sleep(Duration::from_secs(3));
    assert_eq!(browser.request("POST", &delete, 202)["state"], "running");
    let state_dir = fs::File::open(tmp.path().join("state/diskbloom")).unwrap();
    state_dir.lock().unwrap();
    assert_eq!(browser.request("GET", "cleanup", 200)["state"], "running");
    let during = browser.request("GET", "view?limit=1", 200);
    assert_eq!(during["items"][0]["name"], "projects");
    assert_eq!(during["total"], 1);
    assert_eq!(during["chart"][0]["name"], "projects");
    assert_eq!(during["chart"].as_array().unwrap().len(), 1);
    assert_eq!(during["current"]["files"], 1);
    assert_eq!(during["current"]["dirs"], 1);
    assert_eq!(
        during["current"]["bytes"].as_u64().unwrap(),
        before["current"]["bytes"].as_u64().unwrap() - old["bytes"].as_u64().unwrap()
    );
    assert_eq!(browser.request("GET", "view?search=old", 200)["total"], 0);
    let during_preview = browser.request("GET", timeline, 200);
    assert_eq!(during_preview["timeline"][0], 0);
    assert_eq!(during_preview["matched_bytes"], 0);
    assert_eq!(
        browser.request("GET", &format!("view?id={nested}"), 200)["current"]["id"],
        0
    );
    assert_eq!(
        browser.request("GET", &format!("collect?ids={id},{nested}"), 200),
        serde_json::json!([])
    );
    assert_eq!(browser.request("GET", "saved", 200), serde_json::json!([]));
    let found = browser.request("GET", "view?search=keep", 200);
    assert_eq!(found["items"][0]["name"], "keep");
    browser.request("POST", &delete, 403);
    drop(browser);
    let reopened = Browser::open(&root);
    assert_eq!(reopened.request("GET", "cleanup", 200)["state"], "running");
    drop(state_dir);
    let receipt = reopened.receipt();
    assert_eq!(receipt["success"], true);
    assert!(
        receipt["message"]
            .as_str()
            .unwrap()
            .contains("5,003 entries")
    );
    assert!(!root.join("archive").exists());
    assert_eq!(
        fs::read_to_string(root.join("projects/keep")).unwrap(),
        "still here"
    );
    let next = Browser::open(&root);
    assert_eq!(next.receipt(), receipt);
    next.request("POST", "ack?ticket=wrong", 200);
    assert_eq!(next.receipt(), receipt);
    next.request(
        "POST",
        &format!("ack?ticket={}", receipt["id"].as_str().unwrap()),
        200,
    );
    assert_eq!(next.request("GET", "cleanup", 200)["state"], "idle");
    assert_eq!(next.request("GET", "saved", 200), serde_json::json!([]));
}
