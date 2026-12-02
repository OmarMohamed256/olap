// Appends the index of every i with values[i] < bound to out.
pub fn select_lt_branching(values: &[i32], bound: i32, out: &mut Vec<u16>) {
    for (i, &v) in values.iter().enumerate() {
        if v < bound {
            out.push(i as u16);
        }
    }
}
pub fn select_lt_branchless(values: &[i32], bound: i32, out: &mut Vec<u16>) {
    let mut n = out.len();
    out.resize(n + values.len(), 0);
    for (i, &v) in values.iter().enumerate() {
        out[n] = i as u16;
        n += (v < bound) as usize;
    }
    out.truncate(n);
}
// Pushes one u64 per 64 rows onto out: bit j of word w is set when values[w * 64 + j] < bound.
pub fn select_lt_bitmap(values: &[i32], bound: i32, out: &mut Vec<u64>) {
    for chunk in values.chunks(64) {
        let mut word: u64 = 0;
        // auto vectorized
        for (j, &v) in chunk.iter().enumerate() {
            let pass = (v < bound) as u64;
            word |= pass << j;
        }
        out.push(word);
    }
}

use std::arch::x86_64::*; // the CPU's SIMD instructions, one Rust function each

// select_lt_bitmap written by hand with AVX2: 4 rows per step, each shifted by its own
// amount with one vpsllvq. Callers must check is_x86_feature_detected!("avx2") first.
#[target_feature(enable = "avx2")] // lets this function (only) use AVX2 instructions
pub fn select_lt_bitmap_avx2(values: &[i32], bound: i32, out: &mut Vec<u64>) {
    let bounds = _mm_set1_epi32(bound); // [bound, bound, bound, bound]
    let four = _mm256_set1_epi64x(4); // [4, 4, 4, 4]
    for chunk in values.chunks(64) {
        let mut acc = _mm256_setzero_si256(); // 4 partial words, all 0
        let mut shifts = _mm256_setr_epi64x(0, 1, 2, 3); // j for each lane (setr: lane 0 first)
        let mut quads = chunk.chunks_exact(4); // groups of exactly 4 rows
        for q in &mut quads {
            // SAFETY: q is exactly 4 i32 = 16 bytes, and loadu has no alignment rule.
            let v = unsafe { _mm_loadu_si128(q.as_ptr().cast()) }; // vmovdqu: 4 × i32
            let yes = _mm_cmpgt_epi32(bounds, v); // vpcmpgtd: all ones where bound > v
            let wide = _mm256_cvtepi32_epi64(yes); // vpmovsxdq: 4 × i32 → 4 × i64
            let bits = _mm256_srli_epi64(wide, 63); // vpsrlq: all ones → 1, 0 → 0
            acc = _mm256_or_si256(acc, _mm256_sllv_epi64(bits, shifts)); // vpsllvq, vpor
            shifts = _mm256_add_epi64(shifts, four); // j += 4 in every lane
        }
        // OR the 4 partial words into one; ::<k> picks lane k.
        let mut word = (_mm256_extract_epi64::<0>(acc)
            | _mm256_extract_epi64::<1>(acc)
            | _mm256_extract_epi64::<2>(acc)
            | _mm256_extract_epi64::<3>(acc)) as u64;
        // 1-3 leftover rows, only when the chunk length isn't a multiple of 4.
        let done = chunk.len() - quads.remainder().len();
        for (j, &v) in quads.remainder().iter().enumerate() {
            word |= ((v < bound) as u64) << (done + j);
        }
        out.push(word);
    }
}

#[cfg(test)] // compiled only by `cargo test`
mod tests {
    use super::*; // everything in this file

    #[test]
    fn branchless_matches_branching() {
        let values = crate::bench::random_values(65_536, 42);
        for bound in [0, 1, 50, 99, 100] {
            let mut branching = Vec::new();
            let mut branchless = Vec::new();
            select_lt_branching(&values, bound, &mut branching);
            select_lt_branchless(&values, bound, &mut branchless);
            assert_eq!(branching, branchless, "bound {bound}");
        }
    }

    #[test]
    fn branchless_appends() {
        let mut out = vec![7, 7];
        select_lt_branchless(&[5, 60, 3], 50, &mut out);
        assert_eq!(out, vec![7, 7, 0, 2]);
    }

    #[test]
    fn bitmap_small() {
        let mut out = Vec::new();
        select_lt_bitmap(&[5, 60, 3], 50, &mut out);
        assert_eq!(out, vec![0b101]); // rows 0 and 2 pass
    }

    #[test]
    fn bitmap_short_last_word() {
        let mut out = Vec::new();
        select_lt_bitmap(&[0; 65], 1, &mut out); // [0; 65] is 65 zeros
        assert_eq!(out, vec![u64::MAX, 1]); // rows 0-63 fill word 0; row 64 is bit 0 of word 1
    }

    #[test]
    fn bitmap_avx2_matches_bitmap() {
        // 1,003 rows: 15 full chunks, then 43 rows = 10 groups of 4 + 3 leftovers
        let values = crate::bench::random_values(1_003, 42);
        let mut scalar = Vec::new();
        let mut avx2 = Vec::new();
        select_lt_bitmap(&values, 50, &mut scalar);
        unsafe { select_lt_bitmap_avx2(&values, 50, &mut avx2) }; // this machine has AVX2
        assert_eq!(scalar, avx2);
    }
}
