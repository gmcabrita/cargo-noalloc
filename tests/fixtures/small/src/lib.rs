// noalloc:root
pub fn handle(v: &mut Vec<u64>, x: u64) -> u64 {
    v.push(x);
    v.iter().sum()
}
