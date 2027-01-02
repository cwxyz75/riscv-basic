//! `oshello [arg...]`: a program written on the `os` crate alone (DL6), which the suite runs (`a_program_built_on_os_alone_runs`). It prints its
//! arguments, writes a file and reads it back, sends a line through a socket pair, and starts itself as a child with an environment of its own, which is
//! given one open file and not another.
#![no_std]
#![no_main]

use core::fmt::Write;
use os::{Args, Child, Error, File, Result, Socket};

os::entry!(run);

fn run(args: Args) -> i32 {
    let run = match args.get(1) {
        Some(b"child") => child(),
        Some(b"swapped") => swapped(args),
        _ => parent(args),
    };
    match run {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(os::stderr(), "oshello: {e}");
            1
        }
    }
}

fn parent(args: Args) -> Result<i32> {
    let mut out = os::stdout();
    let line = |out: &mut os::Stream<'_>, bytes: &[u8]| {
        out.write_all(bytes).and_then(|()| out.write_all(b"\n"))
    };
    out.write_all(b"args:")?;
    for a in args.iter().skip(1) {
        out.write_all(b" ")?;
        out.write_all(a)?;
    }
    out.write_all(b"\n")?;

    // (a relative path: the working directory the starter gave)
    let name = b"oshello.tmp";
    File::create(name)?.stream().write_all(b"kept in a file")?;
    let file = File::open(name)?;
    let mut back = Default::default();
    file.stream().read_to_end(&mut back)?;
    file.seek(8)?;
    let mut tail = [0u8; 8];
    let n = file.stream().read(&mut tail)?;
    drop(file);
    line(&mut out, &back)?;
    line(&mut out, &tail[..n])?;
    os::remove_file(name)?;
    match File::open(name) {
        Err(e) => writeln!(out, "removed: {e}").map_err(|_| Error(5))?,
        Ok(_) => return Ok(2),
    }

    let (a, b) = Socket::pair()?;
    a.stream().write_all(b"through a socket pair")?;
    drop(a);
    let mut got = Default::default();
    b.stream().read_to_end(&mut got)?;
    drop(b);
    line(&mut out, &got)?;

    // (a line on the debug output, for a program that has the resource: refused without it, which is no failure)
    let _ = os::debug_print("oshello: on the debug output\n");

    // (two open files, at descriptors 3 and 4: the child is given the second, as its 5, and must not have the first)
    let _kept = File::create(b"oshello.kept")?;
    let gift = File::create(b"oshello.gift")?;
    let me = args.get(0).unwrap_or(b"oshello");
    let give = [(gift.stream(), 5)];
    let status = Child::spawn(me, &[me, b"child"], Some(&[b"GREETING=hello"]), &give)?.wait()?;
    writeln!(out, "child exited {}", status.code().unwrap_or(-1)).map_err(|_| Error(5))?;
    let mut back = Default::default();
    File::open(b"oshello.gift")?
        .stream()
        .read_to_end(&mut back)?;
    line(&mut out, &back)?;
    // (two files that trade numbers: each must arrive at the other's)
    let one = File::create(b"oshello.kept")?;
    let two = File::create(b"oshello.gift")?;
    let (a, b) = (one.stream().number(), two.stream().number());
    let give = [(one.stream(), b), (two.stream(), a)];
    let mut at = [0u8; 2];
    at[0] = b'0' + a as u8;
    at[1] = b'0' + b as u8;
    Child::spawn(me, &[me, b"swapped", &at], None, &give)?.wait()?;
    for name in [&b"oshello.kept"[..], b"oshello.gift"] {
        let mut back = Default::default();
        File::open(name)?.stream().read_to_end(&mut back)?;
        line(&mut out, &back)?;
    }
    os::remove_file(b"oshello.kept")?;
    os::remove_file(b"oshello.gift")?;
    Ok(0)
}

/// Write at each of the two numbers it was given the file that was there in the parent: the parent's first file is now at the second number.
fn swapped(args: Args) -> Result<i32> {
    let at = args.get(2).unwrap_or_default();
    let (Some(&a), Some(&b)) = (at.first(), at.get(1)) else {
        return Ok(2);
    };
    os::inherited(i32::from(b - b'0')).write_all(b"the first file")?;
    os::inherited(i32::from(a - b'0')).write_all(b"the second file")?;
    Ok(0)
}

fn child() -> Result<i32> {
    let out = os::stdout();
    out.write_all(b"child: GREETING=")?;
    out.write_all(&os::var(b"GREETING")?.unwrap_or_default())?;
    out.write_all(b"\n")?;
    os::inherited(5).write_all(b"from the child")?;
    if let Err(e) = os::inherited(3).write_all(b"x") {
        writeln!(os::stdout(), "child: 3 is not open: {e}").map_err(|_| Error(5))?;
    }
    Ok(7)
}
