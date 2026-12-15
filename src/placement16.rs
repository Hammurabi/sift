//! Candidate physical order for a sealed snapshot. Input keys denote shared
//! factors (e.g. recurring words, domains, phrases and evidence fragments).
//! Only the permutation depends on these keys. A collision cannot invent a
//! posting. The enclosing writer must compare complete serialized sizes.
//!
//! The objective uses four support widths of each convex hull in Morton
//! coordinates, its span on disk, and the coding costs of the 16- and
//! 256-record block labels. All decisions use integers.

const WINDOW: usize = 4096;
const SAMPLE: usize = 64;
const HEAD: usize = 16;
const SUPPORT: usize = 64;
const FINE: usize = 16;
const COARSE: usize = 256;

// A power-of-four prefix of the Morton traversal is a square. Thus blocks
// of 16 and 256 map to aligned 4x4 and 16x16 regions, even at the last
// incomplete window. At a coarser scale, collapse coincident locations.
fn location(slot: usize) -> [i16; 2] {
    let mut point = [0i16; 2];
    for bit in 0usize..12 {
        point[bit & 1] |= (((slot >> bit) & 1) << (bit / 2)) as i16;
    }
    point
}

// A projected width is invariant under convexification. The sum below is
// the exact half-perimeter in the norm 4(|x|+|y|)+3(|x+y|+|x-y|).
struct Hull {
    lo: [i16; 4],
    hi: [i16; 4],
}

impl Hull {
    fn new() -> Self {
        Self { lo: [i16::MAX; 4], hi: [i16::MIN; 4] }
    }

    fn include(&mut self, [x, y]: [i16; 2]) {
        for (i, v) in [x, y, x + y, x - y].into_iter().enumerate() {
            self.lo[i] = self.lo[i].min(v);
            self.hi[i] = self.hi[i].max(v);
        }
    }

    fn wire(&self) -> u64 {
        let span = |i: usize| (self.hi[i] - self.lo[i]) as u64;
        4 * (span(0) + span(1)) + 3 * (span(2) + span(3))
    }
}

// Q(k) = k floor(8 log2 k) via integer exponentiation, with Q(0)=0.
// k <= 64. Difference from k log2 k is less than k/8 bits.
fn masses() -> [u32; SUPPORT + 1] {
    std::array::from_fn(|k| {
        if k == 0 { 0 } else { k as u32 * (k as u64).pow(8).ilog2() }
    })
}

struct Edge {
    begin: usize,
    end: usize,
    weight: u32,
}

struct Window {
    edges: Vec<Edge>,
    docs: Vec<u16>,
    by_doc: Vec<Vec<usize>>,
    points: Vec<[i16; 2]>,
    q: [u32; SUPPORT + 1],
}

impl Window {
    fn new(features: &[Vec<u64>]) -> Self {
        let n = features.len();
        let mut keys = Vec::with_capacity(n * SAMPLE);
        for (doc, row) in features.iter().enumerate() {
            let first = row.len().min(HEAD);
            let step = (row.len() - first).div_ceil(SAMPLE - HEAD).max(1);
            for i in (0..first).chain((first..row.len()).step_by(step)) {
                keys.push((row[i], doc as u16));
            }
        }
        keys.sort_unstable();
        let mut by_doc = vec![Vec::new(); n];
        let mut docs = Vec::new();
        let mut edges = Vec::new();
        for group in keys.chunk_by(|a, b| a.0 == b.0) {
            if group.len() < 2 { continue; }
            let begin = docs.len();
            let mut dimension = 2usize;
            for local in group.chunk_by(|a, b| a.1 == b.1) {
                docs.push(local[0].1);
                dimension = dimension.max(1 + local.len());
                if docs.len() - begin > SUPPORT { break; }
            }
            let count = docs.len() - begin;
            if count == n || !(2..=SUPPORT).contains(&count) {
                docs.truncate(begin);
                continue;
            }
            let weight = dimension.ilog2() * (1 + (n / count).ilog2());
            for &doc in &docs[begin..] {
                by_doc[doc as usize].push(edges.len());
            }
            edges.push(Edge { begin, end: docs.len(), weight });
        }
        Self {
            edges, docs, by_doc,
            points: (0..n).map(location).collect(),
            q: masses(),
        }
    }

    fn members(&self, id: usize) -> &[u16] {
        let e = &self.edges[id];
        &self.docs[e.begin..e.end]
    }

    // One incidence in a previously unused block incurs an opening charge.
    // Once open, each repeated block label saves entropy. Accumulating its
    // histogram in this same pass also avoids sorting per proposed exchange.
    fn cost(&self, id: usize, position: &[usize]) -> u64 {
        let docs = self.members(id);
        let mut fine = [0u8; WINDOW / FINE];
        let mut coarse = [0u8; WINDOW / COARSE];
        let mut count = 0u64;
        let mut concentrated = 0;
        let mut hull = Hull::new();
        let mut block_hull = Hull::new();
        let (mut lo, mut hi) = (WINDOW, 0);
        for &doc in docs {
            let slot = position[doc as usize];
            lo = lo.min(slot);
            hi = hi.max(slot);
            let point = self.points[slot];
            hull.include(point);
            let a = &mut fine[slot / FINE];
            let b = &mut coarse[slot / COARSE];
            if *a == 0 {
                block_hull.include([point[0] >> 2, point[1] >> 2]);
                count += 1;
            }
            if *b == 0 { count += 2; }
            for counter in [a, b] {
                let k = *counter as usize;
                concentrated += self.q[k+1] - self.q[k];
                *counter += 1;
            }
        }
        let entropy = u64::from(2 * self.q[docs.len()] - concentrated);
        let geometry = hull.wire() + 2 * block_hull.wire() + (hi - lo) as u64 / 8;
        u64::from(self.edges[id].weight) * (geometry + 128 * count + 4 * entropy)
    }

    // Seed a group from the earliest unused row. Shared edge rewards are
    // largest on consecutive slots, then 16-row blocks, then 256-row blocks.
    // Score updates use only integer additions and one decaying recency term.
    fn grow(&self) -> Vec<usize> {
        let n = self.by_doc.len();
        let mut output = Vec::with_capacity(n);
        let mut used = vec![false; n];
        let mut near = vec![0u32; n];
        let mut fine = vec![0u32; n];
        let mut coarse = vec![0u32; n];
        let mut recent = vec![0usize; self.edges.len()];
        for slot in 0..n {
            if slot % FINE == 0 { fine.fill(0); }
            if slot % COARSE == 0 { coarse.fill(0); }
            let (mut winner, mut best) = (0, 0);
            for i in 0..n {
                if used[i] { continue; }
                let score = 1 + near[i] + fine[i] + coarse[i];
                if score > best { winner = i; best = score; }
                near[i] /= 2;
            }
            output.push(winner);
            used[winner] = true;
            for &id in &self.by_doc[winner] {
                let w = self.edges[id].weight;
                let last = recent[id];
                let open = last <= slot / FINE * FINE;
                let wide = last <= slot / COARSE * COARSE;
                recent[id] = slot + 1;
                for &doc in self.members(id) {
                    let i = doc as usize;
                    if used[i] { continue; }
                    near[i] += 4 * w;
                    if open { fine[i] += 3 * w; }
                    if wide { coarse[i] += w; }
                }
            }
        }
        output
    }

    fn costs(&self, pos: &[usize]) -> Vec<u64> {
        (0..self.edges.len()).map(|e| self.cost(e, pos)).collect()
    }

    fn optimize(&self) -> Vec<usize> {
        let n = self.by_doc.len();
        let source: Vec<usize> = (0..n).collect();
        if self.edges.is_empty() { return source; }
        let mut output = self.grow();
        let mut pos = inverse(&output);
        let mut costs = self.costs(&pos);
        let baseline = self.costs(&source);
        if baseline.iter().sum::<u64>() <= costs.iter().sum::<u64>() {
            costs = baseline;
            output = source.clone();
            pos = source;
        }

        // Target neighboring slots of a shared factor. Only factors in the
        // symmetric difference change their membership coordinates. Both
        // arrays of IDs are unique, so no changed edge can be charged twice.
        let mut updates = Vec::with_capacity(2 * SAMPLE);
        let mut state = 0x7d80_5654_49b1_1997u64;
        let mut pick = |limit: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % limit as u64) as usize
        };
        for _ in 0..n.div_ceil(2) {
            let left = pick(n);
            let a = output[left];
            let links = &self.by_doc[a];
            if links.is_empty() { continue; }
            let docs = self.members(links[pick(links.len())]);
            let i = pick(docs.len());
            let other = if docs[i] as usize == a { (i+1) % docs.len() } else { i };
            let block = pos[docs[other] as usize] / FINE * FINE;
            let right = block + pick((n - block).min(FINE));
            let b = output[right];
            if a == b { continue; }
            pos.swap(a, b);
            updates.clear();
            let (mut before, mut after) = (0u64, 0u64);
            for (doc, peer) in [(a, b), (b, a)] {
                for &id in &self.by_doc[doc] {
                    if self.members(id).contains(&(peer as u16)) { continue; }
                    let value = self.cost(id, &pos);
                    updates.push((id, value));
                    before += costs[id];
                    after += value;
                }
            }
            if after < before {
                output.swap(left, right);
                for &(id, value) in &updates { costs[id] = value; }
            } else {
                pos.swap(a, b);
            }
        }
        output
    }
}

fn inverse(output: &[usize]) -> Vec<usize> {
    let mut slots = vec![0; output.len()];
    for (slot, &doc) in output.iter().enumerate() { slots[doc] = slot; }
    slots
}

/// Physical slot -> original row. Callers must store this map and continue
/// to use the original row ID for external identity and ranking tie breaks.
pub(crate) fn order(features: &[Vec<u64>]) -> Vec<usize> {
    let mut result = Vec::with_capacity(features.len());
    for window in features.chunks(WINDOW) {
        let base = result.len();
        result.extend(Window::new(window).optimize().into_iter().map(|d| base + d));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_hull_widths_and_aligned_blocks() {
        let mut h = Hull::new();
        h.include([0, 0]);
        h.include([0, 0]);
        assert_eq!(h.wire(), 0);
        h.include([3, 4]);
        assert_eq!(h.wire(), 52);
        h.include([3, 0]);
        h.include([0, 4]);
        assert_eq!(h.wire(), 70);
        h.include([1, 2]);
        assert_eq!(h.wire(), 70);
        let mut seen = [false; WINDOW];
        for i in 0..WINDOW {
            let [x, y] = location(i);
            let j = y as usize * 64 + x as usize;
            assert!(!seen[j]);
            seen[j] = true;
            for (size, shift) in [(FINE, 2), (COARSE, 4)] {
                let [a, b] = location(i / size * size);
                assert_eq!((x >> shift, y >> shift), (a >> shift, b >> shift));
            }
        }
        let q = masses();
        assert_eq!(q[64], 64 * 8 * 6);
        for n in 1..=SUPPORT {
            for i in 1..n { assert!(q[i] + q[n-i] < q[n]); }
        }
    }

    #[test]
    fn joint_placement_reunites_shuffled_communities() {
        let features = (0..512u64).map(|i| {
            let domain = i % 32 + 100;
            let evidence = i % 64 + 1000;
            vec![i+100_000, domain, domain, evidence, evidence, evidence, 0]
        }).collect::<Vec<_>>();
        let w = Window::new(&features);
        assert_eq!(w.edges.len(), 32 + 64);
        let source = (0..features.len()).collect::<Vec<_>>();
        let result = order(&features);
        let slots = inverse(&result);
        assert_eq!(order(&features), result);
        let old = w.costs(&source).iter().sum::<u64>();
        let new = w.costs(&slots).iter().sum::<u64>();
        // Independent, direct support-width and histogram calculation.
        assert_eq!((old, new), (3_872_256, 465_344));
        assert!(new < old);
        for block in result.chunks(FINE) {
            assert!(block.iter().all(|&d| d % 32 == block[0] % 32));
        }
    }

    #[test]
    fn skew_empty_and_independent_windows() {
        assert!(order(&[]).is_empty());
        assert_eq!(order(&[vec![1]]), vec![0]);
        let mut same = vec![vec![42]; 70];
        same[0] = vec![u64::MAX; 100_000];
        same[1].clear();
        assert_eq!(order(&same), (0..same.len()).collect::<Vec<_>>());

        let mut state = 0xffe6_234du64;
        let mut features = Vec::new();
        for i in 0..(WINDOW + 103) {
            let mut row = vec![i as u64 % 73, 1 << 60];
            for _ in 0..9 {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                row.push((state >> 24) % 3871);
            }
            features.push(row);
        }
        let mut perm = order(&features);
        for (i, chunk) in perm.chunks(WINDOW).enumerate() {
            let start = i * WINDOW;
            assert!(chunk.iter().all(|&d| d / WINDOW == i));
            let local = chunk.iter().map(|&d| d - start).collect::<Vec<_>>();
            let w = Window::new(&features[start..start+chunk.len()]);
            let initial = (0..chunk.len()).collect::<Vec<_>>();
            assert!(w.costs(&inverse(&local)).iter().sum::<u64>()
                <= w.costs(&initial).iter().sum::<u64>());
        }
        perm.sort_unstable();
        assert_eq!(perm, (0..features.len()).collect::<Vec<_>>());
    }
}
