// cargo run --release --example scanbench <dir>: time the class scanner alone
#[path = "../src/classmap.rs"]
mod classmap;
fn walk(d: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(d).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() { walk(&p, out) } else if p.extension().is_some_and(|x| x == "php") { out.push(p) }
    }
}
fn main() {
    let mut files = vec![];
    walk(std::path::Path::new(&std::env::args().nth(1).unwrap()), &mut files);
    let srcs: Vec<Vec<u8>> = files.iter().map(|f| std::fs::read(f).unwrap()).collect();
    let bytes: usize = srcs.iter().map(|s| s.len()).sum();
    let t = std::time::Instant::now();
    let mut n = 0;
    for s in &srcs { n += classmap::find_classes(s).len(); }
    eprintln!("{} files, {} KB, {} classes, single thread {:.1} ms", files.len(), bytes / 1024, n, t.elapsed().as_secs_f64() * 1000.0);
}
