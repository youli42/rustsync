//! 块长度保持在旧协议允许的 16–256 KiB 内（尾块除外）。
use fastcdc::v2020::StreamCDC;
use std::io::Read;
const K: usize = 1024;
pub(crate) fn stream<R: Read>(reader: R, size: u64, legacy: bool) -> StreamCDC<R> {
    let (min, avg, max) = if legacy {
        (16, 64, 256)
    } else {
        match size {
            0..=131072 => (128, 192, 256),
            // 提高目标长度并收紧上限，兼顾块索引和局改重传。
            131073..=1_048_576 => (40, 76, 104),
            1_048_577..=8_388_608 => (40, 64, 128),
            _ => (32, 128, 256),
        }
    };
    StreamCDC::new(reader, min * K, avg * K, max * K)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn chunks(data: &[u8], legacy: bool) -> Vec<(blake3::Hash, usize)> {
        stream(data, data.len() as u64, legacy)
            .map(|part| {
                let body = part.unwrap().data;
                (blake3::hash(&body), body.len())
            })
            .collect()
    }
    #[test]
    fn small_files_and_legacy_limits() {
        for n in [
            1, 16384, 65536, 131071, 131072, 131073, 1048576, 1048577, 2097152, 8_388_608,
            8_388_609,
        ] {
            let mut data = vec![0; n];
            blake3::Hasher::new().finalize_xof().fill(&mut data);
            let plan = chunks(&data, false);
            if n <= 131072 {
                assert_eq!(plan.len(), 1)
            }
            assert_eq!(plan.iter().map(|p| p.1).sum::<usize>(), n);
            for (i, (_, len)) in plan.iter().enumerate() {
                let (min, max) = match n {
                    131_073..=1_048_576 => (40, 104),
                    1_048_577..=8_388_608 => (40, 128),
                    _ => (16, 256),
                };
                assert!(*len <= max * K && (*len >= min * K || i + 1 == plan.len()));
            }
        }
    }
    #[test]
    fn medium_edits_cost_no_more_than_legacy() {
        let mut bytes = [0usize; 2];
        let mut refs = [0usize; 2];
        for i in 0..4u64 {
            let mut data = vec![0; 600 * K];
            blake3::Hasher::new()
                .update(&i.to_le_bytes())
                .finalize_xof()
                .fill(&mut data);
            let before = [false, true].map(|legacy| chunks(&data, legacy));
            for byte in &mut data[200 * K..200 * K + 4096] {
                *byte ^= 1;
            }
            for (j, plan) in before.iter().enumerate() {
                refs[j] += plan.len();
                bytes[j] += chunks(&data, j == 1)
                    .iter()
                    .filter(|part| !plan.contains(part))
                    .map(|p| p.1)
                    .sum::<usize>();
            }
        }
        assert!(bytes[0] <= bytes[1], "adaptive/legacy delta {bytes:?}");
        assert!(refs[0] < refs[1], "adaptive/legacy refs {refs:?}");
    }
    #[test]
    #[ignore = "分块参数校准"]
    fn compare_profiles() {
        for n in [96 * K, 600 * K, 16 * 1024 * K] {
            for legacy in [true, false] {
                let start = std::time::Instant::now();
                let mut count = 0;
                let mut delta = 0;
                let mut total = 0;
                for i in 0..8u64 {
                    let mut data = vec![0; n];
                    blake3::Hasher::new()
                        .update(&i.to_le_bytes())
                        .finalize_xof()
                        .fill(&mut data);
                    let plan = chunks(&data, legacy);
                    count += plan.len();
                    data[n / 3] ^= 1;
                    for p in chunks(&data, legacy) {
                        if !plan.contains(&p) {
                            delta += p.1;
                        }
                        total += p.1;
                    }
                }
                eprintln!(
                    "profile bytes={n} legacy={legacy} chunks={count} delta={delta} ratio={:.4} cpu_wall={:?}",
                    1. - delta as f64 / total as f64,
                    start.elapsed()
                );
            }
        }
    }
}
