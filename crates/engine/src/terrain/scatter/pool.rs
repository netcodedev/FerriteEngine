//! One store on the GPU for every scatter instance (`packed`): a few large
//! buffers ("pages") that blocks of instances take runs of and give back,
//! instead of a buffer of their own for each chunk, cell and variant.
//! Planting and dropping cells as the camera moves then allocates nothing
//! on the GPU, and a later pass can see every instance in one place.
//!
//! Render thread only. A run given back may be taken again in the same
//! frame: the backends order a buffer write after the draws of earlier
//! frames that read the old contents (GL by itself, Vulkan by uploading
//! before the frame's draws).

use std::cell::RefCell;

use crate::core::gfx;

use super::packed::Packed;

/// Instances a page holds (24 bytes each: 6 MiB).
const PAGE: u32 = 1 << 18;
const STRIDE: usize = std::mem::size_of::<Packed>();

struct Page {
    buffer: gfx::Buffer,
    capacity: u32,
    /// Free runs `(start, len)`, by start.
    free: Vec<(u32, u32)>,
}

#[derive(Default)]
struct Pool {
    pages: Vec<Page>,
}

thread_local! {
    static POOL: RefCell<Pool> = RefCell::new(Pool::default());
    static WRITES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Runs written so far (see `scatter::pool_writes`).
pub fn writes() -> u64 {
    WRITES.with(std::cell::Cell::get)
}

/// A run of instances in the pool, given back when dropped.
pub struct Slice {
    page: usize,
    start: u32,
    len: u32,
}

impl Slice {
    /// Take a run for `instances` and write them into it.
    pub fn new(instances: &[Packed]) -> Self {
        let len = instances.len() as u32;
        WRITES.with(|w| w.set(w.get() + 1));
        POOL.with(|pool| {
            let mut pool = pool.borrow_mut();
            let (page, start) = pool.take(len);
            let bytes: &[u8] = bytemuck_cast(instances);
            pool.pages[page].buffer.write(start as usize * STRIDE, bytes);
            Slice { page, start, len }
        })
    }

    /// The first instance's index in its page's buffer (a draw's base
    /// instance).
    pub fn start(&self) -> u32 {
        self.start
    }

    /// The page the run is in (see `bind_page_storage`).
    pub fn page(&self) -> usize {
        self.page
    }

    /// Bind the page's buffer as the instance buffer in `slot`.
    pub fn bind(&self, slot: u32) {
        POOL.with(|pool| {
            let pool = pool.borrow();
            gfx::set_vertex_buffer(slot, &pool.pages[self.page].buffer, 0, STRIDE as u32);
        });
    }
}

/// Bind page `page`'s buffer as the storage buffer in `slot` (for a
/// compute pass reading the instances, `cull`).
pub fn bind_page_storage(page: usize, slot: u32) {
    POOL.with(|pool| {
        if let Some(page) = pool.borrow().pages.get(page) {
            gfx::bind_storage_buffer(slot, &page.buffer);
        }
    });
}

impl Drop for Slice {
    fn drop(&mut self) {
        let _ = POOL.try_with(|pool| {
            if let Ok(mut pool) = pool.try_borrow_mut() {
                pool.give_back(self.page, self.start, self.len);
            }
        });
    }
}

impl Pool {
    /// A run of `len` instances: the first free one that fits, else a new
    /// page (as large as needed).
    fn take(&mut self, len: u32) -> (usize, u32) {
        for (index, page) in self.pages.iter_mut().enumerate() {
            if let Some(slot) = page.free.iter().position(|&(_, free)| free >= len) {
                let (start, free) = page.free[slot];
                if free == len {
                    page.free.remove(slot);
                } else {
                    page.free[slot] = (start + len, free - len);
                }
                return (index, start);
            }
        }
        let capacity = PAGE.max(len);
        let buffer = gfx::Buffer::new(
            gfx::BufferUsage::VERTEX | gfx::BufferUsage::STORAGE,
            gfx::BufferMemory::Static,
            capacity as usize * STRIDE,
        );
        let free = if capacity > len { vec![(len, capacity - len)] } else { Vec::new() };
        self.pages.push(Page { buffer, capacity, free });
        (self.pages.len() - 1, 0)
    }

    fn give_back(&mut self, page: usize, start: u32, len: u32) {
        let Some(page) = self.pages.get_mut(page) else {
            return;
        };
        if len == 0 {
            return;
        }
        let at = page.free.partition_point(|&(s, _)| s < start);
        page.free.insert(at, (start, len));
        // Join with the neighbours it touches.
        if at + 1 < page.free.len() && page.free[at].0 + page.free[at].1 == page.free[at + 1].0 {
            page.free[at].1 += page.free[at + 1].1;
            page.free.remove(at + 1);
        }
        if at > 0 && page.free[at - 1].0 + page.free[at - 1].1 == page.free[at].0 {
            page.free[at - 1].1 += page.free[at].1;
            page.free.remove(at);
        }
    }
}

/// Bytes of the pages and how many instances are in use, for the memory
/// report.
pub fn usage() -> (usize, usize) {
    POOL.with(|pool| {
        let pool = pool.borrow();
        let bytes = pool.pages.iter().map(|p| p.capacity as usize * STRIDE).sum();
        let used = pool
            .pages
            .iter()
            .map(|p| (p.capacity - p.free.iter().map(|f| f.1).sum::<u32>()) as usize)
            .sum();
        (bytes, used)
    })
}

fn bytemuck_cast(instances: &[Packed]) -> &[u8] {
    // SAFETY: `[u32; 6]` has no padding; any bytes are valid `u8`s.
    unsafe { std::slice::from_raw_parts(instances.as_ptr() as *const u8, std::mem::size_of_val(instances)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_given_back_join_their_neighbours() {
        // Without a GPU the null backend stands in for the page's buffer.
        let mut pool = Pool::default();
        let a = pool.take(10);
        let b = pool.take(20);
        let c = pool.take(30);
        assert_eq!((a, b, c), ((0, 0), (0, 10), (0, 30)));
        pool.give_back(0, 10, 20);
        assert_eq!(pool.pages[0].free, vec![(10, 20), (60, PAGE - 60)]);
        // Taken again where it fits first.
        assert_eq!(pool.take(15), (0, 10));
        pool.give_back(0, 10, 15);
        pool.give_back(0, 0, 10);
        pool.give_back(0, 30, 30);
        assert_eq!(pool.pages[0].free, vec![(0, PAGE)]);
        // A run larger than a page gets a page of its own.
        assert_eq!(pool.take(PAGE + 1), (1, 0));
        assert!(pool.pages[1].free.is_empty());
    }
}
