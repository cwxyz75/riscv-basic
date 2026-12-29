//! FA9: `profile::json` against `data::from_json`, the shell's reader of the same language, written separately and held to the JSON test suite (an
//! independent oracle). Every corpus text, and every one-byte mutation, deletion and truncation of it, is accepted by both or refused by both, with the
//! same value (a number that is not a whole 64-bit integer is only "other" to a profile).
use profile::json::{parse, Json};

fn same(a: &Json, b: &data::Value) -> bool {
    match (a, b) {
        (Json::Null, data::Value::Null) => true,
        (Json::Bool(x), data::Value::Bool(y)) => x == y,
        (Json::Int(x), data::Value::Num(data::Number::Int(y))) => x == y,
        (Json::Other, data::Value::Num(data::Number::Dec(_))) => true,
        (Json::Str(x), data::Value::Str(y)) => x.as_str() == y,
        (Json::List(x), data::Value::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y))
        }
        (Json::Map(x), data::Value::Map(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|((k, x), (kk, y))| k.as_str() == kk && same(x, y))
        }
        _ => false,
    }
}

fn check(text: &[u8]) {
    let lim = data::Limits {
        max_depth: 8,
        max_bytes: text.len(),
        max_nodes: text.len() + 1,
    };
    let shown = String::from_utf8_lossy(text);
    match (parse(text, 8), data::from_json(text, &lim)) {
        (Ok(a), Ok(b)) => assert!(same(&a, &b), "{shown:?}: {a:?} and {b:?}"),
        (Err(_), Err(_)) => {}
        (a, b) => panic!("{shown:?}: {a:?} and {b:?}"),
    }
}

#[test]
fn the_two_readers_agree() {
    let corpus: &[&str] = &[
        r#"{ "name": "alice", "uid": 1000, "home": "homes/alice", "env": {"E": "k"},
             "programs": {"ls": {"root": true, "mounts": [{"volume": "s", "rights": "rw"}]}},
             "quota": {"memory_mib": 32}, "autologin": false }"#,
        r#"[null, true, false, 0, -0, 1.0, 10e-1, 1e3, 1.5, -12.5e2, 9223372036854775807, 9223372036854775808, -9223372036854775808]"#,
        r#"[1e37, 1e38, 1e39, 1e-38, 1e-39, 0.0000000000000000000000000000000000000001, 100000000000000000000000000000000000000000]"#,
        r#"[12345678901234567890123456789012345678, 123456789012345678901234567890123456789, 0e999999999, 1e999999999999]"#,
        r#"["a\n\t\"\\\/\b\f\r", "\u0041\u00e9\ud83d\ude00", "\ud800", "\udc00x", "é😀"]"#,
        r#"[[[[[[[[1]]]]]]]]"#,
        r#"[[[[[[[[[1]]]]]]]]]"#,
        r#"{"a":1,"a":2}"#,
        r#"{"a":{"a":1},"b":[]}"#,
        " { } ",
        "[1,]",
        "{,}",
        "01",
        "1.",
        ".5",
        "+1",
        "- 1",
        "nul",
        "\"a\u{1}b\"",
    ];
    for text in corpus {
        let b = text.as_bytes();
        check(b);
        for i in 0..b.len() {
            check(&b[..i]);
            let mut t = b.to_vec();
            t.remove(i);
            check(&t);
            for &c in b"\"\\{}[],:.-+eE019u \n\x00\xff\xc3tfn" {
                let mut t = b.to_vec();
                t[i] = c;
                check(&t);
                let mut t = b.to_vec();
                t.insert(i, c);
                check(&t);
            }
        }
    }
}
