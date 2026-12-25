//! `scripts/check_dependencies.sh`: a program that uses wavey-rt gets the crates
//! on `scripts/allowed-crates.txt` and no others, and the script notices when that
//! stops being so.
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
    let ours = [
        "wavey-rt-core",
        "wavey-rt-mio",
        "wavey-rt",
        "third_party/gf256-simd",
    ];
    for krate in ours {
        fs::create_dir_all(to.join(krate).join("src")).unwrap();
        fs::write(to.join(krate).join("src/lib.rs"), "").unwrap();
        fs::copy(
            from.join(krate).join("Cargo.toml"),
            to.join(krate).join("Cargo.toml"),
        )
        .unwrap();
    }
    // Written, not in the workspace: a crate that is on no list.
    fs::create_dir_all(to.join("stranger/src")).unwrap();
    fs::write(to.join("stranger/src/lib.rs"), "").unwrap();
    let manifest = "[package]\nname = \"stranger\"\nversion = \"1.2.3\"\nedition = \"2021\"\n";
    fs::write(to.join("stranger/Cargo.toml"), manifest).unwrap();
    fs::create_dir_all(to.join("scripts")).unwrap();
    for entry in fs::read_dir(from.join("scripts")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if name == "check_dependencies.sh" || name.starts_with("allowed-crates") {
            fs::copy(&path, to.join("scripts").join(name)).unwrap();
        }
    }
    for file in ["Cargo.toml", "Cargo.lock"] {
        fs::copy(from.join(file), to.join(file)).unwrap();
    }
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
    let changes: [(&str, Change, &[&str], Option<&str>); 9] = [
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
            "a crate of others named in a manifest",
            |t| {
                append(
                    t.join("wavey-rt-core/Cargo.toml"),
                    "\n[dependencies.rand_core]\nversion = \"0.10\"\n",
                )
            },
            &[LINUX],
            Some("Cargo.toml of core names rand_core"),
        ),
        (
            "a second version",
            |t| {
                append(
                    t.join("wavey-rt-core/Cargo.toml"),
                    "\n[dependencies.cpufeatures]\nversion = \"0.2\"\n",
                )
            },
            &[LINUX],
            Some("cpufeatures is there twice for x86_64-unknown-linux-gnu"),
        ),
        (
            "a crate no longer allowed",
            |t| unlist(t, "rand"),
            &[LINUX],
            Some("is not on the list for x86_64-unknown-linux-gnu"),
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
    let trees = Path::new(env!("CARGO_TARGET_TMPDIR")).join("dependencies");
    std::thread::scope(|scope| {
        for (n, (what, change, targets, complaint)) in changes.into_iter().enumerate() {
            let (root, copy) = (&root, trees.join(n.to_string()));
            scope.spawn(move || {
                copy_manifests(root, &copy);
                change(&copy);
                // The script wants an up-to-date lock file. All versions stay.
                let lock = Command::new(env!("CARGO"))
                    .args(["update", "--workspace", "--offline"])
                    .current_dir(&copy)
                    .output()
                    .unwrap();
                let said = String::from_utf8_lossy(&lock.stderr).into_owned();
                assert!(lock.status.success(), "{what}: {said}");
                match (check(&copy, targets), complaint) {
                    (Ok(_), None) => {}
                    (Err(said), Some(complaint)) if said.contains(complaint) => {}
                    (result, _) => panic!("{what}: {result:?}"),
                }
            });
        }
    });
}
