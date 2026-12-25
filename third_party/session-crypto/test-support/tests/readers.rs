//! The readers of vector files.

use test_support::{hex, rsp, unhex, Json};

#[test]
fn json() {
    let text = r#" {"a": [1, -20, 9007199254740993], "b\n\u00e9\ud83d\ude00": "\"\\\/",
        "c": {"d": null, "e": true, "f": false}, "g": [], "h": {}, "hex": "00fFa9"} "#;
    let j = Json::parse(text).unwrap();
    assert_eq!(j["a"][1].number::<i32>(), -20);
    assert_eq!(j["a"].items()[2].number::<u64>(), 9_007_199_254_740_993);
    assert_eq!(j["b\n\u{e9}\u{1f600}"].str(), "\"\\/");
    assert_eq!(j["c"]["d"], Json::Null);
    assert!(j["c"]["e"].bool() && !j["c"]["f"].bool());
    assert!(j["g"].items().is_empty() && j.get("nothing").is_none());
    assert_eq!(j["hex"].hex(), [0, 255, 0xA9]);
    assert_eq!(j["hex"].hex_array::<3>(), [0, 255, 0xA9]);
}

#[test]
fn what_is_not_json() {
    let bad = [
        "",
        "{",
        "[1,]",
        "[1 2]",
        "{\"a\" 1}",
        "{a: 1}",
        "tru",
        "\"a",
        "\"\\x\"",
        "\"\\ud800\"",
        "1.5",
        "1e3",
        "--1",
        "[1]]",
        "\"\\u+123\"",
    ];
    for text in bad {
        assert!(Json::parse(text).is_err(), "{text}");
    }
    assert!(Json::parse(&"[".repeat(1000)).is_err());
}

#[test]
fn cases_of_groups() {
    let text = r#"{"testGroups": [{"n": 1, "tests": [{"m": 2}, {"m": 3}]},
        {"n": 4, "tests": []}, {"n": 5, "tests": [{"m": 6}]}]}"#;
    let j = Json::parse(text).unwrap();
    let all: Vec<[u8; 2]> = j
        .cases()
        .map(|(g, t)| [g["n"].number(), t["m"].number()])
        .collect();
    assert_eq!(all, [[1, 2], [1, 3], [5, 6]]);
}

#[test]
fn rsp_records() {
    let text = "# CAVS\r\n#  L = 1\r\n\r\n[Keylen = 256]\r\n[IVlen = 96]\r\n\r\nCount = 0\r\nKey = 0a\r\nCT =\r\nFAIL\r\n\
        \r\nCount = 1\r\nKey = 0b\r\n\r\n[Keylen = 128]\r\n\r\nCount = 2\r\nKey = 0C0d";
    let r = rsp::parse(text);
    assert_eq!(r.len(), 3);
    assert_eq!((r[0].number("Keylen"), r[0].number("IVlen")), (256, 96));
    assert_eq!((r[0].get("FAIL"), r[1].get("FAIL")), (Some(""), None));
    assert_eq!((r[0].hex("CT"), r[1].number("IVlen")), (vec![], 96));
    assert_eq!((r[2].number("Keylen"), r[2].get("IVlen")), (128, None));
    assert_eq!(r[2].hex_array::<2>("Key"), [12, 13]);
}

#[test]
fn hexadecimal() {
    let all: Vec<u8> = (0..=255).collect();
    assert_eq!(unhex(&hex(&all)), all);
    assert_eq!(unhex(&hex(&all).to_uppercase()), all);
    for bad in ["0", "0g", " 0", "+1"] {
        assert!(std::panic::catch_unwind(|| unhex(bad)).is_err(), "{bad}");
    }
}
