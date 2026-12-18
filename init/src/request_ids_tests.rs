//! The request-id tests of the boot suite (T296, OD189, OD193; `docs/reference/REQUEST-IDS.md`): for each request that needs an id,
//! on the live server, the client **drops the reply** (reads it and does nothing with it), **sends the request again with the same
//! id and the retry mark** (and no handles: they went with the first), and sees **the first outcome and one effect**. Where an
//! effect is not told from a second one by the status alone, another client changes the state in between: a server that acted
//! twice would put the first request's state back over it. Each test also sends the request afresh (a new id) as a control, which
//! the server does again and answers differently: that is what a server ignoring the id would have answered to the retry.
//!
//! Included by `suite.rs` as a child module so that it can use the suite's helpers.
use super::*;

/// A source of transaction ids for the raw requests of one test.
struct Ids(u32);

impl Ids {
    fn next(&mut self) -> u32 {
        self.0 += 1;
        self.0
    }
}

/// A file-protocol request frame.
#[allow(clippy::too_many_arguments)] // the wire format's fields, spelled out
fn frame(txid: u32, op: u16, flags: u16, rights: u32, a: u64, b: u64, payload: &[u8]) -> Vec<u8> {
    proto::file::Request {
        txid,
        op,
        flags,
        rights,
        a,
        b,
        payload,
    }
    .encode()
    .unwrap()
}

/// The next message on `ch`, as the bytes it came in.
pub(crate) fn message(ch: u64) -> Result<Vec<u8>, Detail> {
    let w = sys::object_wait(
        ch,
        sig::READABLE | sig::PEER_CLOSED,
        sys::clock_get() + 10_000,
    );
    ensure_eq!(w.status, 0, "an answer");
    let mut buf = alloc::vec![0u8; proto::file::MAX_MESSAGE];
    let r = sys::channel_read(ch, buf.as_mut_ptr(), buf.len(), core::ptr::null_mut(), 0);
    ensure_eq!(r.status, 0, "read the answer");
    buf.truncate(r.a1);
    Ok(buf)
}

/// The status of a file-protocol reply (a reply of the other protocols has the status in the same place).
pub(crate) fn status_of(reply: &[u8]) -> Result<i32, Detail> {
    ensure!(reply.len() >= 8, "a reply has a header");
    Ok(i32::from_le_bytes([reply[4], reply[5], reply[6], reply[7]]))
}

/// Nothing more is waiting on `ch`: a retry draws one reply, not two.
pub(crate) fn quiet(ch: u64) -> Outcome {
    let w = sys::object_wait(ch, sig::READABLE, sys::clock_get() + 30);
    ensure!(w.status != 0, "no second reply to one retry");
    Ok(())
}

/// One request under the rule: send `req` with `handles`, read its reply and drop it, run `between` (another client acts), send the
/// request again marked as a retry with no handles, and read that reply. Returns the first reply and the second.
fn first_and_replay(
    ch: u64,
    req: &[u8],
    handles: &[u64],
    between: impl FnOnce() -> Outcome,
) -> Result<(Vec<u8>, Vec<u8>), Detail> {
    raw_request(ch, req, handles)?;
    let first = message(ch)?;
    between()?;
    raw_request(ch, &proto::retry::marked(req), &[])?;
    let again = message(ch)?;
    quiet(ch)?;
    Ok((first, again))
}

/// The retry of `req` gets the first reply, byte for byte, and it says `want`.
fn retried(ch: u64, req: &[u8], handles: &[u64], want: i32) -> Outcome {
    retried_between(ch, req, handles, want, || Ok(()))
}

fn retried_between(
    ch: u64,
    req: &[u8],
    handles: &[u64],
    want: i32,
    between: impl FnOnce() -> Outcome,
) -> Outcome {
    let (first, again) = first_and_replay(ch, req, handles, between)?;
    ensure_eq!(status_of(&first)?, want, "the first outcome");
    ensure_eq!(again, first, "the retry gets the first reply");
    Ok(())
}

/// A request sent afresh (a new id, no retry mark): the server does it again; its status.
pub(crate) fn fresh(ch: u64, req: &[u8], handles: &[u64]) -> Result<i32, Detail> {
    raw_request(ch, req, handles)?;
    status_of(&message(ch)?)
}

pub fn request_ids_memfsd() -> Outcome {
    let (_p, mut root, _bi) = start_memfsd()?;
    let mut tmp = root
        .open(b"tmp", pfl::DIRECTORY, RW_DIR)
        .map_err(|e| msg_e(e, line!()))?;
    let mut id = Ids(1000);
    let rw = prt::READ | prt::WRITE;

    // Mkdir: a second one is EXISTS
    let req = frame(id.next(), pop::MKDIR, 0, 0, 0, 0, b"d");
    retried(tmp.ch, &req, &[], 0)?;
    let again = frame(id.next(), pop::MKDIR, 0, 0, 0, 0, b"d");
    ensure_eq!(
        fresh(tmp.ch, &again, &[])?,
        pst::EXISTS,
        "control: made again"
    );
    // Unlink: a second one is NOT_FOUND
    let req = frame(id.next(), pop::UNLINK, 0, 0, 0, 0, b"d");
    retried(tmp.ch, &req, &[], 0)?;
    let again = frame(id.next(), pop::UNLINK, 0, 0, 0, 0, b"d");
    ensure_eq!(
        fresh(tmp.ch, &again, &[])?,
        pst::NOT_FOUND,
        "control: removed again"
    );
    ensure_eq!(
        code(tmp.stat(b"d")),
        Some(pst::NOT_FOUND),
        "the directory is gone"
    );

    // Open (create, exclusive): the endpoint travels once; a second would be EXISTS
    let (mine, theirs) = channel()?;
    let req = frame(
        id.next(),
        pop::OPEN,
        pfl::CREATE | pfl::EXCLUSIVE,
        rw,
        0,
        0,
        b"f",
    );
    retried(tmp.ch, &req, &[theirs], 0)?;
    let mut f = Fs::new(mine);
    ensure_eq!(f.write(0, b"hello"), Ok(5), "the connection the open made");
    let (_m2, t2) = channel()?;
    let again = frame(
        id.next(),
        pop::OPEN,
        pfl::CREATE | pfl::EXCLUSIVE,
        rw,
        0,
        0,
        b"f",
    );
    ensure_eq!(
        fresh(tmp.ch, &again, &[t2])?,
        pst::EXISTS,
        "control: created again"
    );

    // Clone: a connection made once
    let (mine, theirs) = channel()?;
    let req = frame(id.next(), pop::CLONE, 0, RO_DIR, 0, 0, &[]);
    retried(tmp.ch, &req, &[theirs], 0)?;
    let mut c = Fs::new(mine);
    ensure_eq!(
        names(&c.read_dir().map_err(|e| msg_e(e, line!()))?),
        vec![b"f".to_vec()],
        "the clone"
    );

    // Account: an account made once, its connection working
    let (mine, theirs) = channel()?;
    let req = frame(id.next(), pop::ACCOUNT, 0, RO_DIR, 4 | (4 << 32), 8192, &[]);
    retried(tmp.ch, &req, &[theirs], 0)?;
    let mut acct = Fs::new(mine);
    ensure!(acct.read_dir().is_ok(), "the account's connection");

    // Write: another client writes in between, and the retry must not put the first one's bytes back over it
    let mut g = tmp.open(b"f", 0, rw).map_err(|e| msg_e(e, line!()))?;
    let req = frame(id.next(), pop::WRITE, 0, 0, 0, 0, b"AAAAA");
    retried_between(f.ch, &req, &[], 0, || {
        ensure_eq!(g.write(0, b"BBBBB"), Ok(5), "the other client's write");
        Ok(())
    })?;
    ensure_eq!(g.read(0, 5), Ok(b"BBBBB".to_vec()), "one effect: write");
    // SetSize, the same way
    let req = frame(id.next(), pop::SETSIZE, 0, 0, 2, 0, &[]);
    retried_between(f.ch, &req, &[], 0, || {
        ensure_eq!(g.set_size(9), Ok(()), "the other client's resize");
        Ok(())
    })?;
    ensure_eq!(g.size(), Ok(9), "one effect: set size");

    // Attributes: a late repeat of a set must not undo a newer value; a second remove is NO_ATTR
    let req = frame(
        id.next(),
        pop::ATTR_SET,
        0,
        0,
        0,
        0,
        &proto::file::encode_attr_set(1, b"tag", b"one"),
    );
    retried_between(f.ch, &req, &[], 0, || {
        ensure_eq!(
            g.attr_set(1, b"tag", b"two"),
            Ok(()),
            "the other client's set"
        );
        Ok(())
    })?;
    ensure_eq!(
        g.attr_get(b"tag"),
        Ok((1, b"two".to_vec())),
        "one effect: attribute set"
    );
    let req = frame(id.next(), pop::ATTR_REMOVE, 0, 0, 0, 0, b"tag");
    retried(f.ch, &req, &[], 0)?;
    let again = frame(id.next(), pop::ATTR_REMOVE, 0, 0, 0, 0, b"tag");
    ensure_eq!(
        fresh(f.ch, &again, &[])?,
        pst::NO_ATTR,
        "control: removed again"
    );

    // Rename: a second one is NOT_FOUND
    let r1 = tmp
        .open(b"r1", pfl::CREATE, rw)
        .map_err(|e| msg_e(e, line!()))?;
    r1.close();
    let req = frame(id.next(), pop::RENAME, 0, 0, 2, 0, b"r1r2");
    retried(tmp.ch, &req, &[], 0)?;
    let again = frame(id.next(), pop::RENAME, 0, 0, 2, 0, b"r1r2");
    ensure_eq!(
        fresh(tmp.ch, &again, &[])?,
        pst::NOT_FOUND,
        "control: renamed again"
    );
    ensure!(tmp.stat(b"r2").is_ok(), "the renamed file");

    // A read-only request is simply done again (the retry mark is cleared before the decoder sees it): a read of the file
    let req = frame(id.next(), pop::READ, 0, 0, 0, 5, &[]);
    raw_request(f.ch, &proto::retry::marked(&req), &[])?;
    let reply = message(f.ch)?;
    ensure_eq!(status_of(&reply)?, 0, "a marked read is answered");
    c.close();
    acct.close();
    Ok(())
}

pub fn request_ids_registry() -> Outcome {
    use proto::file::status as fst;
    let (_p, root) = start_registry()?;
    let mut id = Ids(2000);
    let all = prt::READ | prt::ENUMERATE;
    // Publish: the listener travels once; a second one is EXISTS
    let (svc_end, listener) = channel()?;
    let req = frame(id.next(), pop::PUBLISH, 0, 0, 0, 0, b"toy");
    retried(root.ch, &req, &[listener], 0)?;
    let (_s2, l2) = channel()?;
    let again = frame(id.next(), pop::PUBLISH, 0, 0, 0, 0, b"toy");
    ensure_eq!(
        fresh(root.ch, &again, &[l2])?,
        fst::EXISTS,
        "control: published again"
    );
    // View: a connection made once
    let (mine, theirs) = channel()?;
    let req = frame(id.next(), pop::VIEW, 0, all, 0, 0, b"toy");
    retried(root.ch, &req, &[theirs], 0)?;
    let mut v = Fs::new(mine);
    ensure_eq!(
        names(&v.read_dir().map_err(|e| msg_e(e, line!()))?),
        vec![b"toy".to_vec()],
        "the view"
    );
    // Clone and Account of the registry's own connection
    let (mine, theirs) = channel()?;
    let req = frame(id.next(), pop::CLONE, 0, all, 0, 0, &[]);
    retried(root.ch, &req, &[theirs], 0)?;
    let mut c = Fs::new(mine);
    ensure!(c.read_dir().is_ok(), "the clone");
    // Unpublish: a second one is NOT_FOUND
    let req = frame(id.next(), pop::UNPUBLISH, 0, 0, 0, 0, b"toy");
    retried(root.ch, &req, &[], 0)?;
    let again = frame(id.next(), pop::UNPUBLISH, 0, 0, 0, 0, b"toy");
    ensure_eq!(
        fresh(root.ch, &again, &[])?,
        fst::NOT_FOUND,
        "control: removed again"
    );
    sys::handle_close(svc_end);
    v.close();
    c.close();
    Ok(())
}

/// The outcomes are charged to the connection's account, and the account's room bounds them (R-SPEC section 3; the held bytes).
pub fn request_ids_are_charged_to_the_account() -> Outcome {
    use svc::ids::{ENTRY_BYTES, RESERVE};
    let (_p, mut root, _bi) = start_memfsd()?;
    let mut tmp = root
        .open(b"tmp", pfl::DIRECTORY, RW_DIR)
        .map_err(|e| msg_e(e, line!()))?;
    let mut id = Ids(3000);
    // a mkdir's reply fits the reserve: an account that can hold one entry, and no more
    let one = ENTRY_BYTES + RESERVE;
    let small = tmp
        .clone_conn(RW_DIR)
        .and_then(|mut c| c.account(8, 8, one + 4, 0, RW_DIR))
        .map_err(|e| msg_e(e, line!()))?;
    let a = frame(id.next(), pop::MKDIR, 0, 0, 0, 0, b"a");
    retried(small.ch, &a, &[], 0)?;
    // a second outcome needs the room of the first: the first is forgotten, and its retry is a new request (EXISTS)
    let b = frame(id.next(), pop::MKDIR, 0, 0, 0, 0, b"b");
    retried(small.ch, &b, &[], 0)?;
    // ... the newest is still remembered
    raw_request(small.ch, &proto::retry::marked(&b), &[])?;
    ensure_eq!(
        status_of(&message(small.ch)?)?,
        0,
        "the newest outcome is kept"
    );
    // ... and the oldest went to make room: a retry of it is a request again (and its outcome, in turn, takes the room)
    raw_request(small.ch, &proto::retry::marked(&a), &[])?;
    ensure_eq!(
        status_of(&message(small.ch)?)?,
        pst::EXISTS,
        "the oldest outcome went to make room: a retry of it is a request again"
    );
    // an account that cannot hold even one entry: the request is refused before the server acts (the connection ends, and
    // nothing was made)
    let tiny = tmp
        .clone_conn(RW_DIR)
        .and_then(|mut c| c.account(8, 8, ENTRY_BYTES, 0, RW_DIR))
        .map_err(|e| msg_e(e, line!()))?;
    let c = frame(id.next(), pop::MKDIR, 0, 0, 0, 0, b"c");
    raw_request(tiny.ch, &c, &[])?;
    ensure_eq!(
        reply_status(tiny.ch)?,
        i32::MIN,
        "the connection ends: its account cannot hold the entry"
    );
    ensure_eq!(
        code(tmp.stat(b"c")),
        Some(pst::NOT_FOUND),
        "the server did not act before ending the connection"
    );
    small.close();
    Ok(())
}

/// The launcher's spawn: the first request's reply carries the process handle; the retry gets the status again (and no handle), and
/// the program ran once.
pub fn request_ids_launcher() -> Outcome {
    let (_lp, ch, bi) = start_launcher()?;
    let (off, len) = image_entry(bi, b"bin/hello")?;
    let (startup, in_w, in_r, out_r, out_w) = hello_startup(&[b"hello", b"once"])?;
    let image = ok(sys::handle_duplicate(bi, Rights::SAME.0), "dup the image")?.a1 as u64;
    let mut req = Vec::new();
    req.extend_from_slice(&77u32.to_le_bytes());
    req.extend_from_slice(&1u16.to_le_bytes());
    req.extend_from_slice(&0u16.to_le_bytes());
    req.extend_from_slice(&off.to_le_bytes());
    req.extend_from_slice(&len.to_le_bytes());
    req.extend_from_slice(&(startup.len() as u32).to_le_bytes());
    req.extend_from_slice(&startup);
    raw_request(ch, &req, &[image, in_r, out_w])?;
    let w = sys::object_wait(
        ch,
        sig::READABLE | sig::PEER_CLOSED,
        sys::clock_get() + 10_000,
    );
    ensure_eq!(w.status, 0, "the launcher answered");
    let mut first = [0u8; 16];
    let mut h = [0u64; proto::launch::REPLY_HANDLES];
    let r = sys::channel_read(ch, first.as_mut_ptr(), 16, h.as_mut_ptr(), h.len());
    ensure_eq!(r.status, 0, "read the reply");
    ensure_eq!(
        r.a2,
        h.len(),
        "the first reply carries the process and the job"
    );
    sys::handle_close(h[1]);
    let first = first[..r.a1].to_vec();
    ensure_eq!(status_of(&first)?, 0, "spawned");
    // the reply is lost; the client sends the same request again, marked, with no handles
    raw_request(ch, &proto::retry::marked(&req), &[])?;
    let again = message(ch)?;
    ensure_eq!(again, first, "the retry gets the first reply");
    quiet(ch)?;
    // control: the same request afresh (a new id, still no handles) is a new request, and a refused one
    let mut fresh_req = req.clone();
    fresh_req[..4].copy_from_slice(&78u32.to_le_bytes());
    ensure!(
        fresh(ch, &fresh_req, &[])? != 0,
        "control: sent afresh without handles it is refused"
    );
    // the program ran once
    sys::handle_close(in_w);
    ensure_eq!(
        &read_to_end(out_r)?[..],
        &b"args=hello once\n"[..],
        "it ran once"
    );
    wait_ended(h[0], 2000)?;
    sys::handle_close(h[0]);
    Ok(())
}

/// The next message on `ch` and the handle it carries, if any.
fn message_and_handle(ch: u64) -> Result<(Vec<u8>, Option<u64>), Detail> {
    let w = sys::object_wait(
        ch,
        sig::READABLE | sig::PEER_CLOSED,
        sys::clock_get() + 10_000,
    );
    ensure_eq!(w.status, 0, "an answer");
    let mut buf = [0u8; 64];
    let mut h = [0u64; 2];
    let r = sys::channel_read(ch, buf.as_mut_ptr(), buf.len(), h.as_mut_ptr(), h.len());
    ensure_eq!(r.status, 0, "read the answer");
    Ok((buf[..r.a1].to_vec(), (r.a2 > 0).then_some(h[0])))
}

/// The device manager's `Connect` and `OpenBlock`: the handle comes once, with the first reply; the retry gets the same status and
/// no handle, and the second driver is not started (a re-run `OpenBlock` would answer Busy).
pub fn request_ids_devmgr() -> Outcome {
    use proto::devmgr as dm;
    let res = ok(rt::roots::resource(), "root resource")?.a1 as u64;
    let have_disk = pci_disks_present()?;
    let (mine, _mgr, mj) = start_devmgr_in_job(res)?;
    let _guard = KillOnDrop(mj);

    // Connect
    let (c, theirs) = channel()?;
    let req = dm::encode_connect(10);
    raw_request(mine, &req, &[theirs])?;
    let (first, h) = message_and_handle(mine)?;
    ensure_eq!(h, None, "a Connect reply carries no handle");
    ensure_eq!(
        dm::decode_reply(&first),
        Some((10, dm::Status::Ok)),
        "connected"
    );
    raw_request(mine, &proto::retry::marked(&req), &[])?;
    ensure_eq!(message(mine)?, first, "the retry gets the first reply");
    quiet(mine)?;
    // the control: afresh and with no handle, the request is refused
    let again = dm::encode_connect(11);
    ensure!(
        fresh(mine, &again, &[])? != 0,
        "control: Connect afresh without a handle is refused"
    );
    // the connection it made works: a request it does not know is answered
    let bad = [5u8, 0, 0, 0, 9, 0, 0, 0];
    raw_request(c, &bad, &[])?;
    ensure_eq!(
        dm::decode_reply(&message(c)?),
        Some((5, dm::Status::BadRequest)),
        "the connection from Connect"
    );

    // OpenBlock
    let req = dm::encode_open_block_at(20, 0);
    raw_request(mine, &req, &[])?;
    let (first, blk) = message_and_handle(mine)?;
    let (_, status) = dm::decode_reply(&first).ok_or_else(|| msg_at(line!()))?;
    ensure_eq!(
        status,
        if have_disk {
            dm::Status::Ok
        } else {
            dm::Status::NoDevice
        },
        "the first outcome"
    );
    ensure_eq!(blk.is_some(), have_disk, "the handle with the first reply");
    raw_request(mine, &proto::retry::marked(&req), &[])?;
    ensure_eq!(message(mine)?, first, "the retry gets the first reply");
    quiet(mine)?;
    if have_disk {
        let again = dm::encode_open_block_at(21, 0);
        raw_request(mine, &again, &[])?;
        let (reply, _) = message_and_handle(mine)?;
        ensure_eq!(
            dm::decode_reply(&reply),
            Some((21, dm::Status::Busy)),
            "control: one driver at a time, so a second OpenBlock is Busy"
        );
        // the disk the first reply carried is the one driver
        if let Some(b) = blk {
            write_pattern(b, 7000, 32)?;
            check_pattern(b, 7000, 32)?;
        }
    }
    Ok(())
}

/// The console server's control channel (`SetForeground`, which carries the job) and the terminal provider's channel (`Attach`,
/// which carries the backend socket), on a lost reply: the retry gets the first reply and the handles are taken once. The
/// repeatable requests (`SetMode`) answer a retry as they answer the first.
pub fn request_ids_consoled() -> Outcome {
    use proto::console as pc;
    let bi = boot_image_vmo()?;
    let (off, len) = image_entry(bi, b"bin/consoled")?;
    let image = rt::spawn::ImageRef {
        vmo: bi,
        offset: off,
        len,
    };
    let (_serial_ours, serial_theirs) = socket()?;
    let (_tty_ours, tty_theirs) = socket()?;
    let (ctl, ctl_theirs) = channel()?;
    let (term, term_theirs) = channel()?;
    let s = Startup {
        args: vec![b"consoled".to_vec()],
        roles: vec![
            (Role::Serial, 0),
            (Role::Tty, 1),
            (Role::ServiceConsole, 2),
            (Role::ServiceTerm, 3),
        ],
        ..Startup::default()
    };
    let bytes = s.encode_inline().map_err(|_| msg_at(line!()))?;
    let p = image
        .spawn(
            &bytes,
            &[serial_theirs, tty_theirs, ctl_theirs, term_theirs],
        )
        .map(track)
        .map_err(|_| msg_at(line!()))?;
    let r = (|| -> Outcome {
        // SetForeground: the job travels once
        let root = root_job()?;
        let j = job(root, u64::MAX, u64::MAX, u64::MAX)?;
        sys::handle_close(root);
        let req = pc::encode(7001, pc::Control::SetForeground);
        retried(ctl, &req, &[j], 0)?;
        let again = pc::encode(7002, pc::Control::SetForeground);
        ensure!(
            fresh(ctl, &again, &[])? != 0,
            "control: a foreground with no job is refused"
        );
        // SetMode is repeatable: a retry is simply done again, and answered the same
        let req = pc::encode(7003, pc::Control::SetMode(0));
        raw_request(ctl, &proto::retry::marked(&req), &[])?;
        ensure_eq!(
            status_of(&message(ctl)?)?,
            0,
            "a repeatable request, retried"
        );
        // Attach: the backend socket travels once
        let (_mine, theirs) = socket()?;
        let req = pc::term::encode(7010, pc::term::OP_ATTACH);
        retried(term, &req, &[theirs], 0)?;
        let again = pc::term::encode(7011, pc::term::OP_ATTACH);
        ensure!(
            fresh(term, &again, &[])? != 0,
            "control: an attach with no socket is refused"
        );
        Ok(())
    })();
    sys::process_kill(p, -1);
    r
}

/// The volume server: the requests only it has (`SYMLINK`, `MAKE_INDEX`) and the shared ones on its own tree (`MKDIR`, `WRITE`): a
/// dropped reply and a retry with the same id gives the first outcome and does it once. Skips without a disk.
pub fn request_ids_fsd() -> Outcome {
    let res = ok(rt::roots::resource(), "root resource")?.a1 as u64;
    if !pci_disks_present()? {
        return Ok(()); // OS_DISK=0
    }
    let (mgr_ch, mgr, mj) = start_devmgr_in_job(res)?;
    let mut guard = KillOnDrop(mj);
    let mut servers = KillProcsOnDrop(Vec::new());
    let blk = open_disk(mgr_ch, 1, 1)?;
    {
        let mut dev = rt::blk::BlkDevice::open(blk).ok_or_else(|| msg_at(line!()))?;
        fsfmt::mkfs(&mut dev, FSD_UUID, "fsdids").map_err(|_| msg_at(line!()))?;
    }
    let (p1, mut root) = spawn_fsd(blk)?;
    servers.0.push(p1);
    let r = (|| -> Outcome {
        let mut id = Ids(4000);
        // Symlink: a second one is EXISTS
        let (a, payload) = proto::file::encode_symlink(b"l", b"d/target");
        let req = frame(id.next(), pop::SYMLINK, 0, 0, a, 0, &payload);
        retried(root.ch, &req, &[], 0)?;
        let again = frame(id.next(), pop::SYMLINK, 0, 0, a, 0, &payload);
        ensure_eq!(
            fresh(root.ch, &again, &[])?,
            pst::EXISTS,
            "control: linked again"
        );
        // MakeIndex: a second one is EXISTS
        let req = frame(
            id.next(),
            pop::MAKE_INDEX,
            0,
            0,
            0,
            0,
            &proto::file::encode_make_index(1, b"tag"),
        );
        retried(root.ch, &req, &[], 0)?;
        let again = frame(
            id.next(),
            pop::MAKE_INDEX,
            0,
            0,
            0,
            0,
            &proto::file::encode_make_index(1, b"tag"),
        );
        ensure_eq!(
            fresh(root.ch, &again, &[])?,
            pst::EXISTS,
            "control: indexed again"
        );
        // Mkdir: a second one is EXISTS
        let req = frame(id.next(), pop::MKDIR, 0, 0, 0, 0, b"d");
        retried(root.ch, &req, &[], 0)?;
        let again = frame(id.next(), pop::MKDIR, 0, 0, 0, 0, b"d");
        ensure_eq!(
            fresh(root.ch, &again, &[])?,
            pst::EXISTS,
            "control: made again"
        );
        // Unlink: a second one is NOT_FOUND
        let req = frame(id.next(), pop::UNLINK, 0, 0, 0, 0, b"d");
        retried(root.ch, &req, &[], 0)?;
        let again = frame(id.next(), pop::UNLINK, 0, 0, 0, 0, b"d");
        ensure_eq!(
            fresh(root.ch, &again, &[])?,
            pst::NOT_FOUND,
            "control: removed again"
        );
        // Open (create, exclusive): the endpoint travels once; a second would be EXISTS
        let rw = prt::READ | prt::WRITE;
        let (mine, theirs) = channel()?;
        let req = frame(
            id.next(),
            pop::OPEN,
            pfl::CREATE | pfl::EXCLUSIVE,
            rw,
            0,
            0,
            b"f",
        );
        retried(root.ch, &req, &[theirs], 0)?;
        let f = Fs::new(mine);
        let (_m2, t2) = channel()?;
        let again = frame(
            id.next(),
            pop::OPEN,
            pfl::CREATE | pfl::EXCLUSIVE,
            rw,
            0,
            0,
            b"f",
        );
        ensure_eq!(
            fresh(root.ch, &again, &[t2])?,
            pst::EXISTS,
            "control: created again"
        );
        // Write and SetSize with another client acting in between: the retry must not put the first one's state back
        let mut g = root.open(b"f", 0, rw).map_err(|e| msg_e(e, line!()))?;
        let req = frame(id.next(), pop::WRITE, 0, 0, 0, 0, b"AAAAA");
        retried_between(f.ch, &req, &[], 0, || {
            ensure_eq!(g.write(0, b"BBBBB"), Ok(5), "the other client's write");
            Ok(())
        })?;
        ensure_eq!(g.read(0, 5), Ok(b"BBBBB".to_vec()), "one effect: write");
        let req = frame(id.next(), pop::SETSIZE, 0, 0, 2, 0, &[]);
        retried_between(f.ch, &req, &[], 0, || {
            ensure_eq!(g.set_size(9), Ok(()), "the other client's resize");
            Ok(())
        })?;
        ensure_eq!(g.size(), Ok(9), "one effect: set size");
        // Rename: a second one is NOT_FOUND
        let r1 = root
            .open(b"r1", pfl::CREATE, rw)
            .map_err(|e| msg_e(e, line!()))?;
        r1.close();
        let req = frame(id.next(), pop::RENAME, 0, 0, 2, 0, b"r1r2");
        retried(root.ch, &req, &[], 0)?;
        let again = frame(id.next(), pop::RENAME, 0, 0, 2, 0, b"r1r2");
        ensure_eq!(
            fresh(root.ch, &again, &[])?,
            pst::NOT_FOUND,
            "control: renamed again"
        );
        g.close();
        f.close();
        Ok(())
    })();
    root.close();
    wait_ended(p1, 5000)?;
    servers.done(p1);
    sys::handle_close(p1);
    sys::handle_close(mgr_ch);
    wait_ended(mgr, 3000)?;
    sys::handle_close(mgr);
    guard.0 = 0;
    sys::handle_close(mj);
    sys::handle_close(res);
    r
}
