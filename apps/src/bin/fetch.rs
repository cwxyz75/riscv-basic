//! `fetch [--sha256] [-m SECONDS] [--dns ADDR:PORT] URL` (S9-SPEC 10.2): an HTTP/1.0 client for `http://host[:port]/path`.
//! It resolves the host (a dotted quad is used as it is), connects, sends `GET`, reads the head (at most 8 KiB) and the body
//! (exactly `Content-Length` bytes if the head has one, else until a clean end of stream) and prints one structured line:
//! `##FETCH status=200 bytes=N sha256=<64 hex>`. Redirects are reported, not followed.
//!
//! Exit codes: 0 a complete 2xx body; 2 usage; 3 resolve failure; 4 connect failure; 5 a non-2xx status; 6 truncated or
//! reset; 7 timeout; 8 the head was bad; 9 no network name in the view.
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../common.rs"]
mod common;

use alloc::format;
use alloc::vec::Vec;
use http1::{parse_response_head, ResponseError};
use os::LookupError;
use rngcore::sha256::Sha256;

const EAGAIN: i32 = 11;
const EACCES: i32 = 13;
const ENETDOWN: i32 = 100;

fn hex(d: &[u8; 32]) -> Vec<u8> {
    d.iter()
        .flat_map(|b| {
            [
                b"0123456789abcdef"[usize::from(b >> 4)],
                b"0123456789abcdef"[usize::from(b & 15)],
            ]
        })
        .collect()
}

os::entry!(run);

/// What is left until `overall`, in ms.
fn left(overall: u64) -> u64 {
    overall.saturating_sub(os::millis())
}

/// The network is not in the program's view, or is down.
fn no_network(e: os::Error) -> bool {
    matches!(e.0, EACCES | ENETDOWN)
}

fn run(argv: os::Args) -> i32 {
    let (mut want_sha, mut secs, mut dns, mut url) = (false, 30u64, None, None);
    let mut args = common::operands(argv).into_iter();
    while let Some(a) = args.next() {
        match a {
            b"--sha256" => want_sha = true,
            b"-m" => {
                secs = args
                    .next()
                    .and_then(|n| core::str::from_utf8(n).ok())
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(30)
            }
            b"--dns" => dns = args.next(),
            _ => url = Some(a),
        }
    }
    let Some(url) = url else {
        let _ = common::complain(
            argv,
            b"",
            "usage: fetch [--sha256] [-m SECONDS] [--dns ADDR:PORT] http://host[:port]/path",
        );
        return 2;
    };
    let Some(rest) = url.strip_prefix(b"http://") else {
        let _ = common::complain(argv, url, "only http:// URLs are supported");
        return 2;
    };
    let (hostport, path) = match rest.iter().position(|&c| c == b'/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, &b"/"[..]),
    };
    let (host, port) = match hostport.iter().position(|&c| c == b':') {
        Some(i) => (
            &hostport[..i],
            core::str::from_utf8(&hostport[i + 1..])
                .ok()
                .and_then(|n| n.parse::<u16>().ok())
                .unwrap_or(0),
        ),
        None => (hostport, 80),
    };
    if host.is_empty() || port == 0 {
        let _ = common::complain(argv, url, "bad URL");
        return 2;
    }
    let overall = os::millis().saturating_add(secs.saturating_mul(1000));
    // the library's resolver: the server of `--dns`, and a name's lookup bounded as the whole fetch is, at 10 s at most
    let options = format!("timeout:{} attempts:1", secs.clamp(1, 10));
    if os::set_var(b"RES_OPTIONS", options.as_bytes()).is_err()
        || dns.is_some_and(|d| os::set_var(b"RESOLVER", d).is_err())
    {
        let _ = common::out(b"fetch: no memory\n");
        return 3;
    }
    let unreachable = || {
        let _ = common::complain(argv, b"", "cannot reach the network service");
        9
    };
    let addr = match os::lookup(host, port) {
        Ok(a) => a,
        Err(LookupError::System(e)) if no_network(e) => return unreachable(),
        Err(e) => {
            let _ = common::out(
                format!(
                    "fetch: cannot resolve {}: {e:?}\n",
                    core::str::from_utf8(host).unwrap_or("?")
                )
                .as_bytes(),
            );
            return if e == LookupError::TimedOut { 7 } else { 3 };
        }
    };
    let s = match os::Socket::connect_to(addr, Some(left(overall))) {
        Ok(s) => s,
        Err(e) if no_network(e) => return unreachable(),
        Err(e) => {
            let _ = common::out(format!("fetch: cannot connect: {e}\n").as_bytes());
            return if e.0 == EAGAIN { 7 } else { 4 };
        }
    };
    let mut req = Vec::new();
    req.extend_from_slice(b"GET ");
    req.extend_from_slice(path);
    req.extend_from_slice(b" HTTP/1.0\r\nHost: ");
    req.extend_from_slice(hostport);
    req.extend_from_slice(b"\r\nUser-Agent: riscv-os-fetch\r\nAccept: */*\r\n\r\n");
    // (each send has what is left of the whole: a peer that takes it slowly does not stretch `-m`)
    let mut rest = &req[..];
    while !rest.is_empty() {
        match s
            .set_write_timeout(left(overall))
            .and_then(|()| s.send(rest))
        {
            Ok(n) if n > 0 && (n == rest.len() || left(overall) > 0) => rest = &rest[n..],
            _ => {
                let _ = common::out(b"fetch: the request could not be sent\n");
                return 6;
            }
        }
    }
    let read = |tmp: &mut [u8]| {
        s.set_read_timeout(left(overall))?;
        s.stream().read(tmp)
    };
    // the head
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let head = loop {
        match parse_response_head(&buf) {
            Ok(h) => break h,
            Err(ResponseError::Bad) => {
                let _ = common::out(b"fetch: a bad response head\n");
                return 8;
            }
            Err(ResponseError::Incomplete) => {}
        }
        match read(&mut tmp) {
            Ok(0) => {
                let _ = common::out(b"fetch: the connection ended before the response head\n");
                return 6;
            }
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(os::Error(EAGAIN)) => return 7,
            Err(_) => {
                let _ = common::out(b"fetch: the connection was reset\n");
                return 6;
            }
        }
    };
    // the body
    let mut sha = Sha256::new();
    let mut bytes = 0u64;
    let first = &buf[head.head_len..];
    let take = |data: &[u8], bytes: &mut u64, sha: &mut Sha256| {
        sha.update(data);
        *bytes += data.len() as u64;
    };
    take(first, &mut bytes, &mut sha);
    let mut exit = 0;
    loop {
        if let Some(len) = head.content_length {
            if bytes >= len {
                break;
            }
        }
        match read(&mut tmp) {
            Ok(0) => {
                if head.content_length.is_some() {
                    exit = 6; // fewer bytes than announced
                }
                break;
            }
            Ok(n) => take(&tmp[..n], &mut bytes, &mut sha),
            Err(os::Error(EAGAIN)) => {
                exit = 7;
                break;
            }
            Err(_) => {
                exit = 6;
                break;
            }
        }
    }
    if let Some(len) = head.content_length {
        if bytes > len && exit == 0 {
            exit = 6; // more than announced: a framing problem
        }
    }
    let digest = sha.finish();
    let mut line = format!("##FETCH status={} bytes={}", head.status, bytes).into_bytes();
    if want_sha {
        line.extend_from_slice(b" sha256=");
        line.extend_from_slice(&hex(&digest));
    }
    if exit != 0 {
        line.extend_from_slice(if exit == 7 {
            b" timeout"
        } else {
            b" truncated"
        });
    }
    line.push(b'\n');
    let _ = common::out(&line);
    if exit != 0 {
        return exit;
    }
    if !(200..300).contains(&head.status) {
        return 5;
    }
    0
}
