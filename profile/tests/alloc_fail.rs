//! FA9: a profile's parse and derived values under the N-th-allocation-failure sweep: `NoMemory`, or the whole answer.
use failalloc::sweep_eq;
use profile::*;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

const TEXT: &str = r#"{ "name": "alice", "uid": 1000, "gid": 100, "home": "homes/alice", "env": { "EDITOR": "ki\u006co" },
  "programs": { "ls": { "root": true, "mounts": [ { "path": "/mnt/store", "volume": "store", "rights": "rw" } ] },
                "cat": { "mounts": [ { "volume": "store" } ] } },
  "quota": { "memory_mib": 32, "processes": 8 }, "autologin": true }"#;

#[test]
fn a_parse_is_all_or_nothing() {
    let want = Profile::parse(TEXT).unwrap();
    let s = sweep_eq(
        || (),
        |_| match Profile::parse(TEXT) {
            Ok(p) => {
                assert_eq!(p, want);
                Ok(())
            }
            Err(e) => {
                assert_eq!(e, ProfileError::NoMemory);
                Err(())
            }
        },
        |_| (),
    );
    assert!(s.refusals > 10, "{s:?}");
}

#[test]
fn an_unknown_key_refused_for_memory_is_no_memory() {
    let s = sweep_eq(
        || (),
        |_| match Profile::parse(r#"{"nmae":"a"}"#) {
            Ok(_) => panic!("accepted"),
            Err(ProfileError::NoMemory) => Err(()),
            Err(e) => {
                assert!(matches!(e, ProfileError::UnknownKey(_)), "{e:?}");
                Ok(())
            }
        },
        |_| (),
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn the_environment_and_passwd_line_are_all_or_nothing() {
    let p = Profile::parse(TEXT).unwrap();
    let env = p.session_env().unwrap();
    let line = p.passwd_line().unwrap();
    let s = sweep_eq(
        || (),
        |_| {
            p.session_env().map(|e| assert_eq!(e, env))?;
            p.passwd_line().map(|l| assert_eq!(l, line))
        },
        |_| (),
    );
    assert!(s.refusals > 0, "{s:?}");
}
