//! Candidate permutations for immutable stores. This is a layout heuristic,
//! not a bound on compressed bytes. The caller must cost its real codec,
//! including the inverse mapping, before retaining any permutation.
//!
//! Use local symbolic factors instead of materializing a term × slot tensor.
//! A term's selector ranges over 0..=maximum sampled frequency. A binary
//! occurrence therefore weighs one bit. Minimize the weighted half-perimeter
//! both at document slots and at the coarser block coordinates. Also count
//! occupied blocks: a shorter hull can still require more storage reads.

const MAX_ROWS: usize = 1024;
const MAX_TOKENS: usize = 65_536;
const MAX_STEPS: usize = 32_768;
const SUPPORT: usize = 12;
const DEFAULT_BLOCK: usize = 16;
type Point = (i32, i32);

fn chain(points: impl Iterator<Item = Point>) -> f64 {
    let mut hull = [(0, 0); SUPPORT];
    let mut n = 0;
    for (x, y) in points {
        while n >= 2 {
            let (a, b) = hull[n - 2];
            let (c, d) = hull[n - 1];
            if (c - a) * (y - b) > (d - b) * (x - a) { break; }
            n -= 1;
        }
        hull[n] = (x, y);
        n += 1;
    }
    hull[..n].windows(2).map(|p| {
        let dx = p[1].0 - p[0].0;
        let dy = p[1].1 - p[0].1;
        f64::from(dx*dx + dy*dy).sqrt()
    }).sum()
}

// Andrew's monotone chains. Two different points contribute their distance,
// including the collinear case. Repeated coordinates count as a single point.
fn weight(points: &mut [Point], dimension: usize) -> (f64, usize) {
    points.sort_unstable();
    let mut n = 0;
    for i in 0..points.len() {
        if n == 0 || points[i] != points[n-1] {
            points[n] = points[i];
            n += 1;
        }
    }
    let pts = points[..n].iter().copied();
    let half = (chain(pts.clone()) + chain(pts.rev())) * 0.5;
    (half * (dimension as f64).log2(), n)
}

#[derive(Clone, Copy, Default, Debug)]
struct Cost {
    wire: f64,
    coarse: f64,
    blocks: usize,
}

impl Cost {
    fn add(&mut self, other: Self) {
        self.wire += other.wire;
        self.coarse += other.coarse;
        self.blocks += other.blocks;
    }

    fn improves(self, old: Self) -> bool {
        self.blocks <= old.blocks && self.wire <= old.wire + 1e-10
            && self.coarse <= old.coarse + 1e-10
            && (self.blocks < old.blocks || self.wire + 1e-10 < old.wire
                || self.coarse + 1e-10 < old.coarse)
    }
}

struct Factor {
    members: [u16; SUPPORT],
    len: usize,
    dimension: usize,
}

impl Factor {
    fn docs(&self) -> &[u16] { &self.members[..self.len] }

    fn cost(&self, slots: &[(Point, Point)]) -> Cost {
        let mut fine = [(0, 0); SUPPORT];
        let mut tiles = fine;
        for (i, &d) in self.docs().iter().enumerate() {
            (fine[i], tiles[i]) = slots[d as usize];
        }
        let (wire, _) = weight(&mut fine[..self.len], self.dimension);
        let (coarse, blocks) = weight(&mut tiles[..self.len], self.dimension);
        Cost { wire, coarse, blocks }
    }
}

// Limit work and scratch independently of vocabulary size and raw token IDs.
// The largest window has at most 65,536 sampled occurrences, 32,768
// factors and 65,536 incidences. Sampling affects only the proposal.
fn factors<'a>(n: usize, row: impl Fn(usize) -> &'a [u32]) -> (Vec<Factor>, Vec<Vec<usize>>) {
    let mut terms = Vec::with_capacity(MAX_TOKENS);
    let per_doc = (MAX_TOKENS / n).min(512);
    for d in 0..n {
        let words = row(d);
        let stride = words.len().div_ceil(per_doc).max(1);
        terms.extend(words.iter().step_by(stride).map(|&word| (word, d as u16)));
    }
    terms.sort_unstable();
    let mut touching = vec![Vec::new(); n];
    let mut edges = Vec::new();
    for term in terms.chunk_by(|x,y| x.0 == y.0) {
        if term.len() < 2 { continue; }
        let mut edge = Factor { members: [0; SUPPORT], len: 0, dimension: 2 };
        for group in term.chunk_by(|x,y| x.1 == y.1) {
            if edge.len == SUPPORT {
                edge.len += 1;
                break;
            }
            edge.members[edge.len] = group[0].1;
            edge.len += 1;
            edge.dimension = edge.dimension.max(group.len() + 1);
        }
        if !(2..=SUPPORT).contains(&edge.len) { continue; }
        for &d in edge.docs() { touching[d as usize].push(edges.len()); }
        edges.push(edge);
    }
    (edges, touching)
}

fn grid(n: usize, width: usize) -> Vec<(Point, Point)> {
    let cols = (n.div_ceil(width) as f64).sqrt().ceil() as usize;
    let side = (width as f64).sqrt().ceil() as usize;
    (0..n).map(|slot| {
        let (block, k) = (slot / width, slot % width);
        let (x, y) = (block % cols, block / cols);
        let doc = ((x * side + k % side) as i32, (y * width.div_ceil(side) + k / side) as i32);
        (doc, (x as i32, y as i32))
    }).collect()
}

fn optimize<'a>(order: &mut [usize], base: usize, width: usize, steps: usize,
                row: impl Fn(usize) -> &'a [u32]) {
    let n = order.len();
    let (edges, touching) = factors(n, row);
    if edges.is_empty() { return; }
    let mut slots = grid(n, width);
    let mut costs: Vec<_> = edges.iter().map(|edge| edge.cost(&slots)).collect();
    let mut inverse: Vec<_> = (0..n).collect();
    let mut changed = Vec::new();
    let mut seed = 1031u64.wrapping_add(base as u64);
    let mut sample = |size: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % size as u64) as usize
    };
    for step in 0..steps {
        // Keep endpoints fixed for immutable ID ranges. Alternate uniform
        // swaps with proposals aimed at the block of a shared selector.
        let i = 1 + sample(n - 2);
        let a = order[i] - base;
        let j = if step % 2 == 0 && !touching[a].is_empty() {
            let docs = edges[touching[a][sample(touching[a].len())]].docs();
            let k = sample(docs.len());
            let other = if docs[k] as usize == a { (k + 1) % docs.len() } else { k };
            let start = (inverse[docs[other] as usize] / width) * width;
            start + sample((n - start).min(width))
        } else {
            1 + sample(n - 2)
        };
        if j == 0 || j == n - 1 || j == i { continue; }
        let b = order[j] - base;
        let (mut old, mut new) = (Cost::default(), Cost::default());
        changed.clear();
        slots.swap(a, b);
        // Shared factors retain exactly the same set of points. Only the
        // symmetric difference of the two incidence lists needs new hulls.
        for (d, other) in [(a, b), (b, a)] {
            for &id in &touching[d] {
                if edges[id].docs().contains(&(other as u16)) { continue; }
                let cost = edges[id].cost(&slots);
                old.add(costs[id]);
                new.add(cost);
                changed.push((id, cost));
            }
        }
        if new.improves(old) {
            order.swap(i, j);
            inverse.swap(a, b);
            for &(id, cost) in &changed { costs[id] = cost; }
        } else {
            slots.swap(a, b);
        }
    }
}

// The returned permutation maps new physical slots to source row indices.
// Windows are block-aligned. Optimizing a window never changes another one.
pub(crate) fn propose<'a>(n: usize, steps: usize, width: usize,
                          row: impl Fn(usize) -> &'a [u32]) -> Vec<usize> {
    let mut result: Vec<_> = (0..n).collect();
    if n < 4 || steps == 0 || !(1..=MAX_ROWS).contains(&width) { return result; }
    let span = MAX_ROWS / width * width;
    let steps = steps.min(MAX_STEPS);
    let mut used = 0;
    for (i, chunk) in result.chunks_mut(span).enumerate() {
        let base = i * span;
        let total = ((base + chunk.len()) as u128 * steps as u128 / n as u128) as usize;
        if total > used && chunk.len() >= 4 {
            optimize(chunk, base, width, total - used, |d| row(base + d));
        }
        used = total;
    }
    result
}

pub(crate) fn order(rows: &[Vec<u32>], steps: usize) -> Vec<usize> {
    propose(rows.len(), steps, DEFAULT_BLOCK, |d| &rows[d])
}

pub(crate) fn order_for_blocks(rows: &[Vec<u32>], steps: usize, width: usize) -> Vec<usize> {
    if width == DEFAULT_BLOCK { return order(rows, steps); }
    propose(rows.len(), steps, width, |d| &rows[d])
}

// Snapshot-only candidate. A selector is either a token or an ordered token
// pair. Its cost is weight × occupied blocks. After the first member opens a
// selector in this block, each further member saves one incidence. Award that
// gain once per selector, even if several members have already been placed.
// The sparse projection below approximates this marginal gain on large nets.
const CLUSTER_ROWS: usize = 4096;
const SAMPLES: usize = 64;
const FAN_OUT: usize = 32;
const STRIPE: usize = 64;

struct Net {
    first: usize,
    end: usize,
    active: usize,
    reward: u32,
}

fn nets(rows: &[Vec<u32>]) -> (Vec<Net>, Vec<u16>, Vec<Vec<usize>>) {
    // At most 524,288 occurrences per window. Exact keys avoid collisions
    // even for sparse token IDs. Sample the prefix and then the rest evenly.
    let mut keys = Vec::new();
    for (d, row) in rows.iter().enumerate() {
        let prefix = row.len().min(SAMPLES / 2);
        let stride = (row.len() - prefix).div_ceil(SAMPLES / 2).max(1);
        for i in (0..prefix).chain((prefix..row.len()).step_by(stride)) {
            keys.push(((row[i], None), d as u16));
            if let Some(&next) = row.get(i + 1) {
                keys.push(((row[i], Some(next)), d as u16));
            }
        }
    }
    keys.sort_unstable();
    let mut nets = Vec::new();
    let mut postings = Vec::new();
    let mut links = vec![Vec::new(); rows.len()];
    for key in keys.chunk_by(|a, b| a.0 == b.0) {
        if key.len() < 2 { continue; }
        let first = postings.len();
        let mut dimension = 2;
        for docs in key.chunk_by(|a, b| a.1 == b.1) {
            postings.push(docs[0].1);
            dimension = dimension.max(docs.len() + 1);
        }
        let df = postings.len() - first;
        if df < 2 || df == rows.len() {
            postings.truncate(first);
            continue;
        }
        // Integer weights keep ordering reproducible. Favor rarer selectors,
        // larger sampled frequency ranges and literal sequence matches.
        let scale = if key[0].0.1.is_some() { 3 } else { 1 };
        let reward = scale * dimension.ilog2() * (1 + (rows.len() / df).ilog2());
        for &d in &postings[first..] { links[d as usize].push(nets.len()); }
        nets.push(Net { first, end: postings.len(), active: usize::MAX, reward });
    }
    for ids in &mut links {
        if ids.len() > FAN_OUT {
            ids.sort_unstable_by_key(|&id| (std::cmp::Reverse(nets[id].reward), id));
            ids.truncate(FAN_OUT);
        }
    }
    (nets, postings, links)
}

fn cluster_window(rows: &[Vec<u32>], order: &mut [usize], base: usize, width: usize) {
    let n = rows.len();
    let (mut nets, postings, links) = nets(rows);
    if nets.is_empty() { return; }
    let mut taken = vec![false; n];
    let mut seed = 0;
    // Track a maximum per stripe. Each selection scans at most 64 leaders
    // and repairs at most one stripe, instead of scanning the entire window.
    let mut leaders = vec![n; n.div_ceil(STRIPE)];
    let mut gain = vec![0u32; n + 1]; // n is the zero-gain sentinel
    for (block, slots) in order.chunks_mut(width).enumerate() {
        gain.fill(0);
        leaders.fill(n);
        let count = slots.len();
        for (i, slot) in slots.iter_mut().enumerate() {
            let rank = |d: usize| (gain[d], std::cmp::Reverse(d));
            let mut d = *leaders.iter().max_by_key(|&&d| rank(d)).unwrap();
            if gain[d] == 0 {
                while taken[seed] { seed += 1; }
                d = seed;
            } else {
                gain[d] = 0;
                let start = d / STRIPE * STRIPE;
                leaders[d / STRIPE] = (start..n.min(start + STRIPE))
                    .max_by_key(|&j| (gain[j], std::cmp::Reverse(j))).unwrap();
            }
            *slot = base + d;
            taken[d] = true;
            if i + 1 == count { break; }
            // At most 32 × 32 reward updates per document. The monotonically
            // advancing posting cursors skip each exhausted prefix only once.
            for &id in &links[d] {
                let net = &mut nets[id];
                if net.active == block { continue; }
                net.active = block;
                while net.first < net.end && taken[postings[net.first] as usize] {
                    net.first += 1;
                }
                for &doc in &postings[net.first..net.end.min(net.first + FAN_OUT)] {
                    let j = doc as usize;
                    if taken[j] { continue; }
                    gain[j] += net.reward;
                    let leader = &mut leaders[j / STRIPE];
                    if gain[j] > gain[*leader] || (gain[j] == gain[*leader] && j < *leader) {
                        *leader = j;
                    }
                }
            }
        }
        // Source order within each block preserves runs and costs no gain.
        slots.sort_unstable();
    }
}

/// Physical slot to original ordinal. Only snapshot builds with a reversible
/// ordinal map may use this permutation. It does not pin range endpoints.
pub(crate) fn clustered(rows: &[Vec<u32>], width: usize) -> Vec<usize> {
    let mut result: Vec<_> = (0..rows.len()).collect();
    if !(2..=CLUSTER_ROWS).contains(&width) || rows.len() <= width { return result; }
    let span = CLUSTER_ROWS / width * width;
    for (i, order) in result.chunks_mut(span).enumerate() {
        if order.len() <= width { break; }
        let base = i * span;
        cluster_window(&rows[base..base + order.len()], order, base, width);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_convex_cost_and_coincident_slots() {
        assert_eq!(weight(&mut [(2, 1), (2, 1)], 2), (0., 1));
        assert_eq!(weight(&mut [(0, 0), (3, 4), (6, 8), (3, 4)], 4), (20., 3));
        assert_eq!(weight(&mut [(0, 0), (4, 3), (2, 2), (4, 0), (0, 3)], 8), (21., 5));
    }

    #[test]
    fn stable_permutation_reduces_geometry_and_block_reads() {
        let rows: Vec<_> = (0..192u32).map(|i| vec![0, i % 24, i % 24, 1000+i]).collect();
        let sorted = order(&rows, 1800);
        assert_eq!(sorted, order_for_blocks(&rows, 1800, 16));
        assert_eq!((sorted[0], sorted[191]), (0,191));
        let mut ids = sorted.clone();
        ids.sort_unstable();
        assert_eq!(ids, (0..192).collect::<Vec<_>>());
        let (edges, _) = factors(rows.len(), |d| &rows[d]);
        assert_eq!(edges.len(), 23); // Token zero is common to all rows.
        assert!(edges.iter().all(|e| e.dimension == 3));
        let coords = grid(rows.len(),16);
        let score = |order: &[usize]| {
            let mut slots = coords.clone();
            for (slot, &doc) in order.iter().enumerate() { slots[doc] = coords[slot]; }
            let mut cost = Cost::default();
            for edge in &edges { cost.add(edge.cost(&slots)); }
            cost
        };
        let (before, after) = (score(&ids), score(&sorted));
        assert!(after.improves(before));
        assert!(after.blocks < before.blocks);
    }

    #[test]
    fn explicit_width_and_multiple_windows_keep_all_documents() {
        let rows: Vec<_> = (0..2143u32).map(|i| vec![u32::MAX, i / 3]).collect();
        let ids = (0..rows.len()).collect::<Vec<_>>();
        assert_eq!(order(&rows, 0), ids);
        assert_eq!(order_for_blocks(&rows, 12, 0), ids);
        assert!(order(&[], 3).is_empty());
        let mut perm = order_for_blocks(&rows, 2100, 20);
        for (slot, &doc) in perm.iter().enumerate() { assert_eq!(slot / 1020, doc / 1020); }
        perm.sort_unstable();
        assert_eq!(perm, ids);
    }

    #[test]
    fn clustered_groups_shuffled_templates_and_keeps_source_runs() {
        let rows: Vec<_> = (0..512u32).map(|d| vec![u32::MAX, d % 32, 5000 + d]).collect();
        let perm = clustered(&rows, 16);
        let expected: Vec<_> = (0..32).flat_map(|t| (t..512).step_by(32)).collect();
        assert_eq!(perm, expected);
        assert_eq!(perm, clustered(&rows, 16));
        let grouped: Vec<_> = perm.iter().map(|&d| rows[d].clone()).collect();
        assert_eq!(clustered(&grouped, 16), (0..512).collect::<Vec<_>>());
    }

    #[test]
    fn clustered_distinguishes_sequences_with_identical_token_counts() {
        let rows: Vec<_> = (0..128).map(|i| {
            if i % 2 == 0 { vec![1, 2, 3] } else { vec![3, 2, 1] }
        }).collect();
        let perm = clustered(&rows, 16);
        for block in perm.chunks(16) {
            assert!(block.iter().all(|&d| rows[d] == rows[block[0]]));
        }
    }

    #[test]
    fn clustered_bounds_windows_and_handles_skew_and_empty_rows() {
        let mut rows: Vec<_> = (0..8297u32).map(|d| vec![u32::MAX, d % 5]).collect();
        rows[0] = vec![u32::MAX; 100_000];
        rows[1].clear();
        let ids = (0..rows.len()).collect::<Vec<_>>();
        for width in [0, 1, CLUSTER_ROWS + 1] {
            assert_eq!(clustered(&rows, width), ids);
        }
        let mut perm = clustered(&rows, 15);
        for (slot, &doc) in perm.iter().enumerate() { assert_eq!(slot / 4095, doc / 4095); }
        perm.sort_unstable();
        assert_eq!(perm, ids);
        assert_eq!(clustered(&vec![vec![]; 18], 16), (0..18).collect::<Vec<_>>());
    }
}
