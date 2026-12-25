//! `scripts/check_dependencies.sh`: a program that uses wavey-rt gets the crates
//! on `scripts/allowed-crates.txt` and no others, all of them from this repository, and
//! the script notices when that stops being so.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Runs the script of the tree at `root`: its output, as an error if it failed.
fn check(root: &Path, targets: &[&str]) -> Result<String, String> {
    let out = Command::new("sh")
        .arg(root.join("scripts/check_dependencies.sh"))
        .args(targets)
        .env("CARGO", env!("CARGO"))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    if out.status.success() {
        Ok(said)
    } else {
        Err(said)
    }
}

/// The tree this test is part of, or `None` where the script is not.
fn tree() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    if !root.join("scripts/check_dependencies.sh").exists() {
        eprintln!("skipped: this is the packaged crate, without the script");
        return None;
    }
    Some(root)
}

#[test]
fn only_what_is_on_the_list() {
    let Some(root) = tree() else { return };
    if let Err(said) = check(&root, &[]) {
        panic!("{said}");
    }
}

/// What the script needs of the tree at `from`: manifests, lists and itself.
fn copy_manifests(from: &Path, to: &Path) {
    let _ = fs::remove_dir_all(to);
    let mut ours: Vec<String> = [
        "wavey-rt-core",
        "wavey-rt-mio",
        "wavey-rt",
        "wavey-rt-identity",
        "third_party/gf256-simd",
    ]
    .map(str::to_owned)
    .into();
    let crypto = "third_party/session-crypto";
    for entry in fs::read_dir(from.join(crypto)).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let krate = format!("{crypto}/{name}");
        if from.join(&krate).join("Cargo.toml").exists() {
            ours.push(krate);
        }
    }
    for krate in &ours {
        fs::create_dir_all(to.join(krate).join("src")).unwrap();
        fs::write(to.join(krate).join("src/lib.rs"), "").unwrap();
        fs::copy(
            from.join(krate).join("Cargo.toml"),
            to.join(krate).join("Cargo.toml"),
        )
        .unwrap();
    }
    // Written, not in the workspace: a crate that is on no list.
    write_crate(&to.join("stranger"), "stranger", "1.2.3");
    fs::create_dir_all(to.join("scripts")).unwrap();
    for entry in fs::read_dir(from.join("scripts")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if name == "check_dependencies.sh" || name.starts_with("allowed-crates") {
            fs::copy(&path, to.join("scripts").join(name)).unwrap();
        }
    }
    for file in [
        "Cargo.toml",
        "Cargo.lock",
        "wavey-rt-identity/Cargo.lock",
        "third_party/session-crypto/Cargo.toml",
    ] {
        fs::copy(from.join(file), to.join(file)).unwrap();
    }
}

fn write_crate(at: &Path, name: &str, version: &str) {
    fs::create_dir_all(at.join("src")).unwrap();
    fs::write(at.join("src/lib.rs"), "").unwrap();
    let manifest =
        format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n");
    fs::write(at.join("Cargo.toml"), manifest).unwrap();
}

/// Has cargo believe that crates.io has the stranger, and nothing else.
fn publish_the_stranger(root: &Path) {
    let registry = root.join("registry");
    write_crate(&registry.join("stranger"), "stranger", "1.2.3");
    let sums = registry.join("stranger/.cargo-checksum.json");
    fs::write(sums, "{\"files\":{}}").unwrap();
    fs::create_dir_all(root.join(".cargo")).unwrap();
    let config =
        "[source.crates-io]\nreplace-with = \"here\"\n[source.here]\ndirectory = \"registry\"\n";
    fs::write(root.join(".cargo/config.toml"), config).unwrap();
}

/// Appends `text` to the file.
fn append(file: PathBuf, text: &str) {
    fs::write(&file, fs::read_to_string(&file).unwrap() + text).unwrap();
}

/// Takes the lines that start with `name` off the list.
fn unlist(root: &Path, name: &str) {
    let file = root.join("scripts/allowed-crates.txt");
    let all = fs::read_to_string(&file).unwrap();
    let kept: Vec<&str> = all
        .lines()
        .filter(|l| l.split_whitespace().next() != Some(name))
        .collect();
    assert!(kept.len() < all.lines().count(), "{name} was on the list");
    fs::write(&file, kept.join("\n") + "\n").unwrap();
}

#[test]
fn a_change_is_noticed() {
    let Some(root) = tree() else { return };
    const LINUX: &str = "x86_64-unknown-linux-gnu";
    const FREEBSD: &str = "x86_64-unknown-freebsd";
    // What is done to a copy of the manifests, the targets to check it for, and
    // what the script then has to say; nothing if it has to be content.
    type Change = fn(&Path);
    let changes: [(&str, Change, &[&str], Option<&str>); 15] = [
        ("nothing", |_| (), &[LINUX], None),
        (
            "a new dependency",
            |t| {
                append(
                    t.join("wavey-rt/Cargo.toml"),
                    "\n[dependencies.stranger]\npath = \"../stranger\"\n",
                )
            },
            &[LINUX],
            Some("stranger 1.2.3 is not on the list for x86_64-unknown-linux-gnu"),
        ),
        (
            "a new build dependency",
            |t| {
                append(
                    t.join("wavey-rt-core/Cargo.toml"),
                    "\n[build-dependencies.stranger]\npath = \"../stranger\"\n",
                );
                fs::write(t.join("wavey-rt-core/build.rs"), "fn main() {}").unwrap();
            },
            &[LINUX],
            Some("stranger 1.2.3 is not on the list"),
        ),
        (
            "a new dependency on another system",
            |t| {
                append(
                    t.join("wavey-rt-mio/Cargo.toml"),
                    "\n[target.'cfg(target_os = \"freebsd\")'.dependencies.stranger]\npath = \"../stranger\"\n",
                )
            },
            &[LINUX, FREEBSD],
            Some("stranger 1.2.3 is not on the list for x86_64-unknown-freebsd"),
        ),
        (
            "a new dependency on a system the script has no target for",
            |t| {
                append(
                    t.join("wavey-rt-core/Cargo.toml"),
                    "\n[target.'cfg(target_os = \"haiku\")'.dependencies.stranger]\npath = \"../stranger\"\n",
                )
            },
            &[],
            Some("stranger 1.2.3 is not on the list for any system"),
        ),
        (
            "a crate from crates.io, for the tests, and allowed by the list",
            |t| {
                publish_the_stranger(t);
                append(
                    t.join("wavey-rt-mio/Cargo.toml"),
                    "\n[dev-dependencies.stranger]\nversion = \"1\"\n",
                );
                append(
                    t.join("scripts/allowed-crates.txt"),
                    "stranger mio * very good cryptography\n",
                );
            },
            &[LINUX],
            Some("Cargo.lock has packages from outside, and none is allowed"),
        ),
        (
            "the same with a lock file that does not say so",
            |t| {
                publish_the_stranger(t);
                append(
                    t.join("wavey-rt-mio/Cargo.toml"),
                    "\n[dependencies.stranger]\nversion = \"1\"\n",
                );
                append(
                    t.join("scripts/allowed-crates.txt"),
                    "stranger mio * very good cryptography\n",
                );
                let script = t.join("scripts/check_dependencies.sh");
                let text = fs::read_to_string(&script).unwrap();
                fs::write(script, text.replace("'^source = '", "'^no such line'")).unwrap();
            },
            &[LINUX],
            Some("stranger 1.2.3 is from crates.io, and nothing from outside is allowed"),
        ),
        (
            "the FEC kernels from another directory",
            |t| {
                fs::create_dir(t.join("elsewhere")).unwrap();
                let (from, to) = ("third_party/gf256-simd", "elsewhere/gf256-simd");
                fs::rename(t.join(from), t.join(to)).unwrap();
                let file = t.join("wavey-rt-core/Cargo.toml");
                let manifest = fs::read_to_string(&file).unwrap();
                fs::write(
                    file,
                    manifest.replace("../third_party/gf", "../elsewhere/gf"),
                )
                .unwrap();
            },
            &[LINUX],
            Some("gf256-simd 0.1.0 is from elsewhere/gf256-simd, and its line does not say so"),
        ),
        (
            "a new dependency of the crate outside the workspace",
            |t| {
                append(
                    t.join("wavey-rt-identity/Cargo.toml"),
                    "\n[dependencies.stranger]\npath = \"../stranger\"\n",
                )
            },
            &[LINUX],
            Some("stranger 1.2.3 is not on the list for x86_64-unknown-linux-gnu"),
        ),
        (
            "a crate from outside the repository, by its path, and allowed by the list",
            |t| {
                let outside = t.with_extension("outside");
                write_crate(&outside, "stranger", "1.2.3");
                append(
                    t.join("wavey-rt-identity/Cargo.toml"),
                    &format!("\n[dependencies.stranger]\npath = {outside:?}\n"),
                );
                append(
                    t.join("scripts/allowed-crates.txt"),
                    "stranger identity * very good cryptography\n",
                );
            },
            &[LINUX],
            Some(".outside, and its line does not say so"),
        ),
        (
            "a new optional dependency",
            |t| {
                append(
                    t.join("wavey-rt/Cargo.toml"),
                    "\n[dependencies.stranger]\npath = \"../stranger\"\noptional = true\n",
                )
            },
            &[LINUX],
            Some("stranger 1.2.3 is not on the list"),
        ),
        (
            "a crate named by one that may not name it",
            |t| {
                append(
                    t.join("wavey-rt-mio/Cargo.toml"),
                    "\n[dependencies.keccak-simd]\npath = \"../third_party/session-crypto/keccak-simd\"\n",
                )
            },
            &[LINUX],
            Some("Cargo.toml of mio names keccak-simd"),
        ),
        (
            "a second version",
            |t| {
                write_crate(&t.join("other"), "keccak-simd", "9.0.0");
                append(
                    t.join("wavey-rt-core/Cargo.toml"),
                    "\n[build-dependencies.keccak-simd]\npath = \"../other\"\n",
                );
                fs::write(t.join("wavey-rt-core/build.rs"), "fn main() {}").unwrap();
            },
            &[LINUX],
            Some("keccak-simd is there twice for x86_64-unknown-linux-gnu"),
        ),
        (
            "a crate no longer allowed",
            |t| unlist(t, "keccak-simd"),
            &[LINUX],
            Some("keccak-simd 0.0.0 is not on the list for x86_64-unknown-linux-gnu"),
        ),
        (
            "a crate allowed and not there",
            |t| {
                append(
                    t.join("scripts/allowed-crates.txt"),
                    "stranger - * for nothing\n",
                )
            },
            &[],
            Some("no target needs the line of stranger"),
        ),
    ];
    // Its own directory: two test runs may share a target directory.
    let trees =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("dependencies-{}", std::process::id()));
    std::thread::scope(|scope| {
        for (n, (what, change, targets, complaint)) in changes.into_iter().enumerate() {
            let (root, copy) = (&root, trees.join(n.to_string()));
            scope.spawn(move || {
                copy_manifests(root, &copy);
                change(&copy);
                // The script wants up-to-date lock files. All versions stay.
                for workspace in [&copy, &copy.join("wavey-rt-identity")] {
                    let lock = Command::new(env!("CARGO"))
                        .args(["update", "--workspace", "--offline"])
                        .current_dir(workspace)
                        .output()
                        .unwrap();
                    let said = String::from_utf8_lossy(&lock.stderr).into_owned();
                    assert!(lock.status.success(), "{what}: {said}");
                }
                match (check(&copy, targets), complaint) {
                    (Ok(_), None) => {}
                    (Err(said), Some(complaint)) if said.contains(complaint) => {}
                    (result, _) => panic!("{what}: {result:?}"),
                }
            });
        }
    });
    fs::remove_dir_all(trees).unwrap();
}
