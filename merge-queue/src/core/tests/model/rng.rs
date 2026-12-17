//! The model's random numbers (a small xorshift seeded per case) and the knobs read from the environment.

pub(super) struct Rng(u64);
impl Rng {
    pub(super) fn new(seed: u64) -> Rng {
        let mut z = seed.wrapping_add(0x9E3779B97F4A7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        Rng((z ^ (z >> 31)) | 1)
    }
    pub(super) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub(super) fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { (self.next() >> 11) % n }
    }
    pub(super) fn pct(&mut self, p: u64) -> bool {
        self.below(100) < p
    }
}

pub(super) fn env(k: &str) -> bool {
    std::env::var(k).is_ok()
}

/// The windows of steps in which a person has the queue paused and frozen (`MQ_PAUSE`, `MQ_FREEZE`), drawn from a
/// stream of their own so that the seeds of the other sets stay what they were.
pub(super) fn windows(seed: u64) -> (Option<(u64, u64)>, Option<(u64, u64)>) {
    let mut r = Rng::new(seed ^ 0x5AFE_F00D);
    let mut window = |on: bool| on.then(|| { let from = r.below(80); (from, from + 1 + r.below(14)) });
    (window(env("MQ_PAUSE")), window(env("MQ_FREEZE")))
}
