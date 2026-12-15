//! Fixed-capacity, session-only crawl hints. A prediction never removes a
//! document or a queued job, changes network permissions, or creates votes.
use super::{Predictor, Url, Position};

const FAMILIES: usize = 2048;
const WIDTH: usize = 4;
const ROWS: usize = 512;
const SHINGLES: usize = 12;
const WORDS: usize = 384;
const EDGE: usize = 16;

#[derive(Default, Clone, Copy)]
struct Family {
    tag: u64,
    log_rate: f64,
    visits: u16,
    render_misses: u8,
    probes: u8,
    template: u64,
    fingerprint: u64,
    words: u16,
}

// Count 64 independent projection signs in parallel. Nine bit planes are
// enough for any prefix of 384 words. Compare all 64 counts to floor(n/2)
// from the most significant plane, breaking ties towards zero.
fn simhash(words: &[u64]) -> u64 {
    debug_assert!(words.len() <= WORDS);
    let mut planes = [0_u64; 9];
    for &word in words {
        let mut carry = word;
        for plane in &mut planes {
            let next = *plane & carry;
            *plane ^= carry;
            carry = next;
            if carry == 0 { break; }
        }
    }
    let mut equal = u64::MAX;
    let mut greater = 0;
    for (bit, &plane) in planes.iter().enumerate().rev() {
        if (words.len() / 2) & (1 << bit) == 0 {
            greater |= equal & plane;
            equal &= !plane;
        } else {
            equal &= plane;
        }
    }
    greater
}

#[derive(Default)]
pub(super) struct Signals {
    families: Vec<Family>,
    factors: Vec<[f32; WIDTH]>,
    samples: Vec<[u64; SHINGLES]>,
}

impl Signals {
    fn family(&mut self, tag: u64) -> &mut Family {
        if self.families.is_empty() {
            self.families.resize(FAMILIES, Family::default());
        }
        let f = &mut self.families[tag as usize % FAMILIES];
        if f.tag != tag { *f = Family { tag, ..Family::default() }; }
        f
    }

    // Rank-four CP model. A URL touches only three rows: origin, first
    // directory and path shape. Shape includes depth, query and last suffix.
    // Only hashes address these rows, and the family gate in score() keeps
    // factor collisions from influencing previously unseen families.
    fn rows(hash: &std::collections::hash_map::RandomState, url: &Url) -> [usize; 3] {
        use std::hash::BuildHasher;
        let path = url.path().trim_start_matches('/');
        let head = path.split_once('/').map_or("", |(dir, _)| dir);
        let tail = path.rsplit('/').next().unwrap_or("");
        let shape = (path.matches('/').take(8).count(), url.query().is_some(),
            tail.rsplit_once('.').map(|p| p.1), tail.bytes().any(|b| b.is_ascii_digit()));
        [hash.hash_one(&url[..Position::BeforePath]) as usize % ROWS,
         ROWS + hash.hash_one(head) as usize % ROWS,
         2 * ROWS + hash.hash_one(shape) as usize % ROWS]
    }

    fn product(&self, [i,j,k]: [usize; 3]) -> f32 {
        let mut score = 0.;
        for t in 0..WIDTH {
            score += self.factors[i][t] * self.factors[j][t] * self.factors[k][t];
        }
        score
    }

    pub(super) fn train(&mut self, hash: &std::collections::hash_map::RandomState,
                        url: &Url, useful: bool, bytes: usize) {
        if self.factors.is_empty() {
            // The third axis starts at zero for an unbiased initial score.
            // Distinct signs on the other two break component symmetry.
            self.factors = (0..3*ROWS).map(|row| {
                std::array::from_fn(|t| {
                    let key = ((row * WIDTH + t) as u32).wrapping_mul(0x9e3779b9);
                    if row >= 2 * ROWS { 0.0 }
                    else if key.rotate_left(t as u32 * 7) & 0x80000000 == 0 { 0.6 }
                    else { -0.6 }
                })
            }).collect();
        }
        let indices = Self::rows(hash, url);
        let target = if useful { 2.0 / (1.0 + bytes as f32 / 131072.0) - 1.0 } else { -1.0 };
        let error = (target - self.product(indices)).clamp(-1., 1.);
        let [i,j,k] = indices;
        for t in 0..WIDTH {
            let (a,b,c) = (self.factors[i][t], self.factors[j][t], self.factors[k][t]);
            for (idx, grad) in [(i,b*c), (j,a*c), (k,a*b)] {
                self.factors[idx][t] = (0.999 * self.factors[idx][t] + 0.08 * error * grad)
                    .clamp(-1., 1.);
            }
        }
    }

    pub(super) fn adjust(&self, hash: &std::collections::hash_map::RandomState, url: &Url) -> i64 {
        if self.factors.is_empty() { return 0; }
        (self.product(Self::rows(hash, url)).clamp(-1., 1.) * 4.0).round() as i64
    }

    // Approximate resemblance with the 12 smallest distinct keyed hashes
    // of four-word shingles. Compare aligned hash ranks through four lookup
    // slots, then require 10 common samples. Work is bounded per article.
    fn resemblance(&mut self, hash: &std::collections::hash_map::RandomState,
                   tag: u64, body: &str) -> (bool, bool) {
        use std::hash::BuildHasher;
        if body.len() < 256 { return (false, false); }
        let mut sketch = [u64::MAX; SHINGLES];
        let mut window = [0u64; 4];
        let mut tokens = [0u64; WORDS];
        let mut words = 0;
        for word in body.split_whitespace().take(WORDS) {
            window.rotate_left(1);
            window[3] = hash.hash_one(word);
            tokens[words] = window[3];
            words += 1;
            if words < 4 { continue; }
            let h = hash.hash_one(window);
            if h >= sketch[SHINGLES-1] { continue; }
            if let Err(i) = sketch.binary_search(&h) {
                sketch.copy_within(i..SHINGLES-1, i+1);
                sketch[i] = h;
            }
        }
        if words < 48 || sketch[SHINGLES-1] == u64::MAX { return (false, false); }
        if self.samples.is_empty() { self.samples.resize(2048, [u64::MAX; SHINGLES]); }
        let mut similar = false;
        for &h in &sketch[..4] {
            let prev = &self.samples[h as usize % self.samples.len()];
            if prev[0] != u64::MAX &&
                sketch.iter().filter(|&v| prev.binary_search(v).is_ok()).count() >= 10
            { similar = true; break; }
        }
        for &h in &sketch[..4] {
            let slot = h as usize % self.samples.len();
            self.samples[slot] = sketch;
        }
        // A repeated header and footer in a URL family can dominate the
        // shingle sketch. For these pairs compare interior word projections,
        // tolerant of sentence reorderings but strict about new content.
        let template = hash.hash_one((&tokens[..EDGE], &tokens[words-EDGE..words]));
        let fingerprint = simhash(&tokens[EDGE..words-EDGE]);
        let f = self.family(tag);
        let shared = f.words != 0 && f.template == template;
        if shared {
            similar = words.abs_diff(usize::from(f.words)) <= words / 8
                && (f.fingerprint ^ fingerprint).count_ones() <= 5;
        }
        f.template = template;
        f.fingerprint = fingerprint;
        f.words = words as u16;
        (similar, shared)
    }
}

impl Predictor {
    pub(in crate::crawl) fn resemblance(&mut self, raw: &str, body: &str) -> (bool, bool) {
        if body.len() < 256 { return (false, false); }
        let Ok(url) = Url::parse(raw) else { return (false, false) };
        let key = self.key(&url);
        self.signals.resemblance(&self.hash, key, body)
    }

    pub(in crate::crawl) fn render_result(&mut self, raw: &str, useful: bool) {
        let Ok(u) = Url::parse(raw) else { return };
        let key = self.key(&u);
        let f = self.signals.family(key);
        if useful { f.render_misses = 0; f.probes = 0; }
        else { f.render_misses = f.render_misses.saturating_add(1); }
    }

    pub(in crate::crawl) fn skip_render(&mut self, raw: &str) -> bool {
        let Ok(u) = Url::parse(raw) else { return false };
        let key = self.key(&u);
        let f = self.signals.family(key);
        // Only confirmed NoGain outcomes increase the interval. Retain a
        // periodic probe even for the least productive browser candidates.
        let period = match f.render_misses {
            0..=2 => return false, 3..=5 => 4, 6..=8 => 8, _ => 16,
        };
        f.probes = (f.probes + 1) % period;
        f.probes != 0
    }

    // One Bernoulli observation per actual inter-visit interval. Under a
    // Poisson process, P(change)=1-exp(-rate * elapsed). Update log(rate)
    // with the bounded likelihood gradient, normalized to the base interval.
    pub(in crate::crawl) fn interval(&mut self, raw: &str, changed: bool, elapsed: i64,
                                    hours: u32, fallback: i64, bytes: usize) -> Option<i64> {
        if elapsed <= 0 || hours == 0 { return None; }
        let url = Url::parse(raw).ok()?;
        let key = self.key(&url);
        let f = self.signals.family(key);
        let base = f64::from(hours) * 3600.;
        let x = (f.log_rate.exp() * elapsed as f64 / base).clamp(0.000001, 30.);
        let gradient = if changed { x / x.exp_m1() } else { -x };
        f.log_rate = (f.log_rate + 0.25 * gradient.clamp(-1.,1.)).clamp(-3.,2.);
        f.visits = f.visits.saturating_add(1);
        if f.visits < 4 { return None; }

        // Expensive, low-priority families wait longer. Geometric blending
        // with the page's own history keeps an individual outlier responsive.
        let importance = (super::super::priority(&url) as f64 / 35.).clamp(0.6, 1.5);
        let cost = 1. + bytes.min(524288) as f64 / 524288.;
        let estimate = base * std::f64::consts::LN_2 * (cost / importance).sqrt() / f.log_rate.exp();
        let blend = (estimate * fallback as f64).sqrt();
        Some(blend.clamp(base / 4., base * 8.).round() as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hazard_has_a_cold_start_and_obeys_both_limits() {
        let mut model = Predictor::default();
        let site = "https://weather.example/radar/today";
        let mut last = None;
        for i in 0..48 {
            last = model.interval(site, true, 3600, 1, 900, 500);
            if i < 3 { assert_eq!(last, None); }
        }
        let hot = last.unwrap();
        assert!((900..=3600).contains(&hot));
        for _ in 0..128 {
            last = model.interval(site, false, 3600, 1, 28800, 0);
        }
        assert!((7200..=28800).contains(&last.unwrap()));
        assert_eq!(model.interval(site, true, -1, 1, 3600, 0), None);
    }

    #[test]
    fn renderer_explores_again_after_three_misses() {
        let mut model = Predictor::default();
        let x = "https://news.example/blog/42";
        for _ in 0..3 { model.render_result(x, false); }
        assert!(!model.skip_render("https://news.example/gallery/a"));
        for _ in 0..3 { assert!(model.skip_render(x)); }
        assert!(!model.skip_render(x));
        for period in [8, 16, 16] {
            for _ in 0..3 { model.render_result(x, false); }
            for _ in 1..period { assert!(model.skip_render(x)); }
            assert!(!model.skip_render(x));
        }
        model.render_result(x, true);
        assert!(!model.skip_render(x));
    }

    #[test]
    fn repeated_content_does_not_require_byte_identity() {
        let mut model = Predictor::default();
        let text = (0..160).map(|n| format!("planet{n}")).collect::<Vec<_>>().join(" ");
        let page = "https://example.test/article/a";
        assert!(!model.resemblance(page, &text).0);
        assert!(model.resemblance(page, &format!("{text} updated")).0);
        assert!(!model.resemblance(page, "short").0);
        assert!(!model.resemblance(page, &text.replace("planet", "comet")).0);
    }

    #[test]
    fn repeated_templates_need_matching_interiors() {
        let mut model = Predictor::default();
        let article = |content: &str| format!("{} {content} {}", "menu ".repeat(EDGE), "links ".repeat(EDGE));
        let page = "https://example.test/article/a";
        let mut words = (0..120).map(|n| format!("planet{n}")).collect::<Vec<_>>();
        assert_eq!(model.resemblance(page, &article(&words.join(" "))), (false, false));
        words.reverse();
        assert_eq!(model.resemblance(page, &article(&words.join(" "))), (true, true));
        let other = words.join(" ").replace("planet", "asteroid");
        assert_eq!(model.resemblance(page, &article(&other)), (false, true));
        assert!(!model.resemblance("https://other.test/a", &article(&other)).1);
    }

    #[test]
    fn bit_planes_match_the_scalar_majority_including_ties() {
        let words: [u64; WORDS] = std::array::from_fn(|i|
            (i as u64).wrapping_mul(0x9e3779b97f4a7c15));
        for n in [0, 1, 2, 3, 47, 48, 255, 256, WORDS] {
            let mut expected = 0;
            for b in 0..64 {
                let mask = 1u64 << b;
                if words[..n].iter().filter(|&&x| x & mask != 0).count() > n / 2 {
                    expected |= mask;
                }
            }
            assert_eq!(simhash(&words[..n]), expected);
        }
    }

    #[test]
    fn tensor_learns_and_forgets_with_a_fixed_row_budget() {
        let mut model = Predictor::default();
        let url = Url::parse("https://example.com/articles/3").unwrap();
        for _ in 0..64 { model.observe(url.as_str(), false, true, 100); }
        assert!(model.signals.adjust(&model.hash, &url) > 0);
        for _ in 0..128 { model.observe(url.as_str(), false, false, 100); }
        assert!(model.signals.adjust(&model.hash, &url) < 0);
        assert_eq!(model.signals.factors.len(), ROWS*3);
    }
}
