//! Which columns of chunks are loaded: those around an anchor (the camera),
//! made on worker threads, nearest first, and let go again once the anchor
//! has moved well away from them.
//!
//! The unit is a column (every chunk stacked over one chunk square): the
//! worker that makes it knows from the column's heights which chunks of
//! the stack hold ground, so nothing on the main thread has to.
//!
//! Columns near the anchor are made in full detail (caves and all);
//! further out a cheaper version does, and is made again in detail when
//! the anchor comes near (see `StreamRadius::detail`).
//!
//! Nothing here knows about GL or chunks: the work a column takes is a
//! function handed in, and its result is passed back as it is.

use std::{
    collections::{BinaryHeap, HashMap, HashSet},
    cmp::Reverse,
    panic::{self, AssertUnwindSafe},
    sync::{
        mpsc::{self, Receiver, Sender},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use super::CHUNK_SIZE;

/// A column of chunks, by its chunk square `(x, z)`.
pub type ColumnKey = (i32, i32);

/// How far around the anchor columns load: up to `load` metres from the
/// anchor to the nearest point of their square, and stay loaded until
/// `unload`. Up to `detail` they are made in full detail.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamRadius {
    pub load: f64,
    pub unload: f64,
    pub detail: f64,
}

impl StreamRadius {
    /// The radii at the graphics settings' High (`view`).
    pub const DEFAULT: Self = Self {
        load: 720.0,
        unload: 720.0 + CHUNK_SIZE as f64,
        detail: 300.0,
    };

    /// The radii the graphics settings ask for (`view`): columns stay
    /// loaded a column's width past where they load.
    pub fn current() -> Self {
        let knobs = crate::core::graphics::engine();
        let load = knobs.load_distance as f64;
        Self {
            load,
            unload: load + CHUNK_SIZE as f64,
            detail: (knobs.detail_distance as f64).min(load),
        }
    }
}

/// A column to make, and whether in full detail.
type Job = (ColumnKey, bool);

/// Distance in metres from `(x, z)` to the nearest point of `column`'s
/// square.
pub fn column_distance(column: ColumnKey, x: f64, z: f64) -> f64 {
    let size = CHUNK_SIZE as f64;
    let gap = |p: f64, c: i32| {
        let min = c as f64 * size;
        (min - p).max(p - (min + size)).max(0.0)
    };
    gap(x, column.0).hypot(gap(z, column.1))
}

struct Queue {
    /// Columns waiting for a worker, nearest first (distance in
    /// centimetres, so it orders as an integer).
    pending: BinaryHeap<Reverse<(u64, Job)>>,
    /// Columns the main thread still wants: a worker skips a queued column
    /// that has dropped out of it.
    wanted: HashSet<ColumnKey>,
    stop: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
}

/// Loads columns around an anchor on worker threads; see the module.
pub struct Streamer<R> {
    shared: Arc<Shared>,
    /// What the workers made, or `None` where making it panicked.
    results: Receiver<(Job, Option<R>)>,
    radius: StreamRadius,
    /// Columns handed out and not back yet (queued or being made), and
    /// whether they were asked for in detail.
    requested: HashMap<ColumnKey, bool>,
    /// Columns whose result was taken, and whether it was in detail.
    loaded: HashMap<ColumnKey, bool>,
    /// The columns the anchors were in at the last update.
    anchor: Option<Vec<ColumnKey>>,
}

impl<R: Send + 'static> Streamer<R> {
    /// Columns asked for and not back yet (their chunks, meshes and
    /// colliders wait in the channel once made), and columns loaded.
    pub fn memory_report(&self, report: &mut crate::core::memory::Report) {
        report.add("terrain", "streaming: columns in flight", self.requested.len(), 0);
        report.add("terrain", "streaming: columns loaded", self.loaded.len(), 0);
    }
}

impl<R: Send + 'static> Streamer<R> {
    /// Start `workers` threads that make columns with `make`.
    pub fn new(
        workers: usize,
        radius: StreamRadius,
        make: impl Fn(ColumnKey, bool) -> R + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                pending: BinaryHeap::new(),
                wanted: HashSet::new(),
                stop: false,
            }),
            ready: Condvar::new(),
        });
        let (tx, results) = mpsc::channel();
        let make = Arc::new(make);
        for _ in 0..workers.max(1) {
            let (shared, tx, make) = (shared.clone(), tx.clone(), make.clone());
            thread::spawn(move || Self::work(&shared, &tx, &*make));
        }
        Self {
            shared,
            results,
            radius,
            requested: HashMap::new(),
            loaded: HashMap::new(),
            anchor: None,
        }
    }

    /// Worker threads to use on this machine: all cores but the main
    /// thread's, at least two.
    pub fn default_workers() -> usize {
        thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1))
            .unwrap_or(2)
            .max(2)
    }

    fn work(
        shared: &Shared,
        tx: &Sender<(Job, Option<R>)>,
        make: &(dyn Fn(ColumnKey, bool) -> R + Sync),
    ) {
        loop {
            let (column, detail) = {
                let mut queue = shared.queue.lock().unwrap();
                loop {
                    if queue.stop {
                        return;
                    }
                    match queue.pending.pop() {
                        Some(Reverse((_, job))) if queue.wanted.contains(&job.0) => break job,
                        // No longer wanted: the main thread has forgotten it.
                        Some(_) => continue,
                        None => queue = shared.ready.wait(queue).unwrap(),
                    }
                }
            };
            // A column that panics (a script's source, say) must not take
            // the worker with it: the panic hook has reported it, and the
            // main thread hears it failed.
            let made = panic::catch_unwind(AssertUnwindSafe(|| make(column, detail))).ok();
            if tx.send(((column, detail), made)).is_err() {
                return;
            }
        }
    }

    pub fn radius(&self) -> StreamRadius {
        self.radius
    }

    /// Load to other radii from the next `update` on: columns now in
    /// reach are queued, those past the new unload radius dropped.
    pub fn set_radius(&mut self, radius: StreamRadius) {
        if self.radius != radius {
            self.radius = radius;
            // Worked out afresh, wherever the anchor is.
            self.anchor = None;
        }
    }

    /// Follow the anchor to world `(x, z)`: columns now in reach are
    /// queued (nearest first), and those out of reach are dropped. Returns
    /// the loaded columns to let go of; they count as unloaded from now on.
    pub fn update(&mut self, x: f64, z: f64) -> Vec<ColumnKey> {
        self.update_many(&[[x, z]])
    }

    /// Like `update`, around several anchors at once (a server: every
    /// player): a column is in reach when it is near any of them, and
    /// nearest to any of them first.
    pub fn update_many(&mut self, anchors: &[[f64; 2]]) -> Vec<ColumnKey> {
        let column_of = |[x, z]: [f64; 2]| ((x / CHUNK_SIZE as f64).floor() as i32, (z / CHUNK_SIZE as f64).floor() as i32);
        let heres: Vec<ColumnKey> = anchors.iter().map(|a| column_of(*a)).collect();
        // Within a column nothing changes but the order, which is decided
        // when an anchor enters it: no need to redo it every frame.
        if self.anchor.as_ref() == Some(&heres) {
            return Vec::new();
        }
        self.anchor = Some(heres.clone());
        let nearest = |column: ColumnKey| anchors.iter().map(|[x, z]| column_distance(column, *x, *z)).fold(f64::MAX, f64::min);
        let reach = (self.radius.unload / CHUNK_SIZE as f64).ceil() as i32 + 1;
        let mut wanted = HashSet::new();
        let mut pending = BinaryHeap::new();
        // Columns to (re)make, and in detail or not.
        let mut jobs: HashMap<ColumnKey, bool> = HashMap::new();
        let mut seen = HashSet::new();
        for here in &heres {
            for dz in -reach..=reach {
                for dx in -reach..=reach {
                    let column = (here.0 + dx, here.1 + dz);
                    if !seen.insert(column) {
                        continue;
                    }
                    let distance = nearest(column);
                    if distance <= self.radius.load {
                        wanted.insert(column);
                        let detail = distance <= self.radius.detail;
                        let have = self.loaded.get(&column).copied().max(self.requested.get(&column).copied());
                        // Missing, or made without the detail it now needs.
                        if have.is_none_or(|have| detail && !have) {
                            jobs.insert(column, detail);
                        }
                    }
                }
            }
        }
        // Keep what is loaded or on its way while it is within the unload
        // radius (so stepping back and forth over an edge reloads
        // nothing); still wanted, a queued column keeps its place too.
        let mut unload = Vec::new();
        for &column in self.loaded.keys() {
            if nearest(column) > self.radius.unload {
                unload.push(column);
            }
        }
        for column in &unload {
            self.loaded.remove(column);
        }
        let mut queue = self.shared.queue.lock().unwrap();
        // Requested columns between the radii stay wanted.
        for &column in self.requested.keys() {
            if nearest(column) <= self.radius.unload {
                wanted.insert(column);
            }
        }
        // Requested but not wanted any more: a worker will skip it, or its
        // result is dropped when it comes.
        self.requested.retain(|column, _| wanted.contains(column));
        // Queued columns are ordered afresh from where the anchors are now
        // (asked for in detail if either asks for it).
        for Reverse((_, (column, detail))) in queue.pending.drain() {
            if wanted.contains(&column) {
                let job = jobs.entry(column).or_insert(detail);
                *job |= detail;
            }
        }
        for (column, detail) in jobs {
            pending.push(Reverse(((nearest(column) * 100.0) as u64, (column, detail))));
            let asked = self.requested.entry(column).or_insert(detail);
            *asked |= detail;
        }
        queue.pending = pending;
        queue.wanted = wanted;
        drop(queue);
        self.shared.ready.notify_all();
        unload.sort_unstable();
        unload
    }

    /// Hand the columns made since the last call that are still wanted to
    /// `take`, one by one, for up to `budget` of time spent in `take` and
    /// here (at least one, if any is ready). What is left waits in the
    /// channel for the next call.
    pub fn receive(&mut self, budget: Duration, mut take: impl FnMut(ColumnKey, R)) {
        let start = Instant::now();
        while let Some((column, result)) = self.next_result() {
            take(column, result);
            if start.elapsed() >= budget {
                break;
            }
        }
    }

    /// The next column made that is still wanted, with its bookkeeping
    /// done (it counts as loaded from here on).
    fn next_result(&mut self) -> Option<(ColumnKey, R)> {
        while let Ok(((column, detail), result)) = self.results.try_recv() {
            let Some(&asked) = self.requested.get(&column) else {
                // Dropped while it was being made.
                continue;
            };
            let Some(result) = result else {
                // Making it failed: no longer in flight, and asked for again
                // once the anchor moves on to another column.
                log::error!("terrain column {column:?} could not be made");
                if detail == asked {
                    self.requested.remove(&column);
                }
                continue;
            };
            if self.loaded.get(&column) == Some(&true) {
                // Made less detailed than what is there already.
                continue;
            }
            if detail == asked {
                self.requested.remove(&column);
            }
            // Delivered again in detail, it replaces what was there.
            self.loaded.insert(column, detail);
            return Some((column, result));
        }
        None
    }

    /// The columns loaded and whether in detail, to hand on to a streamer
    /// that takes over (see `adopt`); this one counts as having none.
    pub fn take_loaded(&mut self) -> HashMap<ColumnKey, bool> {
        std::mem::take(&mut self.loaded)
    }

    /// Count `loaded` as loaded already (another streamer made them): only
    /// what is missing is made, and they are let go as usual.
    pub fn adopt(&mut self, loaded: HashMap<ColumnKey, bool>) {
        self.loaded.extend(loaded);
        self.anchor = None;
    }

    /// Whether `column` is loaded (its result was taken).
    pub fn is_loaded(&self, column: ColumnKey) -> bool {
        self.loaded.contains_key(&column)
    }

    /// Whether `column` is loaded in full detail.
    pub fn is_detailed(&self, column: ColumnKey) -> bool {
        self.loaded.get(&column) == Some(&true)
    }

    /// Columns queued or being made.
    pub fn in_flight(&self) -> usize {
        self.requested.len()
    }

    pub fn loaded_count(&self) -> usize {
        self.loaded.len()
    }
}

impl<R> Drop for Streamer<R> {
    fn drop(&mut self) {
        // The workers finish the column at hand and stop; what they make
        // after this goes nowhere.
        self.shared.queue.lock().unwrap().stop = true;
        self.shared.ready.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for<R: Send + 'static>(streamer: &mut Streamer<R>, count: usize) -> Vec<(ColumnKey, R)> {
        let start = Instant::now();
        let mut got = Vec::new();
        while got.len() < count && start.elapsed() < Duration::from_secs(10) {
            streamer.receive(Duration::from_secs(1), |c, r| got.push((c, r)));
            thread::sleep(Duration::from_millis(1));
        }
        got
    }

    fn within(radius: f64, x: f64, z: f64) -> usize {
        let reach = (radius / CHUNK_SIZE as f64).ceil() as i32 + 2;
        let mut n = 0;
        for cz in -reach..=reach {
            for cx in -reach..=reach {
                let column = (cx + (x / 128.0).floor() as i32, cz + (z / 128.0).floor() as i32);
                if column_distance(column, x, z) <= radius {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn the_distance_to_a_column_is_to_its_nearest_point() {
        assert_eq!(column_distance((0, 0), 64.0, 64.0), 0.0);
        assert_eq!(column_distance((1, 0), 100.0, 64.0), 28.0);
        assert_eq!(column_distance((-1, -1), 3.0, 4.0), 5.0);
    }

    #[test]
    fn columns_around_several_anchors_load_and_go_with_them() {
        let radius = StreamRadius { load: 200.0, unload: 300.0, detail: 0.0 };
        let mut streamer = Streamer::new(3, radius, |column, _| column);
        let (a, b) = ([10.0, 10.0], [5000.0, -3000.0]);
        assert!(streamer.update_many(&[a, b]).is_empty());
        let expected = within(200.0, a[0], a[1]) + within(200.0, b[0], b[1]);
        let got = wait_for(&mut streamer, expected);
        assert_eq!(got.len(), expected);
        assert!(got.iter().all(|(c, _)| column_distance(*c, a[0], a[1]) <= 200.0 || column_distance(*c, b[0], b[1]) <= 200.0));
        // The second anchor gone: its columns are let go, the first's stay.
        let unload = streamer.update_many(&[a]);
        assert_eq!(unload.len(), within(200.0, b[0], b[1]));
        assert!(unload.iter().all(|c| column_distance(*c, b[0], b[1]) <= 200.0));
    }

    #[test]
    fn columns_around_the_anchor_load_once_each() {
        let radius = StreamRadius { load: 300.0, unload: 428.0, detail: 0.0 };
        let mut streamer = Streamer::new(3, radius, |column, _| column);
        assert!(streamer.update(10.0, 10.0).is_empty());
        let expected = within(300.0, 10.0, 10.0);
        let got = wait_for(&mut streamer, expected);
        assert_eq!(got.len(), expected);
        let unique: HashSet<_> = got.iter().map(|(c, _)| *c).collect();
        assert_eq!(unique.len(), expected);
        assert!(got.iter().all(|(c, r)| c == r && column_distance(*c, 10.0, 10.0) <= 300.0));
        // Nothing more comes for the same place.
        streamer.update(20.0, 30.0);
        thread::sleep(Duration::from_millis(50));
        let mut more = 0;
        streamer.receive(Duration::from_secs(1), |_, _| more += 1);
        assert_eq!(more, 0);
        assert_eq!(streamer.in_flight(), 0);
    }

    #[test]
    fn a_new_radius_loads_more_and_lets_go_of_what_is_past_it() {
        let near = StreamRadius { load: 200.0, unload: 328.0, detail: 0.0 };
        let far = StreamRadius { load: 400.0, unload: 528.0, detail: 0.0 };
        let mut streamer = Streamer::new(3, near, |column, _| column);
        streamer.update(10.0, 10.0);
        let first = wait_for(&mut streamer, within(200.0, 10.0, 10.0));
        // Farther: the columns between the radii come, the rest stay.
        streamer.set_radius(far);
        assert!(streamer.update(10.0, 10.0).is_empty());
        let more = wait_for(&mut streamer, within(400.0, 10.0, 10.0) - first.len());
        assert!(more.iter().all(|(c, _)| column_distance(*c, 10.0, 10.0) > 200.0));
        // Nearer again: what lies past the new unload radius goes.
        streamer.set_radius(near);
        let unload = streamer.update(10.0, 10.0);
        assert!(!unload.is_empty());
        assert!(unload.iter().all(|c| column_distance(*c, 10.0, 10.0) > 328.0));
        assert_eq!(streamer.loaded_count(), within(328.0, 10.0, 10.0));
    }

    #[test]
    fn the_nearest_columns_come_first() {
        let radius = StreamRadius { load: 500.0, unload: 600.0, detail: 0.0 };
        // One worker, so the order is the queue's.
        let mut streamer = Streamer::new(1, radius, |column, _| column);
        streamer.update(-500.0, 900.0);
        let got = wait_for(&mut streamer, within(500.0, -500.0, 900.0));
        let distances: Vec<f64> = got.iter().map(|(c, _)| column_distance(*c, -500.0, 900.0)).collect();
        assert!(distances.windows(2).all(|w| w[0] <= w[1] + 1e-9), "{distances:?}");
    }

    #[test]
    fn columns_unload_past_the_unload_radius_and_not_before() {
        let radius = StreamRadius { load: 200.0, unload: 400.0, detail: 0.0 };
        let mut streamer = Streamer::new(2, radius, |column, _| column);
        streamer.update(0.0, 0.0);
        wait_for(&mut streamer, within(200.0, 0.0, 0.0));
        // A step past the load radius: everything stays.
        assert!(streamer.update(150.0, 0.0).is_empty());
        let start = Instant::now();
        while streamer.in_flight() > 0 && start.elapsed() < Duration::from_secs(10) {
            streamer.receive(Duration::from_secs(1), |_, _| {});
            thread::sleep(Duration::from_millis(1));
        }
        // Far away: all columns behind are let go, and only those.
        let unloaded = streamer.update(5000.0, 0.0);
        assert!(!unloaded.is_empty());
        assert!(unloaded.iter().all(|c| column_distance(*c, 5000.0, 0.0) > 400.0));
        assert!(unloaded.iter().all(|c| !streamer.is_loaded(*c)));
        let got = wait_for(&mut streamer, within(200.0, 5000.0, 0.0));
        assert!(got.iter().all(|(c, _)| column_distance(*c, 5000.0, 0.0) <= 200.0));
        assert_eq!(streamer.loaded_count(), within(200.0, 5000.0, 0.0));
    }

    #[test]
    fn columns_left_behind_while_queued_are_not_delivered() {
        let radius = StreamRadius { load: 600.0, unload: 700.0, detail: 0.0 };
        // Slow workers, so most columns are still queued when the anchor
        // jumps away.
        let mut streamer = Streamer::new(1, radius, |column, _| {
            thread::sleep(Duration::from_millis(2));
            column
        });
        streamer.update(0.0, 0.0);
        streamer.update(100_000.0, 0.0);
        let got = wait_for(&mut streamer, within(600.0, 100_000.0, 0.0));
        assert!(got.iter().all(|(c, _)| column_distance(*c, 100_000.0, 0.0) <= 600.0));
    }

    #[test]
    fn a_column_that_panics_is_given_up_and_the_workers_go_on() {
        let radius = StreamRadius { load: 300.0, unload: 428.0, detail: 0.0 };
        // One worker: were it to die, nothing more would come.
        let mut streamer = Streamer::new(1, radius, |column: ColumnKey, _| {
            if column == (0, 0) {
                panic!("bad column");
            }
            column
        });
        streamer.update(10.0, 10.0);
        let expected = within(300.0, 10.0, 10.0) - 1;
        let got = wait_for(&mut streamer, expected);
        assert_eq!(got.len(), expected);
        assert!(got.iter().all(|(c, _)| *c != (0, 0)));
        let start = Instant::now();
        while streamer.in_flight() > 0 && start.elapsed() < Duration::from_secs(10) {
            streamer.receive(Duration::from_secs(1), |_, _| {});
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(streamer.in_flight(), 0);
        assert!(!streamer.is_loaded((0, 0)));
    }

    #[test]
    fn the_budget_counts_the_time_taking_the_columns() {
        let radius = StreamRadius { load: 300.0, unload: 428.0, detail: 0.0 };
        let mut streamer = Streamer::new(2, radius, |column, _| column);
        streamer.update(10.0, 10.0);
        let expected = within(300.0, 10.0, 10.0);
        // Let every column be made before taking any.
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(20));
            if streamer.shared.queue.lock().unwrap().pending.is_empty() {
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
        // Taking one is slower than the budget: one per call, the rest
        // stays for the next calls.
        let mut got = Vec::new();
        streamer.receive(Duration::from_millis(1), |c, _| {
            thread::sleep(Duration::from_millis(5));
            got.push(c);
        });
        assert_eq!(got.len(), 1);
        while got.len() < expected && start.elapsed() < Duration::from_secs(10) {
            streamer.receive(Duration::from_secs(1), |c, _| got.push(c));
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(got.len(), expected);
        assert_eq!(streamer.in_flight(), 0);
    }

    #[test]
    fn adopted_columns_are_not_made_again() {
        let radius = StreamRadius { load: 300.0, unload: 428.0, detail: 100.0 };
        let mut first = Streamer::new(2, radius, |column, detail| (column, detail));
        first.update(10.0, 10.0);
        let expected = within(300.0, 10.0, 10.0);
        wait_for(&mut first, expected);
        let loaded = first.take_loaded();
        assert_eq!(loaded.len(), expected);
        drop(first);
        let mut second = Streamer::new(2, radius, |column, detail| (column, detail));
        let adopted: HashSet<ColumnKey> = loaded.keys().copied().collect();
        second.adopt(loaded);
        assert!(second.update(10.0, 10.0).is_empty());
        assert_eq!(second.in_flight(), 0);
        assert_eq!(second.loaded_count(), expected);
        // Moving on, only the new columns come.
        second.update(300.0, 10.0);
        let start = Instant::now();
        let mut got = Vec::new();
        while start.elapsed() < Duration::from_secs(10) && second.in_flight() > 0 {
            second.receive(Duration::from_secs(1), |c, _| got.push(c));
            thread::sleep(Duration::from_millis(1));
        }
        assert!(!got.is_empty());
        // New columns, or adopted ones made again in detail.
        assert!(got.iter().all(|c| !adopted.contains(c) || column_distance(*c, 300.0, 10.0) <= 100.0));
    }

    #[test]
    fn columns_coming_near_are_made_again_in_detail() {
        let radius = StreamRadius { load: 400.0, unload: 500.0, detail: 100.0 };
        let mut streamer = Streamer::new(2, radius, |column, detail| (column, detail));
        streamer.update(0.0, 0.0);
        let got = wait_for(&mut streamer, within(400.0, 0.0, 0.0));
        for (column, (_, detail)) in &got {
            assert_eq!(*detail, column_distance(*column, 0.0, 0.0) <= 100.0, "{column:?}");
        }
        // 600 m on, the columns around (4, 0) come near: each comes once
        // more, in detail, and nothing else does.
        let target = (600.0, 0.0);
        streamer.update(target.0, target.1);
        let start = Instant::now();
        let mut again = Vec::new();
        while start.elapsed() < Duration::from_secs(10) && streamer.in_flight() > 0 {
            streamer.receive(Duration::from_secs(1), |c, r| again.push((c, r)));
            thread::sleep(Duration::from_millis(1));
        }
        for (column, (_, detail)) in &again {
            let near = column_distance(*column, target.0, target.1) <= 100.0;
            assert_eq!(*detail, near, "{column:?}");
        }
        let near = again.iter().filter(|(_, (_, detail))| *detail).count();
        assert_eq!(near, within(100.0, target.0, target.1));
        for (column, _) in &again {
            if column_distance(*column, target.0, target.1) <= 100.0 {
                assert!(streamer.is_detailed(*column));
            }
        }
    }
}
