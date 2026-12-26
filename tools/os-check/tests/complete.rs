//! That `src/lib.rs` leaves no declaration out, and what of the declarations
//! can only be checked by running it.

use std::path::Path;

/// Names that are ours alone: there is nothing to compare them with, or they
/// are compared under other names.
const OURS_ALONE: [&str; 3] = ["CLOEXEC", "SYS_BASE", "SYS_MMSG"];

/// `pub const`, `pub struct` and `pub fn` of the declarations are all named
/// in the lists.
#[test]
fn every_declaration_is_checked() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |file: &str| std::fs::read_to_string(root.join(file)).unwrap();
    let lists = read("src/lib.rs") + &read("tests/complete.rs");
    let checked: Vec<&str> = lists
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .collect();
    let os = root.join("../../wavey-rt-mio/src/os");
    let mut files = vec![os.join("libc.rs")];
    files.extend(
        std::fs::read_dir(os.join("libc"))
            .unwrap()
            .map(|f| f.unwrap().path()),
    );
    let mut count = 0;
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for line in text.lines() {
            let line = line.trim_start();
            let Some(item) = [
                "pub const fn ",
                "pub unsafe fn ",
                "pub const ",
                "pub struct ",
                "pub fn ",
            ]
            .iter()
            .find_map(|start| line.strip_prefix(start)) else {
                continue;
            };
            let name: String = item
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            count += 1;
            assert!(
                checked.contains(&&*name) || OURS_ALONE.contains(&&*name),
                "{name} of {} is not checked",
                file.display()
            );
        }
    }
    assert!(count > 200, "{count}");
}

/// Both crates call the same functions of the C library.
#[cfg(unix)]
#[test]
fn the_functions_are_the_same_symbols() {
    let mut tables = vec![os_check::UNIX];
    #[cfg(not(any(target_os = "illumos", target_os = "solaris")))]
    tables.push(os_check::FUNCTIONS);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    tables.push(os_check::LAB);
    #[cfg(target_os = "linux")]
    tables.push(os_check::LAB_LINUX);
    #[cfg(target_os = "macos")]
    tables.push(os_check::LAB_MACOS);
    for (i, [ours, theirs]) in tables.into_iter().flatten().enumerate() {
        assert_eq!(*ours as usize, *theirs as usize, "number {i}");
    }
}

/// The macros that walk control messages, over buffers of every length with
/// messages of odd sizes and lengths that are wrong.
#[cfg(all(target_os = "linux", not(target_env = "musl")))]
#[test]
fn control_messages_are_found_where_c_finds_them() {
    use os_check::ours;
    const WORDS: usize = 16;
    const WORD: usize = size_of::<usize>();
    const HEADER: usize = size_of::<ours::cmsghdr>();
    for first in (0..100).chain([usize::MAX / 2, usize::MAX - 40]) {
        for second in [0, HEADER - 1, HEADER, HEADER + 1, 64, usize::MAX] {
            for len in 0..=WORDS * WORD {
                let mut buf = [0usize; WORDS];
                buf[0] = first;
                let at = first.checked_next_multiple_of(WORD).unwrap_or(0) / WORD;
                if (HEADER / WORD..WORDS).contains(&at) {
                    buf[at] = second;
                }
                // SAFETY: plain data, valid when all-zero; the pointers are to
                // `buf`, which has `len` bytes and more.
                unsafe {
                    let mut o: ours::msghdr = std::mem::zeroed();
                    o.msg_control = buf.as_mut_ptr().cast();
                    o.msg_controllen = len;
                    let mut t: libc::msghdr = std::mem::zeroed();
                    t.msg_control = buf.as_mut_ptr().cast();
                    t.msg_controllen = len;
                    let what = format!("{first} {second} {len}");
                    let (a, b) = (ours::CMSG_FIRSTHDR(&o), libc::CMSG_FIRSTHDR(&t));
                    assert_eq!(a.cast::<u8>(), b.cast::<u8>(), "{what}");
                    if a.is_null() {
                        continue;
                    }
                    assert_eq!(ours::CMSG_DATA(a), libc::CMSG_DATA(b), "{what}");
                    let (a, b) = (ours::CMSG_NXTHDR(&o, a), libc::CMSG_NXTHDR(&t, b));
                    assert_eq!(a.cast::<u8>(), b.cast::<u8>(), "{what}");
                }
            }
        }
    }
}
