use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write as _;

pub trait Shape {
    fn area(&self) -> u64;
}

pub struct Square(pub u64);

impl Shape for Square {
    fn area(&self) -> u64 {
        self.0 * self.0
    }
}

pub struct Store {
    pub items: Vec<u64>,
    pub index: HashMap<u64, usize>,
    pub text: String,
}

// noalloc:root
pub fn grows(v: &mut Vec<u64>, x: u64) {
    v.push(x);
}

// noalloc:root
pub fn pushes_within_capacity(v: &mut Vec<u64>, x: u64) {
    if v.len() < v.capacity() {
        v.push(x);
    }
}

// noalloc:root
pub fn iterates(xs: &[u64]) -> u64 {
    xs.iter().filter(|&&x| x % 2 == 0).map(|x| x * 3).sum()
}

// noalloc:root
pub fn closure_allocates(xs: &[u64], out: &mut Vec<u64>) {
    xs.iter().for_each(|&x| out.push(x));
}

// noalloc:root
pub fn dynamic(s: &dyn Shape) -> u64 {
    s.area()
}

// noalloc:root
pub fn devirtualized() -> u64 {
    let s: &dyn Shape = &Square(3);
    s.area()
}

// noalloc:root
pub fn lookup(store: &Store, k: u64) -> Option<u64> {
    store.index.get(&k).map(|&i| store.items[i])
}

// noalloc:root
pub fn insert(store: &mut Store, k: u64) {
    store.index.insert(k, 0);
}

// noalloc:root
pub fn panics(xs: &[u64], i: usize) -> u64 {
    let x = xs[i];
    assert!(x != 7, "bad value {}", format!("{x}"));
    x.checked_mul(2).expect("overflow")
}

// noalloc:root
pub fn fails(x: u64) -> Result<u64, String> {
    if x == 0 {
        return Err(format!("zero is not allowed: {x}"));
    }
    Ok(x)
}

// noalloc:root
pub fn exempted(v: &mut Vec<u64>) {
    v.push(1); // noalloc:exempt startup: grows once
    // noalloc:exempt startup: grows once
    v.push(2);
}

// noalloc:root
pub fn writes_to_slice(buf: &mut [u8], n: u64) -> usize {
    let mut cursor = &mut buf[..];
    let before = cursor.len();
    let _ = write!(cursor, "{n} {}", n as usize);
    before - cursor.len()
}

// noalloc:root
pub fn writes_to_string(store: &mut Store, n: u64) {
    let _ = write!(store.text, "{n}");
}

// noalloc:root
pub fn calls_dep(xs: &[u64]) -> u64 {
    dep::sum(xs) + dep::apply(xs, |x| x + 1)
}

// noalloc:root
pub fn calls_dep_render(n: u64) -> usize {
    dep::render(n).len()
}

// noalloc:root
pub fn recursive(n: u64) -> u64 {
    if n == 0 { 0 } else { helper(n - 1) + recursive(n / 2) }
}

#[inline(never)]
fn helper(n: u64) -> u64 {
    let v = vec![n; n as usize];
    v.iter().sum()
}

// noalloc:root
pub fn generic<T: std::fmt::Display>(x: T, out: &mut String) {
    let _ = write!(out, "{x}");
}

pub fn use_generic(out: &mut String) {
    generic(1u8, out);
    generic("s", out);
}

// noalloc:root
pub fn boxes(n: u64) -> u64 {
    let b = Box::new(n);
    *b + 1
}

// noalloc:root
pub fn boxes_escaping(n: u64) -> Box<u64> {
    Box::new(n)
}

// noalloc:root
pub fn locks(m: &std::sync::Mutex<u64>) -> u64 {
    *m.lock().unwrap()
}

// noalloc:root
pub fn needless_exemption(xs: &[u64]) -> u64 {
    xs.iter().sum() // noalloc:exempt startup: nothing here allocates
}
