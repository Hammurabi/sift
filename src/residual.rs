//! Estimate normalized projected coordinates from signs plus trained residuals.
//! The first 256 bits still work with the existing sign buckets.
use super::{ensure, norm, pack, score_table, Deserialize, Result};

const DIM: usize = 256;
const PARTS: usize = 14;
pub(super) const BYTES: usize = 48;
const NORMS: usize = 256;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    // Conditional sign expectation and a correction for a semantic cluster.
    magnitude: Vec<f64>,
    centers: Vec<Vec<f64>>,
    offsets: Vec<Vec<f64>>,
    books: Vec<Vec<Vec<f64>>>,
}

fn dot(x: &[f64], y: &[f64]) -> f64 {
    x.iter().zip(y).map(|(a,b)| a*b).sum()
}

// k-means uses Euclidean distance, with ties resolved by the first centroid.
fn nearest(x: &[f64], book: &[Vec<f64>]) -> usize {
    let mut min = f64::INFINITY;
    let mut best = 0;
    for (i, row) in book.iter().enumerate() {
        let error = x.iter().zip(row).map(|(a,b)| (a-b)*(a-b)).sum::<f64>();
        if error < min {
            min = error;
            best = i;
        }
    }
    best
}

impl Model {
    pub(super) fn validate(&self) -> Result<()> {
        let valid = |v: &[f64], n: usize| v.len()==n && v.iter().all(|x| x.is_finite() && x.abs() <= 4.);
        ensure!(valid(&self.magnitude, DIM)
                && self.magnitude.iter().all(|&x| (0.0..=1.0).contains(&x))
                && norm(&self.magnitude) > 0.
                && (1..=256).contains(&self.centers.len())
                && self.centers.len()==self.offsets.len()
                && self.centers.iter().chain(&self.offsets).all(|r| valid(r, DIM))
                && self.books.len()==PARTS
                && self.books.iter().all(|book| book.len()==256
                    && (1..=DIM).contains(&book[0].len())
                    && book.iter().all(|r| valid(r, book[0].len())))
                && self.books.iter().map(|book| book[0].len()).sum::<usize>()==DIM,
                "invalid residual codebooks");
        Ok(())
    }

    pub(super) fn encode(&self, x: &[f64]) -> Result<Vec<u8>> {
        ensure!(x.len()==DIM, "residual code requires 256 projected components");
        let mut code = pack(x);
        let cluster = nearest(x, &self.centers);
        code.reserve(BYTES - code.len());
        code.push(cluster as u8);
        let mut estimate = [0.; DIM];
        let mut remaining = [0.; DIM];
        for i in 0..DIM {
            let a = self.magnitude[i];
            estimate[i] = self.offsets[cluster][i] + if x[i] >= 0. {a} else {-a};
            remaining[i] = x[i] - estimate[i];
        }
        let mut start = 0;
        for book in &self.books {
            let end = start+book[0].len();
            let word = nearest(&remaining[start..end], book);
            code.push(word as u8);
            for (y, add) in estimate[start..end].iter_mut().zip(&book[word]) {
                *y += add;
            }
            start = end;
        }
        let n = norm(&estimate);
        ensure!(n.is_finite() && n > 0., "zero residual reconstruction");
        // One byte for normalized cosine scoring. Unit norm is exactly 128.
        code.push((128. + 64.*n.log2()).round().clamp(0.,255.) as u8);
        Ok(code)
    }
}

pub(super) struct Lookup {
    cluster: Vec<f64>,
    terms: Vec<Vec<f64>>,
    upper: f64,
    inverse_norm: [f64; NORMS],
}

impl Lookup {
    pub(super) fn build(x: &[f64], model: &Model) -> Result<(Self,Vec<[f64;256]>)> {
        ensure!(x.len()==DIM, "invalid residual query width");
        let cluster = model.offsets.iter().map(|r| dot(x, r)).collect();
        let mut upper = 0.;
        let mut terms = Vec::with_capacity(PARTS);
        let mut start = 0;
        for book in &model.books {
            let end = start+book[0].len();
            let scores: Vec<f64> = book.iter().map(|r| dot(&x[start..end], r)).collect();
            upper += scores.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            terms.push(scores);
            start = end;
        }
        let inverse_norm = std::array::from_fn(|i| 2_f64.powf((128. - i as f64)/64.));
        // Cancel the uniform sign normalization in score_table.
        let base = x.iter().zip(&model.magnitude).map(|(q,a)| q*a*16.).collect::<Vec<_>>();
        Ok((Self { cluster, terms, upper, inverse_norm }, score_table(&base)))
    }

    pub(super) fn score_above(&self, tables: &[[f64;256]], code: &[u8], floor: f64,
                              tail: f64) -> Result<Option<f64>> {
        ensure!(code.len()==BYTES, "corrupt residual code length");
        let scale = self.inverse_norm[code[47] as usize];
        let mut value = *self.cluster.get(code[32] as usize)
            .ok_or_else(|| anyhow::anyhow!("unknown residual cluster"))?;
        for (i,t) in tables.iter().enumerate() {
            value += t[code[i] as usize];
            // Quantized norms can push the raw dot product below -1. It
            // still ties a floor of -1 after clamping, so retain its ID.
            if i==15 && floor > -1. && (value+tail+self.upper)*scale + 1e-10 < floor {
                return Ok(None);
            }
        }
        if floor > -1. && (value+self.upper)*scale + 1e-10 < floor { return Ok(None); }
        for (t, &word) in self.terms.iter().zip(&code[33..47]) {
            value += t[word as usize];
        }
        let score = (value*scale).clamp(-1.,1.);
        Ok((score>=floor).then_some(score))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn residual_cutoff_preserves_clamped_negative_ties() -> Result<()> {
        // A reconstruction of norm 1.005 rounds to a stored norm of 1.
        // Exercise both the halfway bound and the full sign bound.
        for width in [128, DIM] {
            let mut query = [0.; DIM];
            query[..width].fill((width as f64).sqrt().recip());
            let model = Model {
                magnitude: query.iter().map(|x| x * 1.005).collect(),
                centers: vec![vec![0.; DIM]],
                offsets: vec![vec![0.; DIM]],
                books: (0..PARTS).map(|i| {
                    vec![vec![0.; (i+1)*DIM/PARTS - i*DIM/PARTS]; 256]
                }).collect(),
            };
            model.validate()?;
            let code = model.encode(&query.map(|x| -x))?;
            assert_eq!(code[47], 128);
            let (lookup, tables) = Lookup::build(&query, &model)?;
            let tail = tables[16..].iter().map(|t| t[255]).sum();
            assert_eq!(lookup.score_above(&tables, &code, -1., tail)?, Some(-1.));
            assert_eq!(lookup.score_above(&tables, &code, -0.99, tail)?, None);
        }
        Ok(())
    }
}
