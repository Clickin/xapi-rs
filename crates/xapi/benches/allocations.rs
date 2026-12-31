mod common;
#[path = "common/counter.rs"]
mod counter;
use counter::measure;

fn main() {
    counter::header();
    common::run();
}
