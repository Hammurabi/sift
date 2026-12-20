//! Builds the Shannon-Fano tree. Each node splits its tokens into two halves of
//! similar total frequency, cut where the halves are used most differently, so
//! that one step on a path already says something about the kind of token.

use crate::{squeeze::{fold, Tree, LEAF}, Doc};
use anyhow::Result;
use rayon::prelude::*;
use std::{cmp::Reverse, collections::BinaryHeap};

const D: usize = 48;
type Vector = [f32; D];

/// Describe each token by its neighbours: the leading singular directions of
/// how much more often than chance two tokens stand next to each other.
fn vectors(docs: &[Doc], n: usize) -> Vec<Vector> {
    const BEFORE: u32 = 1 << 31;
    let mut pairs: Vec<u64> = docs.par_iter().flat_map_iter(|d| d.syms.windows(2)
        .flat_map(|w| [(w[0] as u64) << 32 | w[1] as u64, (w[1] as u64) << 32 | (BEFORE | w[0]) as u64])).collect();
    pairs.par_sort_unstable();
    let side = |c: u32| if c & BEFORE != 0 { (c ^ BEFORE) as usize + n } else { c as usize };
    let cells: Vec<(usize, usize, f64)> = pairs.chunk_by(|a, b| a == b).map(|r| ((r[0] >> 32) as usize, side(r[0] as u32), r.len() as f64)).collect();
    drop(pairs);
    let (mut row, mut column) = (vec![0.0; n], vec![0.0; 2 * n]);
    for &(a, b, c) in &cells { row[a] += c; column[b] += c; }
    let spread: f64 = column[..n].iter().map(|x| x.powf(0.75)).sum();
    let cells: Vec<(usize, usize, f32)> = cells.into_par_iter().filter_map(|(a, b, c)| {
        // Four extra observations keep rare tokens from looking distinctive.
        let v = ((c / (row[a] / 2.0 + 4.0)) / (column[b].powf(0.75) / spread)).ln();
        (column[b] >= 50.0 && v > 0.0).then_some((a, b, v as f32))
    }).collect();
    let mut start = vec![0; n + 1];
    for c in &cells { start[c.0 + 1] += 1; }
    for i in 0..n { start[i + 1] += start[i]; }
    let mut seed = 1;
    let mut right: Vec<Vector> = (0..2 * n).map(|_| std::array::from_fn(|_| { seed = fold(seed, 0x1234567); (seed >> 40) as f32 / (1u64 << 24) as f32 - 0.5 })).collect();
    let mut left = vec![[0f32; D]; n];
    for round in 0..6 {
        left.par_iter_mut().enumerate().for_each(|(i, v)| {
            *v = [0.0; D];
            for &(_, b, x) in &cells[start[i]..start[i + 1]] { for k in 0..D { v[k] += x * right[b][k]; } }
        });
        if round == 5 { break; }
        orthogonal(&mut left);
        let parts: Vec<Vec<Vector>> = (0..24).into_par_iter().map(|t| {
            let mut z = vec![[0f32; D]; 2 * n];
            for &(a, b, x) in &cells[start[n * t / 24]..start[n * (t + 1) / 24]] { for k in 0..D { z[b][k] += x * left[a][k]; } }
            z
        }).collect();
        right.par_iter_mut().enumerate().for_each(|(i, v)| { *v = [0.0; D]; for z in &parts { for k in 0..D { v[k] += z[i][k]; } } });
        orthogonal(&mut right);
    }
    left.par_iter_mut().for_each(|v| { let s = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6); v.iter_mut().for_each(|x| *x /= s); });
    left
}

fn orthogonal(v: &mut [Vector]) {
    for k in 0..D {
        for j in 0..k { let d: f32 = v.iter().map(|x| x[j] * x[k]).sum(); v.iter_mut().for_each(|x| x[k] -= d * x[j]); }
        let s = v.iter().map(|x| x[k] * x[k]).sum::<f32>().sqrt().max(1e-9);
        v.iter_mut().for_each(|x| x[k] /= s);
    }
}

enum Node { Leaf(u32), Pair(Box<Node>, Box<Node>) }
fn pair(a: Node, b: Node) -> Node { Node::Pair(Box::new(a), Box::new(b)) }

fn split(ids: &mut [(f32, u32)], weight: &[f64], at: &[Vector]) -> Node {
    if ids.len() == 1 { return Node::Leaf(ids[0].1); }
    let w = |x: &(f32, u32)| weight[x.1 as usize];
    let total: f64 = ids.iter().map(w).sum();
    let top = (0..ids.len()).max_by(|&a, &b| w(&ids[a]).total_cmp(&w(&ids[b])).then(b.cmp(&a))).unwrap();
    if w(&ids[top]) * 2.0 >= total || ids.len() == 2 {
        ids.swap(0, top);
        let (a, b) = ids.split_at_mut(1);
        return pair(Node::Leaf(a[0].1), split(b, weight, at));
    }
    let mut mean = [0f64; D];
    for x in ids.iter() { for k in 0..D { mean[k] += w(x) * at[x.1 as usize][k] as f64 / total; } }
    let mut spread = [[0f64; D]; D];
    for x in ids.iter() {
        let d: [f64; D] = std::array::from_fn(|k| at[x.1 as usize][k] as f64 - mean[k]);
        for a in 0..D { let q = w(x) * d[a]; for b in 0..D { spread[a][b] += q * d[b]; } }
    }
    // Order tokens along the direction in which they differ most.
    let mut axis: [f64; D] = std::array::from_fn(|k| 1.0 + k as f64 * 0.01);
    for _ in 0..30 {
        let next: [f64; D] = std::array::from_fn(|a| (0..D).map(|b| spread[a][b] * axis[b]).sum());
        let s = next.iter().map(|x| x * x).sum::<f64>().sqrt();
        if s < 1e-12 { break; }
        axis = next.map(|x| x / s);
    }
    for x in ids.iter_mut() { x.0 = (0..D).map(|k| at[x.1 as usize][k] as f64 * axis[k]).sum::<f64>() as f32; }
    ids.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    // Cut near the middle, preferring a wide gap.
    let (mut sum, mut cut, mut best) = (0.0, 0, f64::MAX);
    for i in 1..ids.len() {
        sum += w(&ids[i - 1]);
        let off = (sum / total - 0.5).abs();
        let cost = off - (ids[i].0 - ids[i - 1].0) as f64 * 0.3;
        if off < 0.25 && cost < best || cut == 0 && sum * 2.0 >= total { (best, cut) = (cost, i); }
    }
    let wide = ids.len() > 1_000;
    let (a, b) = ids.split_at_mut(cut.max(1));
    let (a, b) = if wide { rayon::join(|| split(a, weight, at), || split(b, weight, at)) } else { (split(a, weight, at), split(b, weight, at)) };
    pair(a, b)
}

pub fn build(docs: &[Doc], counts: &[u64]) -> Result<Tree> {
    let weight: Vec<f64> = counts.iter().map(|&x| x as f64).collect();
    // Tokens too rare to place by use share one plain Huffman branch.
    let (mut known, rare): (Vec<_>, Vec<_>) = (0..counts.len() as u32).map(|i| (0.0, i)).partition(|x| counts[x.1 as usize] > 40);
    eprintln!("{} tokens placed by use, {} rare", known.len(), rare.len());
    let mut pool: Vec<Option<Node>> = rare.iter().map(|x| Some(Node::Leaf(x.1))).collect();
    let mut queue: BinaryHeap<_> = rare.iter().enumerate().map(|(i, x)| Reverse((counts[x.1 as usize], i))).collect();
    while queue.len() > 1 {
        let (a, b) = (queue.pop().unwrap().0, queue.pop().unwrap().0);
        let n = pair(pool[a.1].take().unwrap(), pool[b.1].take().unwrap());
        pool.push(Some(n));
        queue.push(Reverse((a.0 + b.0, pool.len() - 1)));
    }
    let mut root = split(&mut known, &weight, &vectors(docs, counts.len()));
    if let Some(rare) = pool.pop().flatten() { root = pair(root, rare); }
    let mut child = vec![[0; 2]];
    let mut todo = vec![(root, 0usize)];
    while let Some((n, at)) = todo.pop() {
        let Node::Pair(a, b) = n else { continue };
        for (side, n) in [*a, *b].into_iter().enumerate() {
            child[at][side] = if let Node::Leaf(s) = n { LEAF | s } else { child.push([0; 2]); todo.push((n, child.len() - 1)); child.len() as u32 - 1 };
        }
    }
    Tree::new(child, counts.len())
}
