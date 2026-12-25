use super::{Scan, Store};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};

type Paths = Arc<[Vec<u8>]>;

#[derive(Default)]
pub(super) struct Previews {
    next_id: u64,
    running: BTreeMap<u64, Paths>,
    maps: Vec<Weak<Scan>>,
}

#[derive(Default)]
pub(crate) struct Preview {
    hidden: BTreeMap<u64, Paths>,
    rendered: Option<Arc<Scan>>,
}

impl Previews {
    pub fn register(&mut self, scan: &Arc<Scan>) {
        self.maps.retain(|source| source.strong_count() > 0);
        scan.preview
            .lock()
            .unwrap()
            .hidden
            .clone_from(&self.running);
        self.maps.push(Arc::downgrade(scan));
    }

    fn change(&mut self, id: u64, paths: &Paths) {
        for scan in self.maps.iter().filter_map(Weak::upgrade) {
            let mut preview = scan.preview.lock().unwrap();
            if paths.is_empty() {
                preview.hidden.remove(&id);
            } else {
                preview.hidden.insert(id, paths.clone());
            }
            preview.rendered = None;
        }
    }
}

impl Scan {
    pub(super) fn visible(self: &Arc<Self>) -> Arc<Self> {
        let mut preview = self.preview.lock().unwrap();
        if preview.hidden.is_empty() {
            return self.clone();
        }
        if let Some(rendered) = &preview.rendered {
            return rendered.clone();
        }
        let paths = preview
            .hidden
            .values()
            .flat_map(|paths| paths.iter().map(Vec::as_slice));
        let rendered = Arc::new(self.without(paths));
        preview.rendered = Some(rendered.clone());
        rendered
    }
}

pub(super) struct Handoff<'a> {
    store: &'a Mutex<Store>,
    id: u64,
}

impl<'a> Handoff<'a> {
    pub fn begin(store: &'a Mutex<Store>, paths: Vec<Vec<u8>>) -> Self {
        let previews = &mut store.lock().unwrap().previews;
        previews.next_id += 1;
        let id = previews.next_id;
        let paths = Paths::from(paths);
        previews.change(id, &paths);
        previews.running.insert(id, paths);
        Self { store, id }
    }

    pub fn finish(self, removed: Vec<Vec<u8>>) {
        let previews = &mut self.store.lock().unwrap().previews;
        previews.running.remove(&self.id);
        previews.change(self.id, &Paths::from(removed));
    }
}

impl Drop for Handoff<'_> {
    fn drop(&mut self) {
        let previews = &mut self.store.lock().unwrap().previews;
        if previews.running.remove(&self.id).is_some() {
            previews.change(self.id, &Paths::default());
        }
    }
}
