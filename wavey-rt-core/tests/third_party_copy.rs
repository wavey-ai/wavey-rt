//! `scripts/third_party_copy.sh`: the folders in third_party, our FEC kernels and our
//! cryptography, are the commits that their lists name, and the script notices when
//! they are not.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Runs the script of the tree at `root`: its output, as an error if it failed.
fn check(root: &Path) -> Result<String, String> {
    let out = Command::new("sh")
        .arg(root.join("scripts/third_party_copy.sh"))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    if out.status.success() {
        Ok(said)
    } else {
        Err(said)
    }
}

/// The tree this test is part of, or `None` where the script cannot run.
fn tree() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    if !root.join("scripts/third_party_copy.sh").exists() {
        eprintln!("skipped: this is the packaged crate, without the copy");
        return None;
    }
    if Command::new("git").arg("--version").output().is_err() {
        eprintln!("skipped: the script needs git");
        return None;
    }
    Some(root)
}

#[test]
fn the_copies_are_exact() {
    let Some(root) = tree() else { return };
    if let Err(said) = check(&root) {
        panic!("change the code in its own repository, not here:\n{said}");
    }
}

#[test]
fn a_changed_copy_is_noticed() {
    let Some(root) = tree() else { return };
    // What is done to the copy, given its folder and a path outside it.
    type Change = fn(&Path, &Path);
    let changes: [(&str, Change); 11] = [
        ("nothing", |_, _| ()),
        ("a file changed", |copy, _| {
            let file = copy.join("src/lib.rs");
            fs::write(&file, fs::read_to_string(&file).unwrap() + "\n").unwrap();
        }),
        ("a file missing", |copy, _| {
            fs::remove_file(copy.join("LICENSE")).unwrap();
        }),
        ("a file added", |copy, _| {
            fs::write(copy.join("src/more.rs"), "").unwrap();
        }),
        ("a file executable", |copy, _| {
            let mode = fs::Permissions::from_mode(0o755);
            fs::set_permissions(copy.join("src/lib.rs"), mode).unwrap();
        }),
        ("a file a link to its content", |copy, outside| {
            fs::rename(copy.join("src/lib.rs"), outside).unwrap();
            symlink(outside, copy.join("src/lib.rs")).unwrap();
        }),
        ("all of it a link", |copy, outside| {
            fs::rename(copy, outside).unwrap();
            symlink(outside, copy).unwrap();
        }),
        ("a file changed in the other copy", |copy, _| {
            let file = copy.join("../session-crypto/secret-bytes/src/ct.rs");
            fs::write(&file, fs::read_to_string(&file).unwrap() + "\n").unwrap();
        }),
        ("a file that was left out", |copy, _| {
            let folder = copy.join("../session-crypto/ml-kem-simd/tests/data");
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("SOURCES.md"), "").unwrap();
        }),
        ("a copy without a list", |copy, _| {
            fs::create_dir(copy.join("../more")).unwrap();
        }),
        ("a list without its copy", |copy, _| {
            fs::write(copy.join("../more.files"), "commit 0\n").unwrap();
        }),
    ];
    // Its own directory: two test runs may share a target directory.
    let trees = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("third_party_copy-{}", std::process::id()));
    let _ = fs::remove_dir_all(&trees);
    // Side by side: the script starts a dozen processes, and where starting one
    // is slow (some Macs) that would take half a minute.
    std::thread::scope(|scope| {
        for (i, (what, change)) in changes.into_iter().enumerate() {
            let (root, tree) = (&root, trees.join(i.to_string()));
            scope.spawn(move || {
                fs::create_dir_all(&tree).unwrap();
                let cp = Command::new("cp")
                    .arg("-R")
                    .args([root.join("scripts"), root.join("third_party")])
                    .arg(&tree)
                    .status();
                assert!(cp.unwrap().success());
                change(&tree.join("third_party/gf256-simd"), &tree.join("outside"));
                let said = check(&tree);
                assert_eq!(said.is_ok(), i == 0, "{what}: {said:?}");
            });
        }
    });
    fs::remove_dir_all(&trees).unwrap();
}
