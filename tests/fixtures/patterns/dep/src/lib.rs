pub fn sum(xs: &[u64]) -> u64 {
    xs.iter().sum()
}

#[inline(never)]
pub fn render(n: u64) -> String {
    n.to_string()
}

pub fn apply<F: Fn(u64) -> u64>(xs: &[u64], f: F) -> u64 {
    xs.iter().map(|&x| f(x)).sum()
}
