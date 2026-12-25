//! The README is read in the packaged crate and in copies of it too, so what it
//! links to has to be there.

#[test]
#[cfg_attr(miri, ignore = "looks at files")]
fn readme_links_lead_into_the_package() {
    let manifest = include_str!("../Cargo.toml");
    let (_, include) = manifest.split_once("include = [").unwrap();
    let (include, _) = include.split_once(']').unwrap();

    let readme = include_str!("../README.md");
    let links = readme.split("](").skip(1);
    let mut files = 0;
    for link in links.map(|rest| rest.split(')').next().unwrap()) {
        if link.starts_with("https://") || link.starts_with('#') {
            continue;
        }
        let top = link.split('/').next().unwrap();
        assert!(
            include.contains(&format!("\"/{top}\"")),
            "{link}: {top} is not packaged"
        );
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(link);
        assert!(path.exists(), "{link}: no such file");
        files += 1;
    }
    assert!(files > 0, "no link was checked");
}
