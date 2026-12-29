//! `auth::romix`, `authd`'s own scrypt (FA8, OD: auth's own ROMix): the test vectors of RFC 7914 section 12, and a differential test against the `scrypt`
//! crate (a dev-dependency only, an independent implementation) over random passwords, salts and small parameters.

use auth::romix::{scrypt, work_bytes};

/// `scrypt` into a fresh working buffer of exactly the size the function asks for, left full of a pattern so that a step that reads what it has not
/// written shows.
fn run(pw: &[u8], salt: &[u8], log_n: u8, r: u32, p: u32, out: &mut [u8]) {
    let mut work = vec![0xa5u8; work_bytes(log_n, r, p).unwrap()];
    scrypt(pw, salt, log_n, r, p, &mut work, out).unwrap();
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn vector(pw: &[u8], salt: &[u8], log_n: u8, r: u32, p: u32, want: &str) {
    let mut out = [0u8; 64];
    run(pw, salt, log_n, r, p, &mut out);
    assert_eq!(hex(&out), want);
}

#[test]
fn rfc7914_empty() {
    vector(
        b"",
        b"",
        4,
        1,
        1,
        "77d6576238657b203b19ca42c18a0497f16b4844e3074ae8dfdffa3fede21442\
         fcd0069ded0948f8326a753a0fc81f17e8d3e0fb2e0d3628cf35e20c38d18906",
    );
}

#[test]
fn rfc7914_nacl() {
    vector(
        b"password",
        b"NaCl",
        10,
        8,
        16,
        "fdbabe1c9d3472007856e7190d01e9fe7c6ad7cbc8237830e77376634b373162\
         2eaf30d92e22a3886ff109279d9830dac727afb94a83ee6d8360cbdfa2cc0640",
    );
}

#[test]
fn rfc7914_sodium_chloride() {
    vector(
        b"pleaseletmein",
        b"SodiumChloride",
        14,
        8,
        1,
        "7023bdcb3afd7348461c06cd81fd38ebfda8fbba904f8e3ea9b543f6545da1f2\
         d5432955613f0fcf62d49705242a9af9e61e85dc0d651e40dfcf017b45575887",
    );
}

/// The fourth vector needs a gibibyte: run by hand (`cargo test --release -p auth --test romix -- --ignored`).
#[test]
#[ignore = "1 GiB of working memory"]
fn rfc7914_one_gibibyte() {
    vector(
        b"pleaseletmein",
        b"SodiumChloride",
        20,
        8,
        1,
        "2101cb9b6a511aaeaddbbe09cf70f881ec568d574a2ffd4dabe5ee9820adaa47\
         8e56fd8f4ba5d09ffa1c6d927c40f4c337304049e8a952fbcbf45c6fa77a41a4",
    );
}

#[test]
fn agrees_with_the_scrypt_crate() {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut rand = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for i in 0..300 {
        let pw: Vec<u8> = (0..rand() % 100).map(|_| rand() as u8).collect();
        let salt: Vec<u8> = (0..rand() % 40).map(|_| rand() as u8).collect();
        let log_n = 1 + (rand() % 6) as u8;
        let r = 1 + (rand() % 9) as u32;
        let p = 1 + (rand() % 3) as u32;
        let len = 10 + (rand() % 55) as usize;
        let mut got = vec![0u8; len];
        run(&pw, &salt, log_n, r, p, &mut got);
        let params = ::scrypt::Params::new(log_n, r, p, len).unwrap();
        let mut want = vec![0u8; len];
        ::scrypt::scrypt(&pw, &salt, &params, &mut want).unwrap();
        assert_eq!(got, want, "case {i}: log_n {log_n} r {r} p {p} len {len}");
    }
}

#[test]
fn a_working_buffer_that_is_too_small_is_refused_and_a_used_one_is_wiped() {
    // (Integerify reads 32 bits: more blocks than that would be a wrong hash, so there is no size for it)
    assert!(work_bytes(32, 8, 1).is_some());
    assert_eq!(work_bytes(33, 8, 1), None);
    let need = work_bytes(4, 8, 1).unwrap();
    assert_eq!(need, 128 * 8 * 16 + 256 * 8);
    let mut out = [0u8; 32];
    let mut work = vec![0u8; need - 1];
    assert!(scrypt(b"pw", b"salt", 4, 8, 1, &mut work, &mut out).is_err());
    // the buffer outlives the request (`authd` keeps one): nothing derived from a password stays in it
    let mut work = vec![0u8; need + 64];
    scrypt(b"pw", b"salt", 4, 8, 1, &mut work, &mut out).unwrap();
    assert!(work.iter().all(|&b| b == 0));
}
