//! Lists the implementations compiled in, which of them this CPU can run, and
//! the one that is used. `cargo run -p aes-gcm-simd --example kernels`

use aes_gcm_simd::Kernel;

fn main() {
    let selected = Kernel::selected();
    for kernel in Kernel::all() {
        let state = match (kernel.is_supported(), kernel == selected) {
            (true, true) => "selected",
            (true, false) if kernel.self_test() => "supported",
            (true, false) => "supported, FAILS its self-test",
            (false, _) => "not supported by this CPU",
        };
        println!("{:24}{state}", kernel.name());
    }
}
