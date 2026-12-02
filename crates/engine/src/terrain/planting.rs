//! Where scattered models grow, worked out off the main thread: sampling a
//! world's height and chances for every spot of a chunk took several
//! milliseconds per chunk and layer on the frame that planted it.
//!
//! The terrain asks for the placements of a chunk and output (`take`) and
//! picks them up a frame or more later (`take`); the instances and their
//! colliders are made on the main thread from them, as before.
//!
//! Where a GPU can (`generate::available`: not on a dedicated server, which
//! has none and works everything out on the CPU), a worker bakes the
//! ground the graph reads instead and the GPU lays the points
//! (`graph::gpu`, `generate`): for dense outputs (grass) the ground is
//! asked far less often. Sparse ones (a few trees on a chunk) stay on the
//! CPU, which is quicker for them (`GpuPlan::worth_it`).

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        mpsc::{self, Receiver},
        Arc, Condvar, Mutex, OnceLock,
    },
};

use super::{
    scatter::{
        detail::{cell_rect, CellKey},
        generate::{self, Generation},
        graph::{
            evaluate,
            gpu::{GpuPlan, GroundBake},
            Evaluation, NodeId, Placement, Rect, ScatterGraph,
        },
        ScatterSpec,
    },
    source::ChunkCoord,
    TerrainSource, CHUNK_SIZE_FLOAT,
};

/// Worker threads (the chunk loaders have their own): a quarter of the
/// cores, 2 to 4.
fn workers() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get() / 4).clamp(2, 4)
}

/// The jobs waiting for a worker: chunks first (the far models wait for
/// them, see `far_scatter`), then detail cells (grass, near the camera
/// only), each the one nearest the camera first. Closed when the
/// `Planting` goes.
#[derive(Default)]
struct Queue {
    waiting: Mutex<Waiting>,
    ready: Condvar,
}

#[derive(Default)]
struct Waiting {
    chunks: Vec<Job>,
    cells: Vec<Job>,
    /// The camera on the ground, as last told (`Planting::set_eye`).
    eye: [f32; 2],
    closed: bool,
}

impl Waiting {
    /// The job of `jobs` nearest `eye`, taken out.
    fn nearest(jobs: &mut Vec<Job>, eye: [f32; 2]) -> Option<Job> {
        let index = jobs
            .iter()
            .enumerate()
            .map(|(i, job)| (i, job.spot.distance_sq(eye)))
            .min_by(|a, b| a.1.total_cmp(&b.1))?
            .0;
        Some(jobs.swap_remove(index))
    }
}

impl Queue {
    fn push(&self, job: Job) -> bool {
        let Ok(mut waiting) = self.waiting.lock() else {
            return false;
        };
        match job.spot {
            Spot::Chunk(_) => waiting.chunks.push(job),
            Spot::Cell(_) => waiting.cells.push(job),
        }
        self.ready.notify_one();
        true
    }

    /// The next job, waiting for one; `None` once closed.
    fn pop(&self) -> Option<Job> {
        let mut waiting = self.waiting.lock().ok()?;
        loop {
            if waiting.closed {
                return None;
            }
            let eye = waiting.eye;
            if let Some(job) = Waiting::nearest(&mut waiting.chunks, eye).or_else(|| Waiting::nearest(&mut waiting.cells, eye)) {
                return Some(job);
            }
            waiting = self.ready.wait(waiting).ok()?;
        }
    }

    fn close(&self) {
        if let Ok(mut waiting) = self.waiting.lock() {
            waiting.closed = true;
        }
        self.ready.notify_all();
    }
}

/// Graph evaluations kept for the other chunks and outputs that share
/// them.
const KEPT_EVALUATIONS: usize = 512;

/// An evaluation: world generation, where (a chunk's column, or a detail
/// cell), graph.
type EvaluationKey = (u64, Spot, u64);

/// The graphs worked out lately on the CPU. One evaluation works out every
/// output of a graph, and a landscape graph is worked out on a chunk's
/// whole column: so every output of a graph on a detail cell, and every
/// chunk of a column, share one. Before, a meadow graph of seven outputs
/// was worked out seven times per cell and a tree graph of five outputs on
/// a column of eight chunks forty times; after a long flight the far trees
/// waited some 20 s for the real ones behind the grass. A worker that asks
/// for an evaluation another one is working out waits for it.
#[derive(Default)]
struct Evaluations {
    kept: HashMap<EvaluationKey, Arc<OnceLock<Arc<Evaluation>>>>,
    order: VecDeque<EvaluationKey>,
}

impl Evaluations {
    fn slot(&mut self, key: EvaluationKey) -> Arc<OnceLock<Arc<Evaluation>>> {
        if let Some(slot) = self.kept.get(&key) {
            return Arc::clone(slot);
        }
        while self.order.len() >= KEPT_EVALUATIONS {
            if let Some(old) = self.order.pop_front() {
                self.kept.remove(&old);
            }
        }
        self.order.push_back(key);
        Arc::clone(self.kept.entry(key).or_default())
    }
}

/// Plans handed to the GPU per frame at most.
const GPU_STARTS_PER_FRAME: usize = 4;

type Points = Vec<Placement>;
/// What, for which output (salt) of which graph (its fingerprint).
type Key = (Spot, u64, u64);

/// What is planted: a chunk (landscape outputs) or a detail cell.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Spot {
    Chunk(ChunkCoord),
    Cell(CellKey),
}

struct Job {
    source: Arc<dyn TerrainSource>,
    generation: u64,
    spot: Spot,
    graph: Arc<ScatterGraph>,
    output: NodeId,
    salt: u64,
    graph_key: u64,
    /// Lay the points on the GPU if it saves work (see the module).
    gpu: bool,
}

/// What a worker made of a job.
enum Outcome {
    Points(Points),
    /// For the GPU to lay the points.
    Baked(Box<(GpuPlan, GroundBake)>),
}

struct Done {
    generation: u64,
    key: Key,
    outcome: Outcome,
}

pub(super) struct Planting {
    jobs: Arc<Queue>,
    /// Worker threads that started; with none, jobs are worked out here.
    workers: usize,
    done: Receiver<Done>,
    /// Shared with the workers.
    evaluations: Arc<Mutex<Evaluations>>,
    /// Asked for and not picked up yet.
    pending: HashSet<Key>,
    ready: HashMap<Key, Points>,
    /// Baked, waiting for the GPU.
    baked: VecDeque<(Key, Box<(GpuPlan, GroundBake)>)>,
    /// On the GPU.
    generating: Vec<(Key, Generation)>,
    /// Results of an older world are dropped.
    generation: u64,
}

impl Planting {
    /// Scatter points worked out and not taken yet.
    pub fn memory_report(&self, report: &mut crate::core::memory::Report) {
        let bytes: usize = self.ready.values().map(crate::core::memory::vec_bytes).sum();
        report.add("scatter", "planting: points ready", self.ready.len(), bytes);
        report.add("scatter", "planting: asked for", self.pending.len(), 0);
    }

    pub(super) fn new() -> Self {
        let jobs = Arc::new(Queue::default());
        let (done_tx, done) = mpsc::channel::<Done>();
        let evaluations = Arc::new(Mutex::new(Evaluations::default()));
        let mut started = 0;
        for i in 0..workers() {
            let jobs = Arc::clone(&jobs);
            let done_tx = done_tx.clone();
            let evaluations = Arc::clone(&evaluations);
            let spawned = std::thread::Builder::new().name(format!("planting-{i}")).spawn(move || loop {
                let Some(job) = jobs.pop() else {
                    return;
                };
                let shared = (job.generation, job.graph_key, &*evaluations);
                let outcome = job.spot.work(&*job.source, &job.graph, job.output, job.gpu, shared);
                if done_tx.send(Done { generation: job.generation, key: (job.spot, job.salt, job.graph_key), outcome }).is_err() {
                    return;
                }
            });
            started += usize::from(spawned.is_ok());
        }
        Planting {
            jobs,
            workers: started,
            done,
            evaluations,
            pending: HashSet::new(),
            ready: HashMap::new(),
            baked: VecDeque::new(),
            generating: Vec::new(),
            generation: 0,
        }
    }

    /// Forget everything asked for so far (the world changed).
    pub(super) fn reset(&mut self) {
        self.generation += 1;
        // Jobs of the old world are not worth working out.
        if let Ok(mut waiting) = self.jobs.waiting.lock() {
            waiting.chunks.clear();
            waiting.cells.clear();
        }
        if let Ok(mut evaluations) = self.evaluations.lock() {
            *evaluations = Evaluations::default();
        }
        self.pending.clear();
        self.ready.clear();
        self.baked.clear();
        self.generating.clear();
    }

    /// Collect what the workers and the GPU finished; hand baked ground
    /// to the GPU.
    pub(super) fn receive(&mut self) {
        while let Ok(done) = self.done.try_recv() {
            if done.generation != self.generation || !self.pending.contains(&done.key) {
                continue;
            }
            match done.outcome {
                Outcome::Points(points) => {
                    self.pending.remove(&done.key);
                    self.ready.insert(done.key, points);
                }
                Outcome::Baked(baked) => self.baked.push_back((done.key, baked)),
            }
        }
        let mut finished = Vec::new();
        self.generating.retain_mut(|(key, generation)| match generation.poll() {
            Some(points) => {
                finished.push((*key, points));
                false
            }
            None => true,
        });
        for (key, points) in finished {
            self.finish(key, points);
        }
        for _ in 0..GPU_STARTS_PER_FRAME {
            let Some((key, baked)) = self.baked.pop_front() else {
                break;
            };
            let (plan, bake) = &*baked;
            match generate::start(plan, bake) {
                Some(generation) => self.generating.push((key, generation)),
                // The GPU cannot after all: the same steps here.
                None => self.finish(key, plan.run_on_cpu(bake)),
            }
        }
    }

    /// Points laid for `key`: ready (a chunk's within its heights).
    fn finish(&mut self, key: Key, mut points: Points) {
        if !self.pending.remove(&key) {
            return;
        }
        if let Spot::Chunk(coord) = key.0 {
            let floor = coord.floor();
            let ceiling = floor + CHUNK_SIZE_FLOAT;
            points.retain(|p| p.position[1] >= floor && p.position[1] < ceiling);
        }
        self.ready.insert(key, points);
    }

    /// The placements of `spec` on `coord`, once worked out; asked for
    /// (once) otherwise.
    pub(super) fn take(&mut self, source: &Arc<dyn TerrainSource>, coord: ChunkCoord, spec: &ScatterSpec) -> Option<Points> {
        let key = (Spot::Chunk(coord), spec.salt, spec.graph_key);
        if let Some(points) = self.ready.remove(&key) {
            return Some(points);
        }
        self.ask(source, key, spec)
    }

    /// The placements of a detail output `spec` on `cell`, once worked out;
    /// asked for (once) otherwise. Kept for the cell's other chunks until
    /// `retain_cells` lets them go.
    pub(super) fn cell(&mut self, source: &Arc<dyn TerrainSource>, cell: CellKey, spec: &ScatterSpec) -> Option<&Points> {
        let key = (Spot::Cell(cell), spec.salt, spec.graph_key);
        if !self.ready.contains_key(&key) {
            let points = self.ask(source, key, spec)?;
            self.ready.insert(key, points);
        }
        self.ready.get(&key)
    }

    /// Let go of the points of a detail output `spec` on `cell` (every
    /// chunk that wanted them has its instances); asked for again if
    /// another chunk wants them later.
    pub(super) fn forget_cell(&mut self, cell: CellKey, spec: &ScatterSpec) {
        self.ready.remove(&(Spot::Cell(cell), spec.salt, spec.graph_key));
    }

    /// Ask the workers for `key`; worked out here (and returned) if there
    /// are none.
    fn ask(&mut self, source: &Arc<dyn TerrainSource>, key: Key, spec: &ScatterSpec) -> Option<Points> {
        if self.pending.insert(key) {
            let job = Job {
                source: Arc::clone(source),
                generation: self.generation,
                spot: key.0,
                graph: spec.graph.clone(),
                output: spec.output,
                salt: spec.salt,
                graph_key: spec.graph_key,
                gpu: generate::available(),
            };
            if self.workers == 0 || !self.jobs.push(job) {
                // No worker (it cannot start): work it out here.
                self.pending.remove(&key);
                return Some(key.0.placements(&**source, &spec.graph, spec.output));
            }
        }
        None
    }

    /// Where the camera is: the workers take the jobs nearest it first.
    pub(super) fn set_eye(&mut self, x: f32, z: f32) {
        if let Ok(mut waiting) = self.jobs.waiting.lock() {
            waiting.eye = [x, z];
        }
    }

    /// Drop points kept, and jobs waiting, for chunks that are not there
    /// any more.
    pub(super) fn retain(&mut self, keep: impl Fn(ChunkCoord) -> bool) {
        self.ready.retain(|(spot, _, _), _| match spot {
            Spot::Chunk(coord) => keep(*coord),
            Spot::Cell(_) => true,
        });
        self.drop_waiting(|job| match job.spot {
            Spot::Chunk(coord) => keep(coord),
            Spot::Cell(_) => true,
        });
    }

    /// Take the waiting jobs `keep` says no to out of the queue: they are
    /// asked for again if wanted later (flown past before a worker got to
    /// them).
    fn drop_waiting(&mut self, keep: impl Fn(&Job) -> bool) {
        let Ok(mut waiting) = self.jobs.waiting.lock() else {
            return;
        };
        let waiting = &mut *waiting;
        for jobs in [&mut waiting.chunks, &mut waiting.cells] {
            jobs.retain(|job| {
                let kept = keep(job);
                if !kept {
                    self.pending.remove(&(job.spot, job.salt, job.graph_key));
                }
                kept
            });
        }
    }

    /// Drop detail cells (by cell, output salt and graph) no longer
    /// wanted.
    pub(super) fn retain_cells(&mut self, keep: impl Fn(CellKey, u64, u64) -> bool) {
        self.ready.retain(|(spot, salt, graph_key), _| match spot {
            Spot::Chunk(_) => true,
            Spot::Cell(cell) => keep(*cell, *salt, *graph_key),
        });
        self.drop_waiting(|job| match job.spot {
            Spot::Chunk(_) => true,
            Spot::Cell(cell) => keep(cell, job.salt, job.graph_key),
        });
    }
}

impl Drop for Planting {
    fn drop(&mut self) {
        self.jobs.close();
    }
}

impl Spot {
    /// Squared distance on the ground from the middle of its rectangle to
    /// `eye`.
    fn distance_sq(&self, eye: [f32; 2]) -> f32 {
        let rect = self.rect();
        let (dx, dz) = ((rect.x0 + rect.x1) / 2.0 - eye[0], (rect.z0 + rect.z1) / 2.0 - eye[1]);
        dx * dx + dz * dz
    }

    /// The rectangle a graph is worked out on.
    fn rect(&self) -> Rect {
        match *self {
            Spot::Chunk(coord) => Rect::column(coord.x, coord.z),
            Spot::Cell(cell) => cell_rect(cell),
        }
    }

    /// The points, or with `gpu` (where it saves work) the ground baked
    /// for the GPU to lay them.
    /// `shared`: the world's generation, the graph's key and the
    /// evaluations worked out lately, to be shared (see `Evaluations`).
    fn work(
        &self,
        source: &dyn TerrainSource,
        graph: &ScatterGraph,
        output: NodeId,
        gpu: bool,
        shared: (u64, u64, &Mutex<Evaluations>),
    ) -> Outcome {
        if gpu {
            if let Ok(plan) = GpuPlan::compile(graph, output, self.rect()) {
                if plan.worth_it() {
                    let bake = plan.bake(source);
                    return Outcome::Baked(Box::new((plan, bake)));
                }
            }
        }
        let (generation, graph_key, evaluations) = shared;
        // A chunk's graph is worked out on its column.
        let (key_spot, rect) = match *self {
            Spot::Chunk(coord) => (Spot::Chunk(ChunkCoord::new(coord.x, 0, coord.z)), Rect::column(coord.x, coord.z)),
            Spot::Cell(cell) => (*self, cell_rect(cell)),
        };
        let slot = match evaluations.lock() {
            Ok(mut evaluations) => evaluations.slot((generation, key_spot, graph_key)),
            Err(_) => return Outcome::Points(self.placements(source, graph, output)),
        };
        let evaluation = slot.get_or_init(|| {
            Arc::new(evaluate(graph, source, rect).unwrap_or_else(|e| {
                log::warn!("terrain scatter: {e}");
                Evaluation::default()
            }))
        });
        let placements = evaluation.placements(output);
        Outcome::Points(match *self {
            Spot::Chunk(coord) => within_chunk(coord, placements),
            Spot::Cell(_) => placements.to_vec(),
        })
    }

    fn placements(&self, source: &dyn TerrainSource, graph: &ScatterGraph, output: NodeId) -> Vec<Placement> {
        match *self {
            Spot::Chunk(coord) => placements_at(source, coord, graph, output),
            Spot::Cell(cell) => match evaluate(graph, source, cell_rect(cell)) {
                Ok(evaluation) => evaluation.placements(output).to_vec(),
                Err(e) => {
                    log::warn!("terrain scatter: {e}");
                    Vec::new()
                }
            },
        }
    }
}

/// The placements of `output` of `graph` on the chunk `coord`: the graph
/// worked out on the chunk's column, kept where they stand within the
/// chunk's height.
pub fn placements_at(source: &dyn TerrainSource, coord: ChunkCoord, graph: &ScatterGraph, output: NodeId) -> Vec<Placement> {
    match evaluate(graph, source, Rect::column(coord.x, coord.z)) {
        Ok(evaluation) => within_chunk(coord, evaluation.placements(output)),
        Err(e) => {
            log::warn!("terrain scatter: {e}");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terrain::{
        chunk::scatter_points_at,
        hills::{Hills, HillsSettings},
        source::TerrainGenerator,
    };

    #[test]
    fn a_layer_as_a_graph_plants_each_chunk_as_before() {
        let source = Hills::create(5, HillsSettings::default());
        let salt = 0xfe11;
        let graph = ScatterGraph::random_layer(None, 40.0, "tree", salt);
        let output = graph.outputs().next().unwrap().0;
        let attempts = (40.0f32 * 128.0 * 128.0 / 10_000.0).round() as u32;
        let mut planted = 0;
        for (cx, cz) in [(0, 0), (2, 1), (-3, 4)] {
            for cy in source.vertical_range((cx, cz), false) {
                let coord = ChunkCoord::new(cx, cy, cz);
                let now: Vec<(f32, f32, f32, f32)> = placements_at(&*source, coord, &graph, output)
                    .iter()
                    .map(|p| (p.position[0], p.position[1], p.position[2], p.yaw))
                    .collect();
                let before = scatter_points_at(&*source, coord, "tree", salt, attempts);
                assert_eq!(now, before, "chunk {coord:?}");
                planted += now.len();
            }
        }
        assert!(planted > 0);
    }
}

/// The placements of a column that stand within the chunk `coord`'s height.
fn within_chunk(coord: ChunkCoord, placements: &[Placement]) -> Vec<Placement> {
    let floor = coord.floor();
    let ceiling = floor + CHUNK_SIZE_FLOAT;
    placements.iter().filter(|p| p.position[1] >= floor && p.position[1] < ceiling).copied().collect()
}
