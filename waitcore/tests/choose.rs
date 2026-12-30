//! SGN4: which thread a process signal goes to (`waitcore::choose`), against a walk of every thread.

use waitcore::choose::Choose;

const SIGS: u64 = 64;

#[derive(Clone, Copy)]
struct T {
    open: u64,
    listed: u64,
    live: bool,
}

fn rng(s: &mut u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s
}

#[test]
fn the_choice_has_the_signal_unblocked_and_is_found_when_one_exists() {
    let mut s = 0x1234_5678_9abc_def1u64;
    for _ in 0..200 {
        let mut c = Choose::new();
        let mut ts = [T {
            open: 0,
            listed: 0,
            live: false,
        }; 8];
        for _ in 0..400 {
            let i = (rng(&mut s) % 8) as usize;
            match rng(&mut s) % 4 {
                0 if !ts[i].live => {
                    c.register(i + 1).unwrap();
                    ts[i] = T {
                        open: rng(&mut s),
                        listed: 0,
                        live: true,
                    };
                    let add = ts[i].open;
                    c.list(i + 1, add);
                    ts[i].listed = add;
                }
                1 if ts[i].live => {
                    c.unregister(i + 1, ts[i].listed);
                    ts[i].live = false;
                }
                // a mask change: only what is newly open is listed
                2 if ts[i].live => {
                    ts[i].open = rng(&mut s);
                    let add = ts[i].open & !ts[i].listed;
                    c.list(i + 1, add);
                    ts[i].listed |= add;
                }
                _ => {
                    let sig = (rng(&mut s) % SIGS) as u32 + 1;
                    let bit = 1u64 << (sig - 1);
                    let got = c.pick(sig, |t| {
                        let t = &mut ts[t - 1];
                        assert!(t.live, "a thread that has gone is named");
                        let open = t.open & bit != 0;
                        if !open {
                            t.listed &= !bit;
                        }
                        open
                    });
                    let any = ts.iter().any(|t| t.live && t.open & bit != 0);
                    assert_eq!(got.is_some(), any, "signal {sig}");
                    if let Some(t) = got {
                        assert!(ts[t - 1].open & bit != 0);
                    }
                }
            }
        }
    }
}
