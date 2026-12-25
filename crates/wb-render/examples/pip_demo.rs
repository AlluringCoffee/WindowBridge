//! Manual check: `cargo run -p wb-render --example pip_demo [-- --idle]`.
//! Default: updates a few tiles once per second for 3 s, then exits. `--idle`: static for 5 s.

fn main() {
    let idle = std::env::args().any(|a| a == "--idle");
    if let Err(e) = wb_render::run_demo(idle) {
        eprintln!("pip_demo failed: {e}");
        std::process::exit(1);
    }
}
