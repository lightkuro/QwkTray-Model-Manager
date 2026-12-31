//! The context slider's scale: every doubling (4K, 8K, 16K…) has the same width and four steps, so a step is 1K near
//! the start and 16K from 64K on. It ends at what the model was trained for.

const LOW: u64 = 4096;
/// for a model whose file doesn't say
const UNKNOWN: u32 = 131_072;

/// The sizes the slider stops at.
pub fn stops(max: u32) -> Vec<u32> {
    let max = if max == 0 { UNKNOWN } else { max };
    let mut out: Vec<u32> = (0..80u32).map(|i| (LOW / 4) * (4 + i as u64 % 4) << (i / 4)).take_while(|c| *c < max as u64).map(|c| c as u32).collect();
    out.push(max);
    out
}

pub fn stop(i: i32, max: u32) -> u32 {
    let s = stops(max);
    s[(i.max(0) as usize).min(s.len() - 1)]
}

/// Where a size is on the slider, in stops: 2.5 is halfway between the third and the fourth.
pub fn place(ctx: u32, max: u32) -> f32 {
    let s = stops(max);
    match s.iter().position(|c| *c >= ctx) {
        Some(0) => 0.0,
        Some(i) => i as f32 - (s[i] - ctx) as f32 / (s[i] - s[i - 1]) as f32,
        None => (s.len() - 1) as f32,
    }
}

/// "24K", "1M", "1.25M": in units of 1,024, as model makers count.
pub fn name(c: u32) -> String {
    if c >= 1 << 20 {
        let t = format!("{:.2}", c as f64 / (1 << 20) as f64);
        format!("{}M", t.trim_end_matches('0').trim_end_matches('.'))
    } else {
        format!("{}K", (c as f64 / 1024.0).round())
    }
}

/// "65,536"
pub fn exact(c: u32) -> String {
    let d = c.to_string();
    let n = d.len();
    d.chars().enumerate().flat_map(|(i, ch)| (i > 0 && (n - i) % 3 == 0).then_some(',').into_iter().chain([ch])).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_grow_with_the_size() {
        let s = stops(262_144);
        let k: Vec<u32> = s.iter().map(|c| c / 1024).collect();
        assert_eq!(k, [4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256]);
        assert_eq!(*stops(1 << 20).last().unwrap(), 1 << 20);
        // it ends where the model does, and starts there for a tiny one
        assert_eq!(stops(40_960).iter().rev().take(2).copied().collect::<Vec<_>>(), [40_960, 32_768]);
        assert_eq!(stops(2048), [2048]);
        assert_eq!(*stops(0).last().unwrap(), 131_072);
        assert_eq!(*stops(u32::MAX).last().unwrap(), u32::MAX);
    }

    #[test]
    fn a_size_and_its_place_agree() {
        for max in [40_960, 131_072, 262_144, 1 << 20] {
            for (i, c) in stops(max).iter().enumerate() {
                assert_eq!(place(*c, max), i as f32);
                assert_eq!(stop(i as i32, max), *c);
            }
        }
        // a typed size sits between two stops
        assert_eq!(place(72 * 1024, 262_144), 16.5);
        assert_eq!((place(1000, 262_144), place(1 << 20, 262_144)), (0.0, 24.0));
        assert_eq!((stop(-3, 8192), stop(99, 8192)), (4096, 8192));
    }

    #[test]
    fn sizes_in_words() {
        assert_eq!((name(65_536), name(1 << 20), name(1_310_720), name(100_000)), ("64K".into(), "1M".into(), "1.25M".into(), "98K".into()));
        assert_eq!((exact(65_536), exact(1_048_576), exact(512)), ("65,536".into(), "1,048,576".into(), "512".into()));
    }
}
