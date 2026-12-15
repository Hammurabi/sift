//! Runtime-selected kernels for split impact streams and dense BM25 windows.
//! No CPU-specific build flags. The bitstream and scoring order are unchanged.

pub(crate) const WINDOW: usize = 128;

#[inline]
pub(crate) fn accelerated() -> bool {
    #[cfg(target_arch = "x86_64")]
    { std::is_x86_feature_detected!("avx2") }
    #[cfg(not(target_arch = "x86_64"))]
    { false }
}

// Every eight fixed-width gaps occupy exactly k bytes, even for odd k.
// The caller validates the frame's padding and the final reconstructed ID.
pub(super) fn gaps(bytes: &[u8], k: u32, first: u32, out: &mut [u32]) {
    assert!(k <= 16 && bytes.len() == (out.len() * k as usize).div_ceil(8));
    assert!(first <= 65536 && out.len() <= super::streams::WIDTH);
    if k == 0 {
        for (j, d) in out.iter_mut().enumerate() { *d = first + j as u32; }
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if out.len() >= 32 && accelerated() {
        // SAFETY: feature detection above. The kernel checks the last full
        // load and store before touching either slice.
        let n = unsafe { x86::unpack(bytes, k, first, out) };
        if n != 0 {
            let base = out[n - 1] + 1;
            scalar_gaps(&bytes[n / 8 * k as usize..], k, base, &mut out[n..]);
            return;
        }
    }
    scalar_gaps(bytes, k, first, out);
}

fn scalar_gaps(bytes: &[u8], k: u32, mut base: u32, out: &mut [u32]) {
    let mut word = 0u32;
    let mut bits = 0;
    let mut next = 0;
    for d in out {
        while bits < k {
            word |= u32::from(bytes[next]) << bits;
            bits += 8;
            next += 1;
        }
        *d = base + (word & ((1 << k) - 1));
        base = *d + 1;
        word >>= k;
        bits -= k;
    }
}

// False leaves the caller on its ordinary sparse scoring loop.
#[allow(unused_variables)]
pub(crate) fn dense(
    lengths: &[u32], weights: &[[u32; WINDOW]], masks: &[u128], idf: &[f64],
    avg: f64, out: &mut [f64; WINDOW],
) -> bool {
    #[cfg(target_arch = "x86_64")]
    if accelerated() {
        assert!(lengths.len() == WINDOW && weights.len() == idf.len() && masks.len() == idf.len());
        // SAFETY: all columns are full windows and the CPU supports AVX2.
        unsafe { x86::rank(lengths, weights, masks, idf, avg, out); }
        return true;
    }
    false
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::WINDOW;
    use std::arch::x86_64::*;

    // VPSHUFB indexes two independent 16-byte halves. Broadcast the same
    // packed word to both, gathering up to three adjacent bytes per gap.
    const fn plans() -> [([u8; 32], [u32; 8]); 17] {
        let mut table = [([0x80; 32], [0; 8]); 17];
        let mut k = 1;
        while k <= 16 {
            let mut j = 0;
            while j < 8 {
                let offset = j * k;
                let mut byte = 0;
                while byte < 3 && offset / 8 + byte < k {
                    table[k].0[j * 4 + byte] = (offset / 8 + byte) as u8;
                    byte += 1;
                }
                table[k].1[j] = (offset % 8) as u32;
                j += 1;
            }
            k += 1;
        }
        table
    }
    static PLANS: [([u8; 32], [u32; 8]); 17] = plans();

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn unpack(bytes: &[u8], k: u32, first: u32, out: &mut [u32]) -> usize {
        let (indices, shifts) = &PLANS[k as usize];
        // SAFETY: each static array occupies exactly 32 bytes.
        let indices = unsafe { _mm256_loadu_si256(indices.as_ptr().cast()) };
        let shifts = unsafe { _mm256_loadu_si256(shifts.as_ptr().cast()) };
        let mask = _mm256_set1_epi32((1 << k) - 1);
        let one = _mm256_set1_epi32(1);
        let mut last = _mm256_set1_epi32(first as i32 - 1);
        let mut p = 0;
        let mut n = 0;
        while p + 16 <= bytes.len() && n + 8 <= out.len() {
            // SAFETY: loop guards cover 16 input bytes and 8 output words.
            let raw = unsafe { _mm_loadu_si128(bytes.as_ptr().add(p).cast()) };
            let lanes = _mm256_shuffle_epi8(_mm256_broadcastsi128_si256(raw), indices);
            let gaps = _mm256_and_si256(_mm256_srlv_epi32(lanes, shifts), mask);
            let mut sums = _mm256_add_epi32(gaps, one);
            sums = _mm256_add_epi32(sums, _mm256_slli_si256::<4>(sums));
            sums = _mm256_add_epi32(sums, _mm256_slli_si256::<8>(sums));
            // The byte shifts restart at lane four. Carry the low half's
            // total into the high half before adding the preceding ID.
            let carry = _mm256_permute2x128_si256::<0x08>(sums, sums);
            sums = _mm256_add_epi32(sums, _mm256_shuffle_epi32::<0xff>(carry));
            sums = _mm256_add_epi32(sums, last);
            unsafe { _mm256_storeu_si256(out.as_mut_ptr().add(n).cast(), sums); }
            last = _mm256_permutevar8x32_epi32(sums, _mm256_set1_epi32(7));
            p += k as usize;
            n += 8;
        }
        n
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn rank(
        lengths: &[u32], weights: &[[u32; WINDOW]], masks: &[u128], idf: &[f64],
        avg: f64, out: &mut [f64; WINDOW],
    ) {
        let lane_bits = _mm256_setr_epi64x(1, 2, 4, 8);
        for j in (0..WINDOW).step_by(4) {
            // SAFETY: j+4 <= WINDOW. Bias the unsigned lengths to signed
            // integers for AVX2 conversion, then undo the bias exactly.
            let len = unsafe { _mm_loadu_si128(lengths.as_ptr().add(j).cast()) };
            let signed = _mm_xor_si128(len, _mm_set1_epi32(i32::MIN));
            let len = _mm256_add_pd(_mm256_cvtepi32_pd(signed), _mm256_set1_pd(2147483648.0));
            let ratio = _mm256_div_pd(_mm256_mul_pd(_mm256_set1_pd(0.75), len), _mm256_set1_pd(avg));
            let penalty = _mm256_mul_pd(_mm256_set1_pd(1.2), _mm256_add_pd(_mm256_set1_pd(0.25), ratio));
            let mut total = _mm256_setzero_pd();
            // Preserve the scalar order and divisions. Missing weights may
            // contain stale values from an earlier window, so mask them.
            for i in 0..idf.len() {
                let flags = _mm256_set1_epi64x((masks[i] >> j) as i64);
                let present = _mm256_cmpeq_epi64(_mm256_and_si256(flags, lane_bits), lane_bits);
                // SAFETY: j+4 <= WINDOW. TF <= 25*MAX_HITS fits in i32.
                let w = unsafe { _mm_loadu_si128(weights[i].as_ptr().add(j).cast()) };
                let w = _mm256_and_pd(_mm256_cvtepi32_pd(w), _mm256_castsi256_pd(present));
                let tf = _mm256_div_pd(w, _mm256_set1_pd(5.0));
                let score = _mm256_div_pd(_mm256_mul_pd(tf, _mm256_set1_pd(2.2)),
                                          _mm256_add_pd(tf, penalty));
                total = _mm256_add_pd(total, _mm256_mul_pd(_mm256_set1_pd(idf[i]), score));
            }
            // SAFETY: the last iteration writes slots 124 through 127.
            unsafe { _mm256_storeu_pd(out.as_mut_ptr().add(j), total); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::Writer;
    use std::{hint::black_box, time::Instant};

    fn packed(k:u32, n:usize) -> (Vec<u8>,Vec<u32>) {
        let mut writer=Writer::default();
        let mut state=0xab53_7821u32;
        let mut next=157u32;
        let mut ids=Vec::new();
        for i in 0..n {
            state=state.wrapping_mul(1664525).wrapping_add(1013904223);
            let gap=(if i%19==0 {u32::MAX} else {state>>16}) & ((1<<k)-1);
            writer.put(gap,k);
            ids.push(next+gap);
            next+=gap+1;
        }
        (writer.finish(),ids)
    }

    #[test]
    fn all_gap_widths_and_tails() {
        for k in 0..=16 {
            for n in (0..=72).chain([127,128,129,255,256,505,507,511,512]) {
                let (data,ids)=packed(k,n);
                let mut out=vec![0;n];
                gaps(&data,k,157,&mut out);
                assert_eq!(out,ids,"width {k}, length {n}");
                out.fill(0);
                scalar_gaps(&data,k,157,&mut out);
                assert_eq!(out,ids);
            }
        }
    }

    fn scalar_rank(lengths:&[u32], weights:&[[u32;WINDOW]], masks:&[u128], idf:&[f64],
                   avg:f64, scores:&mut [f64;WINDOW]) {
        for j in 0..WINDOW {
            let penalty=1.2*(0.25+0.75*lengths[j] as f64/avg);
            let mut value=0.0;
            for i in 0..idf.len() {
                if masks[i]&(1u128<<j)!=0 {
                    let tf=weights[i][j] as f64/5.0;
                    value+=idf[i]*((tf*2.2)/(tf+penalty));
                }
            }
            scores[j]=value;
        }
    }

    #[test]
    fn rank_preserves_masks_rounding_and_full_unsigned_lengths() {
        let lengths:[u32;WINDOW]=std::array::from_fn(|j|[1,95,512,7,123456,u32::MAX][j%6]);
        let weights:[[u32;WINDOW];4]=std::array::from_fn(|i|
            std::array::from_fn(|j|[5,1,32,25<<24,82,17,189][(j+i)%7]));
        let masks=[u128::MAX/3,0x4028_5dbf_eeee_7741_e312_fc88_7777_7322,1<<127,u128::MAX];
        let idf=[0.000001,1.23456789,23.4,1.0];
        for n in 1..=4 {
            for avg in [1.0,143.76,1000000.5] {
                let mut scalar=[0.;WINDOW];
                let mut vector=[0.;WINDOW];
                scalar_rank(&lengths,&weights[..n],&masks[..n],&idf[..n],avg,&mut scalar);
                let used=dense(&lengths,&weights[..n],&masks[..n],&idf[..n],avg,&mut vector);
                assert_eq!(used,accelerated());
                if used {assert_eq!(vector.map(f64::to_bits),scalar.map(f64::to_bits));}
            }
        }
    }

    #[test]
    #[ignore = "release-mode microbenchmark"]
    fn measure_posting_codec_lanes() {
        let (data,ids)=packed(6,512);
        let lengths:[u32;WINDOW]=std::array::from_fn(|j|123+j as u32);
        let weights:[[u32;WINDOW];3]=std::array::from_fn(|i|
            std::array::from_fn(|j|((j*i)%51+5) as u32));
        let masks=[u128::MAX,u128::MAX/3,u128::MAX/5];
        let idf=[0.12,0.91,2.75];
        let mut scores=[0.;WINDOW];
        let mut out=[0;512];
        let mut nanos=[[0u128;2];2];
        let rounds=5000;
        for selected in [false,true,true,false] {
            let start=Instant::now();
            for _ in 0..rounds {
                if selected {gaps(black_box(&data),6,157,&mut out);}
                else {scalar_gaps(black_box(&data),6,157,&mut out);}
                black_box(&out);
            }
            nanos[selected as usize][0]+=start.elapsed().as_nanos();
            assert_eq!(&out[..],&ids[..]);
            let start=Instant::now();
            for _ in 0..rounds {
                let w=black_box(&weights);
                let m=black_box(&masks);
                if !selected || !dense(&lengths,w,m,&idf,200.,&mut scores) {
                    scalar_rank(&lengths,w,m,&idf,200.,&mut scores);
                }
                black_box(&scores);
            }
            nanos[selected as usize][1]+=start.elapsed().as_nanos();
        }
        let per=|path:usize,kernel:usize,n:usize|nanos[path][kernel] as f64/(2*rounds*n) as f64;
        println!("LANES avx2={} scalar_gap_ns={:.3} selected_gap_ns={:.3} scalar_rank_ns={:.3} selected_rank_ns={:.3}",
            accelerated(),per(0,0,512),per(1,0,512),per(0,1,WINDOW),per(1,1,WINDOW));
    }
}
