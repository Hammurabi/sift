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
}
