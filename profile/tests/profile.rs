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
fn no_input_panics() {
    let mut seed = 99u64;
    let alphabet: Vec<char> = "{}[]\":,0123456789 truefalsnamidhoeqp/_-.\n"
        .chars()
        .collect();
    for _ in 0..20000 {
        let mut s = String::new();
        for _ in 0..40 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            s.push(alphabet[(seed % alphabet.len() as u64) as usize]);
        }
        let _ = Profile::parse(&s);
    }
}

#[test]
fn spawn_defaults_to_granted_and_can_be_turned_off() {
    let p = |extra: &str| {
        Profile::parse(&format!(
            r#"{{"name":"a","uid":1,"home":"homes/a"{extra}}}"#
        ))
    };
    assert!(
        p("").unwrap().spawn,
        "the grant is on unless the profile says otherwise"
    );
    // the escape key (OD436): Ctrl-] unless the profile names another control key, or none
    assert_eq!(p("").unwrap().escape_key, Some(0x1d));
    assert_eq!(p(r#","escape_key":"^]""#).unwrap().escape_key, Some(0x1d));
    assert_eq!(p(r#","escape_key":"^^""#).unwrap().escape_key, Some(0x1e));
    assert_eq!(p(r#","escape_key":"^x""#).unwrap().escape_key, Some(0x18));
    assert_eq!(p(r#","escape_key":"none""#).unwrap().escape_key, None);
    for bad in [
        r#""x""#, r#""^""#, r#""^1""#, r#""^@""#, r#""^H""#, r#""^I""#, r#""^J""#, r#""^M""#,
        r#""^[""#, r#""^AB""#, r#""""#, "29", "false",
    ] {
        assert!(p(&format!(r#","escape_key":{bad}"#)).is_err(), "{bad}");
    }
    assert!(p(r#","spawn":true"#).unwrap().spawn);
    assert!(!p(r#","spawn":false"#).unwrap().spawn);
    assert!(p(r#","spawn":"no""#).is_err(), "a string is not a boolean");
    assert!(p(r#","spawn":0"#).is_err(), "nor is a number");
}

/// OD247, OD406: a program has no process limit of its own unless the profile gives one (1 to 65535, the launcher's wire field); 0 is refused.
#[test]
fn a_programs_processes_have_no_default_and_can_be_set() {
    let p = |progs: &str| {
        Profile::parse(&format!(
            r#"{{"name":"a","uid":1,"home":"homes/a","programs":{progs}}}"#
        ))
    };
    let g =
        p(r#"{"ls":{"root":true},"sandboxed":{"processes":1},"some":{"processes":16}}"#).unwrap();
    assert_eq!(g.grant("ls").unwrap().processes, None, "no count: none");
    assert_eq!(g.grant("sandboxed").unwrap().processes, Some(1));
    assert_eq!(g.grant("some").unwrap().processes, Some(16));
    assert_eq!(g.grant("absent"), None);
    for (n, want) in [(300, 300), (256, 256), (65535, 65535)] {
        assert_eq!(
            p(&format!(r#"{{"top":{{"processes":{n}}}}}"#))
                .unwrap()
                .grant("top")
                .unwrap()
                .processes,
            Some(want),
            "{n} parses"
        );
    }
    for bad in ["0", "65536", "100000", "-1", "1.5", "\"8\"", "true"] {
        let e = p(&format!(r#"{{"x":{{"processes":{bad}}}}}"#)).unwrap_err();
        assert!(e.to_string().contains("`processes`"), "{bad}: {e}");
    }
}

/// OD247, OD118: what a program a program starts may run is the lower of its own allowance and the asker's; none given is none.
#[test]
fn a_childs_allowance_is_the_lower_of_its_own_and_the_askers() {
    use proto::launch::allowance;
    assert_eq!(allowance(None, None), None, "nothing says otherwise: none");
    assert_eq!(allowance(Some(8), None), Some(8), "its own entry sets it");
    assert_eq!(
        allowance(None, Some(8)),
        Some(8),
        "a child of a limited asker is as limited"
    );
    assert_eq!(allowance(Some(4), Some(8)), Some(4));
    assert_eq!(
        allowance(Some(100), Some(8)),
        Some(8),
        "naming a freer entry gains nothing"
    );
    assert_eq!(allowance(Some(1), Some(u16::MAX)), Some(1));
}

fn quota(m: Option<u64>, p: Option<u64>) -> Quota {
    Quota {
        memory_mib: m,
        processes: p,
    }
}

/// The `apps` job's limits, one row of QDEF1's table at a time (`u64::MAX` is none).
#[test]
fn apps_limits_follow_the_quota() {
    const N: u64 = u64::MAX;
    assert_eq!(apps_limits(None), [N, N, N, N, N, N, 0, N]);
    assert_eq!(
        apps_limits(Some(&quota(None, None))),
        [N, N, N, N, N, N, 0, N]
    );
    assert_eq!(
        apps_limits(Some(&quota(Some(32), None))),
        [N, N, 8192, N, N, 4 << 20, 4 << 20, N]
    );
    assert_eq!(
        apps_limits(Some(&quota(None, Some(16)))),
        [16, N, N, N, N, N, 16 << 20, N]
    );
    assert_eq!(
        apps_limits(Some(&quota(Some(32), Some(16)))),
        [16, N, 8192, N, N, 4 << 20, 16 << 20, N]
    );
    assert_eq!(
        apps_limits(Some(&quota(Some(1024), Some(16)))),
        [16, N, 262144, N, N, 128 << 20, 128 << 20, N],
        "the kernel bytes are the larger of the two"
    );
    // a huge quota is a finite limit, never none
    let l = apps_limits(Some(&quota(Some(u64::MAX >> 20), Some(i64::MAX as u64))));
    assert!(l
        .iter()
        .enumerate()
        .all(|(i, &w)| matches!(i, 1 | 3 | 4 | 7) == (w == N)));
}

/// What each program may make a file server hold, from the quota (QDEF2 reads it).
#[test]
fn program_account_follows_the_memory_quota() {
    let none = svc::Limits::NONE;
    assert_eq!(program_account(None), none);
    assert_eq!(program_account(Some(&quota(None, Some(8)))), none);
    // the shell's rule gives a program exactly this (shell-core: one rule for every program), and a starter's account only lowers it
    assert_eq!(
        shell_core::program_limits(program_account(None), None),
        none
    );
    let q = program_account(Some(&quota(Some(4), None)));
    assert_eq!(shell_core::program_limits(q, None), q);
    // 4 MiB: 512 KiB held and 4 MiB of file bytes, both under the session's programs' pool
    assert_eq!((q.held_bytes, q.file_bytes), (512 * 1024, 4 << 20));
    // a quota above the pool asks for no more than the pool: the account the programs are made under refuses a looser one
    let want = svc::Limits {
        held_bytes: PROGRAMS_POOL.held_bytes,
        file_bytes: PROGRAMS_POOL.file_bytes,
        ..none
    };
    assert_eq!(program_account(Some(&quota(Some(32), None))), want);
    assert_eq!(program_account(Some(&quota(Some(32), Some(8)))), want);
    assert_eq!(program_account(Some(&quota(Some(1 << 20), None))), want);
    for m in [1, 4, 8, 32, 1 << 20] {
        let a = program_account(Some(&quota(Some(m), None)));
        assert!(
            a.held_bytes <= PROGRAMS_POOL.held_bytes && a.file_bytes <= PROGRAMS_POOL.file_bytes
        );
    }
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
