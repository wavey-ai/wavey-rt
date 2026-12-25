//! A reader of JSON, for vector files.

use crate::unhex;
use std::ops::Index;

/// A value in a JSON file. Numbers are whole numbers.
///
/// `value["name"]` and `value[0]` panic if there is no such thing, and so do the
/// methods if the value is of another kind; [`Json::get`] is for what may be
/// missing.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(missing_docs)]
pub enum Json {
    Null,
    Bool(bool),
    Number(i64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    /// Reads a file.
    #[must_use]
    pub fn read(path: &str) -> Self {
        Self::parse(&crate::read(path)).unwrap_or_else(|at| panic!("{path}: not JSON at byte {at}"))
    }

    /// Reads a text.
    ///
    /// # Errors
    ///
    /// Where the text is not JSON, or has a number that is not an `i64`.
    pub fn parse(text: &str) -> Result<Self, usize> {
        let mut p = Parser {
            text: text.as_bytes(),
            at: 0,
        };
        let value = p.value(0).ok_or(p.at)?;
        p.space();
        if p.at == text.len() {
            Ok(value)
        } else {
            Err(p.at)
        }
    }

    /// The member `name` of an object, if there is one.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Self> {
        match self {
            Self::Object(members) => members.iter().find(|(n, _)| n == name).map(|(_, v)| v),
            _ => panic!("not an object, looking for {name}"),
        }
    }

    /// The elements of an array.
    #[must_use]
    pub fn items(&self) -> &[Self] {
        match self {
            Self::Array(items) => items,
            other => panic!("not an array: {:.80}", format!("{other:?}")),
        }
    }

    /// The text of a string.
    #[must_use]
    pub fn str(&self) -> &str {
        match self {
            Self::String(s) => s,
            other => panic!("not a string: {:.80}", format!("{other:?}")),
        }
    }

    /// A number, as whatever type it fits.
    #[must_use]
    pub fn number<T: TryFrom<i64>>(&self) -> T {
        match self {
            Self::Number(n) => (*n)
                .try_into()
                .unwrap_or_else(|_| panic!("{n} is out of range")),
            other => panic!("not a number: {:.80}", format!("{other:?}")),
        }
    }

    /// True or false.
    #[must_use]
    pub fn bool(&self) -> bool {
        match self {
            Self::Bool(b) => *b,
            other => panic!("not true or false: {:.80}", format!("{other:?}")),
        }
    }

    /// The bytes that a string of hexadecimal digits stands for.
    #[must_use]
    pub fn hex(&self) -> Vec<u8> {
        unhex(self.str())
    }

    /// The same, if there have to be `N`.
    #[must_use]
    pub fn hex_array<const N: usize>(&self) -> [u8; N] {
        let bytes = self.hex();
        let len = bytes.len();
        bytes
            .try_into()
            .unwrap_or_else(|_| panic!("{len} bytes instead of {N}"))
    }

    /// Every test in `testGroups`, with its group: the files of ACVP and those of
    /// Wycheproof are both made like this.
    pub fn cases(&self) -> impl Iterator<Item = (&Self, &Self)> {
        let groups = self["testGroups"].items().iter();
        groups.flat_map(|g| g["tests"].items().iter().map(move |t| (g, t)))
    }
}

impl Index<&str> for Json {
    type Output = Self;
    fn index(&self, name: &str) -> &Self {
        self.get(name).unwrap_or_else(|| panic!("no member {name}"))
    }
}

impl Index<usize> for Json {
    type Output = Self;
    fn index(&self, i: usize) -> &Self {
        &self.items()[i]
    }
}

struct Parser<'a> {
    text: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn space(&mut self) {
        while matches!(self.text.get(self.at), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.at += 1;
        }
    }

    /// Skips space, and `what` if it comes next.
    fn take(&mut self, what: &[u8]) -> Option<()> {
        self.space();
        self.text[self.at..]
            .starts_with(what)
            .then(|| self.at += what.len())
    }

    /// Items up to `end`, separated by commas.
    fn list<T>(
        &mut self,
        end: &[u8],
        mut item: impl FnMut(&mut Self) -> Option<T>,
    ) -> Option<Vec<T>> {
        let mut items = Vec::new();
        if self.take(end).is_some() {
            return Some(items);
        }
        loop {
            items.push(item(self)?);
            if self.take(end).is_some() {
                return Some(items);
            }
            self.take(b",")?;
        }
    }

    fn value(&mut self, depth: usize) -> Option<Json> {
        if depth == 64 {
            return None;
        }
        self.space();
        Some(match self.text.get(self.at)? {
            b'{' => {
                self.at += 1;
                Json::Object(self.list(b"}", |p| {
                    p.space();
                    let name = p.string()?;
                    p.take(b":")?;
                    Some((name, p.value(depth + 1)?))
                })?)
            }
            b'[' => {
                self.at += 1;
                Json::Array(self.list(b"]", |p| p.value(depth + 1))?)
            }
            b'"' => Json::String(self.string()?),
            b't' => self.take(b"true").map(|()| Json::Bool(true))?,
            b'f' => self.take(b"false").map(|()| Json::Bool(false))?,
            b'n' => self.take(b"null").map(|()| Json::Null)?,
            _ => {
                let digits = |b: &&u8| b.is_ascii_digit() || **b == b'-';
                let len = self.text[self.at..].iter().take_while(digits).count();
                let number = std::str::from_utf8(&self.text[self.at..self.at + len]);
                let number = number.ok()?.parse().ok()?;
                self.at += len;
                Json::Number(number)
            }
        })
    }

    fn string(&mut self) -> Option<String> {
        self.text[self.at..].starts_with(b"\"").then_some(())?;
        self.at += 1;
        let mut bytes = Vec::new();
        loop {
            let rest = &self.text[self.at..];
            let len = rest.iter().position(|b| matches!(b, b'"' | b'\\'))?;
            bytes.extend_from_slice(&rest[..len]);
            self.at += len + 1;
            if rest[len] == b'"' {
                return String::from_utf8(bytes).ok();
            }
            let escape = *self.text.get(self.at)?;
            self.at += 1;
            let c = match escape {
                b'"' | b'\\' | b'/' => char::from(escape),
                b'b' => '\u{8}',
                b'f' => '\u{c}',
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'u' => {
                    let first = self.unit()?;
                    // Above U+FFFF, two in a row.
                    let units = if (0xD800..0xDC00).contains(&first) {
                        self.text[self.at..].starts_with(b"\\u").then_some(())?;
                        self.at += 2;
                        vec![first, self.unit()?]
                    } else {
                        vec![first]
                    };
                    char::decode_utf16(units).next()?.ok()?
                }
                _ => return None,
            };
            bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
    }

    /// Four hexadecimal digits.
    fn unit(&mut self) -> Option<u16> {
        let digits = std::str::from_utf8(self.text.get(self.at..self.at + 4)?).ok()?;
        self.at += 4;
        digits
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
            .then(|| u16::from_str_radix(digits, 16).ok())?
    }
}
