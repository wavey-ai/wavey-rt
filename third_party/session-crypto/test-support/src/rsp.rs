//! The files of NIST's CAVP (`.rsp`), and others like them.
//!
//! ```text
//! # a comment
//! [L = 256]
//!
//! Len = 8
//! Msg = e9
//! MD = f0d04dd1e6cfc29a4460d521796852f25d9ef8d28b44ee91ff5b759d72c1e6d6
//! ```

use crate::unhex;

/// Lines `name = value` up to an empty line, and the `[name = value]` lines that
/// hold for them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    section: Vec<(String, String)>,
    fields: Vec<(String, String)>,
}

/// Reads a file.
#[must_use]
pub fn read(path: &str) -> Vec<Record> {
    let records = parse(&crate::read(path));
    assert!(!records.is_empty(), "{path}: nothing in it");
    records
}

/// Reads a text. A line without `=`, as the `FAIL` of the GCM files, is a name
/// with an empty value.
#[must_use]
pub fn parse(text: &str) -> Vec<Record> {
    let pair = |line: &str| {
        let (name, value) = line.split_once('=').unwrap_or((line, ""));
        (name.trim().to_owned(), value.trim().to_owned())
    };
    let (mut records, mut now) = (Vec::new(), Record::default());
    let mut section_is_new = true;
    for line in text.lines().map(str::trim).chain([""]) {
        if line.starts_with('#') {
            continue;
        }
        let bracket = line.strip_prefix('[').and_then(|l| l.strip_suffix(']'));
        if (line.is_empty() || bracket.is_some()) && !now.fields.is_empty() {
            section_is_new = false;
            records.push(now.clone());
            now.fields.clear();
        }
        if let Some(line) = bracket {
            if !section_is_new {
                now.section.clear();
                section_is_new = true;
            }
            now.section.push(pair(line));
        } else if !line.is_empty() {
            now.fields.push(pair(line));
        }
    }
    records
}

impl Record {
    /// The value of a line, in the record or in its section, if there is one.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        let mut all = self.fields.iter().chain(&self.section);
        all.find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    /// The same, if there has to be one.
    #[must_use]
    pub fn str(&self, name: &str) -> &str {
        self.get(name)
            .unwrap_or_else(|| panic!("no {name} in {self:?}"))
    }

    /// A decimal number.
    #[must_use]
    pub fn number(&self, name: &str) -> usize {
        let value = self.str(name);
        value.parse().unwrap_or_else(|_| panic!("{name} = {value}"))
    }

    /// The bytes that hexadecimal digits stand for.
    #[must_use]
    pub fn hex(&self, name: &str) -> Vec<u8> {
        unhex(self.str(name))
    }

    /// The same, if there have to be `N`.
    #[must_use]
    pub fn hex_array<const N: usize>(&self, name: &str) -> [u8; N] {
        let bytes = self.hex(name);
        let len = bytes.len();
        bytes
            .try_into()
            .unwrap_or_else(|_| panic!("{name}: {len} bytes instead of {N}"))
    }
}
