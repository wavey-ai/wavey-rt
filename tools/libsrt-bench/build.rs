use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    for pkg in ["srt", "librist"] {
        if let Ok(out) = Command::new("pkg-config")
            .args(["--libs-only-L", pkg])
            .output()
        {
            if out.status.success() {
                for tok in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                    if let Some(dir) = tok.strip_prefix("-L") {
                        println!("cargo:rustc-link-search=native={dir}");
                    }
                }
            }
        }
    }
    for dir in ["/opt/homebrew/lib", "/usr/local/lib"] {
        if std::path::Path::new(dir).exists() {
            println!("cargo:rustc-link-search=native={dir}");
        }
    }
    println!("cargo:rustc-link-lib=dylib=srt");
    println!("cargo:rustc-link-lib=dylib=rist");
}
