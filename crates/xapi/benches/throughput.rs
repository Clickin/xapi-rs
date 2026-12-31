mod common;
use std::{hint::black_box, time::Instant};

fn measure<T>(key: &str, rows: usize, bytes: usize, mut op: impl FnMut() -> T) {
    let mut sample = |count: usize| {
        let start = Instant::now();
        for _ in 0..count {
            drop(black_box(op()));
        }
        start.elapsed().as_nanos() as f64 / count as f64
    };
    let cold = sample(1);
    // Keep the process-first sample, then allow CPU frequency to settle
    // before calibrating batches for the small request fixtures.
    if key == "startup,slice" {
        let start = Instant::now();
        while start.elapsed().as_millis() < 300 {
            sample(1024);
        }
    }
    let count = (3_000_000. / sample(2)).clamp(1., 10000.) as usize;
    let _ = sample(count);
    let mut samples = [0.; 11];
    for time in &mut samples {
        *time = sample(count);
    }
    samples.sort_by(f64::total_cmp);
    let ns = samples[5];
    let rate = 1e9 / ns;
    println!(
        "{key},{rows},{bytes},{cold:.0},{count},{:.1},{ns:.1},{:.1},{:.1},{:.2}",
        samples[2],
        samples[8],
        rows as f64 * rate,
        bytes as f64 * rate / 1048576.
    );
}
fn main() {
    println!("fixture,operation,rows,bytes,first_ns,batch,q1_ns,median_ns,q3_ns,rows_s,mib_s");
    common::run();
}
