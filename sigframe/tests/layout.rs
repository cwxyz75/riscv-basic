//! The frame against Linux's own headers (`linux_riscv64.tsv`), and random register states through a write and a read.

use sigframe::*;
use std::collections::HashMap;

fn linux() -> HashMap<&'static str, usize> {
    include_str!("linux_riscv64.tsv")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(|l| {
            let (n, v) = l.split_once('\t').unwrap();
            (n, v.parse().unwrap())
        })
        .collect()
}

#[test]
fn offsets_equal_linux() {
    let l = linux();
    let ours = [
        ("siginfo_size", SIGINFO_SIZE),
        ("ucontext_size", UC_SIZE),
        ("uc_flags", UC_FLAGS),
        ("uc_link", UC_LINK),
        ("uc_stack", UC_STACK),
        ("uc_sigmask", UC_SIGMASK),
        ("uc_mcontext", UC_MCONTEXT),
        ("sc_regs", UC_REGS),
        ("sc_fpregs", UC_FPREGS),
        ("fp_d_fcsr", FP_FCSR),
        ("ext_reserved", UC_EXT_RESERVED),
        ("ext_hdr", UC_EXT_HDR),
        ("ctx_hdr_size", HDR_SIZE),
        ("v_state_size", V_STATE_SIZE),
        ("v_magic", V_MAGIC as usize),
        ("end_magic", END_MAGIC as usize),
    ];
    for (name, v) in ours {
        assert_eq!(l[name], v, "{name}");
    }
    assert_eq!(FIXED_SIZE, l["siginfo_size"] + l["ucontext_size"]);
}

/// The bytes a `write` leaves are where Linux's structures have them.
#[test]
fn every_field_is_where_linux_reads_it() {
    let l = linux();
    let vlenb = 16;
    let mut general = [0u64; 32];
    for (i, x) in general.iter_mut().enumerate() {
        *x = 0x100 + i as u64 + 1;
    }
    general[31] = 0xbc; // pc
    let mut float = [0u64; 33];
    float[0] = 7;
    float[31] = 9;
    float[32] = 0x5f;
    let mut vector = vec![0u8; vector_state_len(vlenb)];
    for (i, w) in [11u64, 12, 13, 14].iter().enumerate() {
        vector[8 * i..8 * i + 8].copy_from_slice(&w.to_le_bytes());
    }
    vector[32] = 0xaa;
    let mut f = vec![0u8; frame_size(vlenb)];
    let info = Info {
        signo: 11,
        errno: 0,
        code: 2,
        value: 0xdead_0000,
        sigval: 0,
    };
    let context = Context {
        stack_sp: 0x4000,
        stack_flags: 2,
        stack_size: 0x2000,
        sigmask: 0x1234,
        ..Context::default()
    };
    let base = 0x7000_0000;
    assert!(write(
        &mut f,
        base,
        &info,
        &context,
        &general,
        &float,
        &vector,
        vlenb,
        &Trailer::default()
    ));
    let at = |o: usize| u64::from_le_bytes(f[o..o + 8].try_into().unwrap());
    let at32 = |o: usize| u32::from_le_bytes(f[o..o + 4].try_into().unwrap());
    assert_eq!(at32(l["siginfo_signo"]), 11);
    assert_eq!(at32(l["siginfo_code"]), 2);
    assert_eq!(at(l["siginfo_addr"]), 0xdead_0000);
    let uc = l["siginfo_size"];
    assert_eq!(at(uc + l["uc_stack"] + l["ss_sp"]), 0x4000);
    assert_eq!(at32(uc + l["uc_stack"] + l["ss_flags"]), 2);
    assert_eq!(at(uc + l["uc_stack"] + l["ss_size"]), 0x2000);
    assert_eq!(at(uc + l["uc_sigmask"]), 0x1234);
    let regs = uc + l["sc_regs"];
    assert_eq!(at(regs + l["reg_pc"]), 0xbc);
    // (x1 is ra, x2 sp, x4 tp, x10 a0, x31 t6)
    assert_eq!(at(regs + l["reg_ra"]), 0x101);
    assert_eq!(at(regs + l["reg_sp"]), 0x102);
    assert_eq!(at(regs + l["reg_tp"]), 0x104);
    assert_eq!(at(regs + l["reg_a0"]), 0x10a);
    assert_eq!(at(regs + l["reg_t6"]), 0x11f);
    let fp = uc + l["sc_fpregs"];
    assert_eq!((at(fp), at(fp + 8 * 31)), (7, 9));
    assert_eq!(at32(fp + l["fp_d_fcsr"]), 0x5f);
    let hdr = uc + l["ext_hdr"];
    assert_eq!(at32(hdr), l["v_magic"] as u32);
    assert_eq!(at32(hdr + 4) as usize, 8 + 48 + 32 * vlenb);
    let v = hdr + l["ctx_hdr_size"];
    assert_eq!(at(v + l["v_vtype"]), 11);
    assert_eq!(at(v + l["v_vl"]), 12);
    assert_eq!(at(v + l["v_vstart"]), 13);
    assert_eq!(at(v + l["v_vcsr"]), 14);
    assert_eq!(at(v + l["v_vlenb"]), 16);
    let datap = at(v + l["v_datap"]);
    assert_eq!(datap, base + (v + l["v_state_size"]) as u64);
    assert_eq!(datap % 16, 0);
    assert_eq!(f[(datap - base) as usize], 0xaa);
    let end = v + l["v_state_size"] + 32 * vlenb;
    assert_eq!((at32(end), at32(end + 4)), (0, 0));
}

fn next(s: &mut u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s
}

#[test]
fn random_states_survive_a_write_and_a_read() {
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    for round in 0..2000 {
        let vlenb = [0, 16, 32, 128][round % 4];
        let general: General = core::array::from_fn(|_| next(&mut s));
        let mut float: Float = core::array::from_fn(|_| next(&mut s));
        float[32] &= 0xff;
        let mut vector = vec![
            0u8;
            if vlenb == 0 {
                0
            } else {
                vector_state_len(vlenb)
            }
        ];
        for b in &mut vector {
            *b = next(&mut s) as u8;
        }
        let context = Context {
            flags: next(&mut s),
            link: next(&mut s),
            stack_sp: next(&mut s),
            stack_flags: next(&mut s) as i32,
            stack_size: next(&mut s),
            sigmask: next(&mut s),
        };
        let trailer = Trailer {
            depth: next(&mut s) as u32,
            ran: next(&mut s) as u32,
            effect: next(&mut s) as u32,
            call: next(&mut s),
            base: next(&mut s) as u32,
            arriving: next(&mut s),
            pc: next(&mut s),
            library: next(&mut s),
        };
        let mut f = vec![0xffu8; frame_size(vlenb) + 3];
        assert!(write(
            &mut f,
            next(&mut s) >> 16,
            &Info::default(),
            &context,
            &general,
            &float,
            &vector,
            vlenb,
            &trailer
        ));
        let (mut g, mut fl, mut v) = ([0; 32], [0; 33], vec![0u8; vector.len()]);
        let got = read(&f, &mut g, &mut fl, &mut v, vlenb);
        assert_eq!(got, Some((context, trailer)));
        assert_eq!((g, fl, v), (general, float, vector));
    }
}

#[test]
fn a_broken_record_is_refused_and_short_buffers_are() {
    let mut f = vec![0u8; frame_size(16)];
    let v = vec![0u8; vector_state_len(16)];
    let (g, fl) = ([0; 32], [0; 33]);
    let d = (Info::default(), Context::default(), Trailer::default());
    assert!(write(&mut f, 0, &d.0, &d.1, &g, &fl, &v, 16, &d.2));
    let read_it = |f: &[u8]| {
        let (mut g, mut fl, mut v) = ([0; 32], [0; 33], vec![0u8; vector_state_len(16)]);
        read(f, &mut g, &mut fl, &mut v, 16).is_some()
    };
    assert!(read_it(&f));
    for at in [UC + UC_EXT_RESERVED, UC + UC_EXT_HDR, UC + UC_EXT_HDR + 4] {
        let mut bad = f.clone();
        bad[at] ^= 1;
        assert!(!read_it(&bad), "{at}");
    }
    assert!(!read_it(&f[..f.len() - 1]));
    assert!(!write(&mut f[1..], 0, &d.0, &d.1, &g, &fl, &v, 16, &d.2));
}

#[test]
fn relocate_moves_the_context_and_the_trailers_pc_alone() {
    let vlenb = 16;
    let mut general: General = core::array::from_fn(|i| 0x100 + i as u64);
    general[31] = 0x5000; // the pc
    general[4] = 0x5008;
    general[5] = 0x6000; // (the first address past the range)
    let trailer = Trailer {
        pc: 0x5000,
        call: 0x5010,
        arriving: 0x5018,
        library: 0x5000,
        ..Trailer::default()
    };
    let mut frame = vec![0u8; frame_size(vlenb)];
    let vector = vec![0u8; vector_state_len(vlenb)];
    assert!(write(
        &mut frame,
        0x8000,
        &Info::default(),
        &Context::default(),
        &general,
        &[0; 33],
        &vector,
        vlenb,
        &trailer
    ));
    let made = frame.clone();
    relocate(&mut frame, vlenb, 0x5000, 0x1000);
    assert_eq!(frame, made); // (made where the library is)
    relocate(&mut frame, vlenb, 0x15000, 0x1000);
    let (mut g, mut f, mut v) = ([0; 32], [0; 33], vector.clone());
    let (_, after) = read(&frame, &mut g, &mut f, &mut v, vlenb).unwrap();
    general[31] = 0x15000;
    general[4] = 0x15008;
    assert_eq!(g, general);
    assert_eq!((after.pc, after.library), (0x15000, 0x15000));
    // (what the trailer says of the stack is not an address in the library, whatever it looks like)
    assert_eq!((after.call, after.arriving), (0x5010, 0x5018));
    // (a handler that pushed over the frame's top moves nothing by what it left where the library's address is)
    let mut pushed = made.clone();
    let top = pushed.len();
    pushed[top - 64..].fill(0x5a);
    let mut magic_kept = pushed.clone();
    magic_kept[top - 64..top - 56].copy_from_slice(&made[top - 64..top - 56]);
    let was = magic_kept.clone();
    relocate(&mut magic_kept, vlenb, 0x15000, 0x1000);
    assert_eq!(magic_kept, was);
    // (and a frame with no trailer is left alone)
    let mut broken = vec![0u8; frame_size(vlenb)];
    relocate(&mut broken, vlenb, 0x15000, 0x1000);
    assert!(broken.iter().all(|&b| b == 0));
}
