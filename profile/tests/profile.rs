use profile::*;

fn pairs(v: &[(falloc::FString, falloc::FString)]) -> Vec<(&str, &str)> {
    v.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect()
}

fn mounts(v: &[Mount]) -> Vec<(&str, &str, Rights)> {
    v.iter()
        .map(|m| (m.path.as_str(), m.volume.as_str(), m.rights.clone()))
        .collect()
}

const ALICE: &str = r#"{ "name": "alice", "uid": 1000, "gid": 100, "home": "homes/alice", "shell": "sh",
  "env": { "EDITOR": "kilo" },
  "programs": { "ls": { "root": true, "mounts": [ { "path": "/mnt/store", "volume": "store", "rights": "rw" } ] },
                "cat": { "mounts": [ { "volume": "store" } ] } },
  "quota": { "memory_mib": 32, "processes": 8 }, "autologin": true }"#;

#[test]
fn a_full_profile_parses() {
    let p = Profile::parse(ALICE).unwrap();
    assert_eq!(
        (
            p.name.as_str(),
            p.uid,
            p.gid,
            p.home.as_str(),
            p.shell.as_str()
        ),
        ("alice", 1000, 100, "homes/alice", "sh")
    );
    assert_eq!(pairs(&p.env), [("EDITOR", "kilo")]);
    assert_eq!(
        p.quota,
        Some(Quota {
            memory_mib: Some(32),
            processes: Some(8)
        })
    );
    assert!(p.autologin);
    let ls = p.grant("ls").unwrap();
    assert!(ls.root);
    assert_eq!(
        mounts(&ls.mounts),
        [("/mnt/store", "store", Rights::ReadWrite)]
    );
    // defaults: the path is /mnt/<volume>, rights are read-only, no root
    let cat = p.grant("cat").unwrap();
    assert!(!cat.root);
    assert_eq!(mounts(&cat.mounts), [("/mnt/store", "store", Rights::Read)]);
    assert!(p.grant("echo").is_none());
}

#[test]
fn defaults_and_the_identity_the_libc_synthesizes() {
    let p = Profile::parse(r#"{ "name": "bob", "uid": 1001, "home": "homes/bob" }"#).unwrap();
    assert_eq!(
        (p.gid, p.shell.as_str(), p.autologin, p.quota.clone()),
        (1001, "sh", false, None)
    );
    assert_eq!(
        pairs(&p.session_env().unwrap()),
        [
            ("USER", "bob"),
            ("HOME", "/home"),
            ("UID", "1001"),
            ("GID", "1001")
        ]
    );
    assert_eq!(
        p.passwd_line().unwrap().as_str(),
        "bob:x:1001:1001:bob:/home:/bin/sh\n"
    );
}

#[test]
fn bad_profiles_are_refused_with_a_reason() {
    let cases: &[(&str, &str)] = &[
        ("{", "not valid JSON"),
        ("[]", "not an object"),
        (r#"{"uid":1,"home":"h"}"#, "lacks `name`"),
        (r#"{"name":"a","home":"h"}"#, "lacks `uid`"),
        (r#"{"name":"a","uid":1}"#, "lacks `home`"),
        (r#"{"name":"Alice","uid":1,"home":"h"}"#, "`name`"),
        (r#"{"name":"a b","uid":1,"home":"h"}"#, "`name`"),
        (r#"{"name":"a","uid":-1,"home":"h"}"#, "`uid`"),
        (r#"{"name":"a","uid":1.5,"home":"h"}"#, "`uid`"),
        (r#"{"name":"a","uid":99999999999,"home":"h"}"#, "`uid`"),
        (r#"{"name":"a","uid":1,"home":"/abs"}"#, "`home`"),
        (r#"{"name":"a","uid":1,"home":"a/../b"}"#, "`home`"),
        (r#"{"name":"a","uid":1,"home":"a//b"}"#, "`home`"),
        (
            r#"{"name":"a","uid":1,"home":"h","shel":"sh"}"#,
            "unknown profile key `shel`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","shell":"../sh"}"#,
            "`shell`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","env":{"lower":"x"}}"#,
            "`env`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","env":{"HOME":"x"}}"#,
            "`env`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","programs":{"ls":{"mounts":[{"volume":"v","path":"/"}]}}}"#,
            "`path`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","programs":{"ls":{"mounts":[{"volume":"v","path":"/tmp"}]}}}"#,
            "`path`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","programs":{"ls":{"mounts":[{"volume":"v","path":"/proc/x"}]}}}"#,
            "`path`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","programs":{"ls":{"mounts":[{"volume":"v","path":"rel"}]}}}"#,
            "`path`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","programs":{"ls":{"mounts":[{"volume":"v","rights":"x"}]}}}"#,
            "`rights`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","programs":{"ls":{"mounts":[{"path":"/m"}]}}}"#,
            "lacks `volume`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","programs":{"ls":{"rooot":true}}}"#,
            "unknown profile key `rooot`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","programs":{"ls":{"mounts":[{"volume":"v","extra":1}]}}}"#,
            "unknown profile key `extra`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","quota":{"memory_mib":0}}"#,
            "`memory_mib`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","quota":{"cpu":1}}"#,
            "unknown profile key `cpu`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","autologin":"yes"}"#,
            "`autologin`",
        ),
        (
            r#"{"name":"a","uid":1,"home":"h","name":"b"}"#,
            "not valid JSON",
        ), // a duplicate key
    ];
    for (src, want) in cases {
        let e = Profile::parse(src).expect_err(src);
        assert!(e.to_string().contains(want), "{src}: {e}");
    }
    // a half-given quota leaves the other limit unset: a missing key is no limit (OD406), not a default
    let q = Profile::parse(r#"{"name":"a","uid":1,"home":"h","quota":{"processes":8}}"#)
        .unwrap()
        .quota
        .unwrap();
    assert_eq!((q.processes, q.memory_mib), (Some(8), None));
    let q = Profile::parse(r#"{"name":"a","uid":1,"home":"h","quota":{}}"#)
        .unwrap()
        .quota
        .unwrap();
    assert_eq!((q.processes, q.memory_mib), (None, None));
    // a profile has no size of its own (the text bounds itself)
    let big = format!(
        r#"{{"name":"a","uid":1,"home":"h","env":{{"X":"{}"}}}}"#,
        "x".repeat(1 << 20)
    );
    assert!(Profile::parse(&big).is_ok());
}

/// The three name rules (QDEF1): a user's name is 32 bytes, a program's or shell's a file name, a volume's the mount table's.
#[test]
fn names_follow_their_own_rules() {
    let p = |name: &str, prog: &str| {
        Profile::parse(&format!(
            r#"{{"name":"{name}","uid":1,"home":"h","programs":{{"{prog}":{{}}}}}}"#
        ))
    };
    assert!(p("a", &"p".repeat(40)).is_ok(), "a 40-byte program name");
    assert!(p("a", &"P".repeat(255)).is_ok(), "any file name, 255 bytes");
    assert!(p("a", &"p".repeat(256)).is_err());
    assert!(p("a", "a/b").is_err());
    assert!(p(&"u".repeat(32), "ls").is_ok());
    let e = p(&"u".repeat(33), "ls").unwrap_err();
    assert!(e.to_string().contains("`name`"), "{e}");
    assert!(valid_user_name("alice_1") && !valid_user_name("1alice") && !valid_user_name(""));
}

#[test]
fn exactly_one_autologin_and_distinct_homes() {
    let mk = |name: &str, home: &str, auto: bool| {
        Profile::parse(&format!(
            r#"{{"name":"{name}","uid":1,"home":"{home}","autologin":{auto}}}"#
        ))
        .unwrap()
    };
    let (a, b, c) = (
        mk("a", "homes/a", true),
        mk("b", "homes/b", false),
        mk("c", "homes/c", true),
    );
    assert_eq!(pick_autologin([&b]).unwrap(), None);
    assert_eq!(pick_autologin([&a, &b]).unwrap().unwrap().name, "a");
    assert!(pick_autologin([&a, &c]).is_err());
    assert!(check_homes_distinct([&a, &b]).is_ok());
    assert!(check_homes_distinct([&a, &mk("d", "homes/a", false)]).is_err());
    assert!(
        check_homes_distinct([&mk("e", "homes", false), &a]).is_err(),
        "one home inside another"
    );
    assert!(check_homes_distinct([&b]).is_ok());
}

#[test]
fn a_program_mount_may_name_a_volume_of_251_bytes() {
    // the local volume name's longest (`mounts::MAX_NAME`: a registry name less `vol-`); it was 32
    let long = "v".repeat(251);
    let ok = format!(
        r#"{{"name":"a","uid":1,"home":"h","programs":{{"ls":{{"mounts":[{{"volume":"{long}"}}]}}}}}}"#
    );
    let p = Profile::parse(&ok).unwrap();
    assert_eq!(p.programs[0].1.mounts[0].volume, long.as_str());
    let bad = ok.replace(&long, &"v".repeat(252));
    assert!(Profile::parse(&bad).is_err());
}
