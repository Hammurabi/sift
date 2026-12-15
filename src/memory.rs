//! Process budget for managed caches and writer staging. SQLite cache_size
//! is advisory. Network jobs, stacks, transient decoding and the OS page
//! cache are outside this model. The CLI installs the plan before any opens.
use std::sync::OnceLock;
use serde_json::{json, Value};

const MIB: usize = 1 << 20;
static BALANCED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// Split the managed memory target once, before any worker shares are used.
// The HTTP cache has a separate 5% cap. A builder has its own process.
pub fn reserve_atlas() {
    BALANCED.store(true, std::sync::atomic::Ordering::Relaxed);
}

static SKIP_DISPLAY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn disable_display_cache() {
    SKIP_DISPLAY.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn display_cache() -> usize {
    if SKIP_DISPLAY.load(std::sync::atomic::Ordering::Relaxed) { return 0; }
    plan().reader(1).min(4 * MIB)
}

static PLAN: OnceLock<Plan> = OnceLock::new();
static DISPLAY_BYTES: OnceLock<u32> = OnceLock::new();

/// Install the optional auto-tier policy once, before opening writers.
pub fn set_display_budget(bytes: u32) {
    DISPLAY_BYTES.get_or_init(|| bytes.clamp(64, 2_097_152));
}

pub(crate) fn display_budget() -> Option<u32> {
    DISPLAY_BYTES.get().copied()
}

struct Plan {
    mib: u32,
    readers: usize,
    connections: usize,
    packers: usize,
    http: u32,
}
impl Plan {
    fn new(mib: u32, readers: usize, writers: usize, http: u32) -> Self {
        let readers = readers.clamp(1, 256);
        let writers = writers.min(20);
        Self { mib, readers, connections: readers + writers,
            // SQLite serializes packers on this database. Reserve a single
            // staging tape even if many archive workers are downloading.
            packers: 1, http: http.min(mib * 5 / 100).min(256) }
    }
    fn share(&self, percent: usize, count: usize) -> usize {
        let pool = if BALANCED.load(std::sync::atomic::Ordering::Relaxed) { 50 } else { 100 };
        let bytes = u64::from(self.mib) * MIB as u64 * pool * percent as u64 / 10000 / count as u64;
        usize::try_from(bytes).unwrap_or(usize::MAX)
    }
    fn reader(&self, pct: usize) -> usize { self.share(pct,self.readers) }
}

pub fn configure(mib: u32, readers: usize, writers: usize, http: u32) {
    PLAN.get_or_init(|| Plan::new(mib, readers, writers, http));
}

fn plan() -> &'static Plan {
    PLAN.get_or_init(|| Plan::new(512, 4, 4, 8))
}

pub(crate) fn atlas_bytes() -> usize {
    usize::try_from(u64::from(plan().mib)*MIB as u64*40/100).unwrap_or(usize::MAX)
}

pub(crate) fn worker_mib() -> u32 { (plan().mib / 10).clamp(32,512) }

pub(crate) fn page_kib() -> usize {
    plan().share(30, plan().connections).div_ceil(1024).clamp(16, 1_048_576)
}
pub(crate) fn mmap_bytes() -> usize { plan().share(12, plan().connections).min(1 << 30) }
pub(crate) fn bounds_bytes() -> usize { plan().reader(12) }
pub(crate) fn routing_bytes() -> usize { plan().reader(6) }
pub(crate) fn map_bytes() -> usize { plan().reader(5) }
pub(crate) fn dictionary_bytes() -> usize { plan().reader(5) }
pub(crate) fn placement_bytes() -> usize { plan().reader(2) }
pub(crate) fn scoring_bytes() -> usize { plan().reader(2) }
pub(crate) fn tape_bytes() -> usize { plan().share(8,plan().packers).min(32 * MIB) }
pub(crate) fn http_mib() -> u32 { plan().http }
pub(crate) fn batch_docs() -> usize { (plan().mib as usize / 2).clamp(32, 1024) }
pub(crate) fn rank_sources() -> usize { (plan().mib as usize * 16).min(12_500) }

pub(crate) fn report() -> Value {
    let p = plan();
    json!({
        "ram_mb": p.mib, "unit":"MiB", "scope":"process managed budgets", "hard_limit":false,
        "readers":p.readers, "connection_slots":p.connections,
        "sqlite_kib_per_connection":page_kib(), "mmap_bytes_per_connection":mmap_bytes(),
        "http_cache_mib":p.http,"import_batch_docs":batch_docs(),"staging_bytes_per_packer":tape_bytes(),
        "max_rank_sources_in_memory":rank_sources(), "display_budget_bytes":display_budget(),
        "per_reader_bytes": {"bounds":bounds_bytes(),"routing":routing_bytes(),
            "document_maps":map_bytes(),"dictionary":dictionary_bytes(),
            "placements":placement_bytes(),"scoring":scoring_bytes(),"display":display_cache()}
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn budgets_scale_and_are_shared() {
        for mib in [32,64,512,8192,1_048_576] {
            for n in [1,4,64,256] {
                let p=Plan::new(mib,n,4,256);
                let total=p.share(42,p.connections) as u64*p.connections as u64
                    +p.reader(33) as u64*n as u64 +p.share(8,3) as u64*3
                    +u64::from(p.http)*MIB as u64;
                assert!(total<=u64::from(mib)*MIB as u64);
            }
        }
        assert_eq!(Plan::new(32,1,1,0).http,0);
        assert!(Plan::new(1024,4,0,8).reader(5)>Plan::new(512,4,0,8).reader(5));
        assert_eq!(Plan::new(512,4,0,8).reader(5),Plan::new(1024,8,0,8).reader(5));
    }
}
