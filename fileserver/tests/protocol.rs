//! The file protocol, every operation with every right and every error, from one table (STR8).
//!
//! The table is written from S4-SPEC section 7 and `docs/reference/FILE-STATUS.md`, not from the handler: a row is a request on a kind of
//! connection and what the spec says comes back. Each row runs on a fresh fixture (`common::Fixture`: a small tree and a connection of each kind to it),
//! against the pure `memfs` tree behind the handler. The rows after the table are the protocol's sequences: a listing in pages, a refused open that
//! leaves nothing behind, an account's limits.

mod common;
use abi::status::Status;
use common::*;
use fileserver::{Lent, Transport};

use proto::file::{self, flags as fl, op, rights as pr, status as st};

#[derive(Clone, Copy, Debug)]
enum On {
    Root,
    Dir,
    DirR,
    DirNr,
    FileRw,
    FileR,
    FileW,
    FileNone,
    Ro,
}

/// What follows the header of a request: bytes as they are, or a payload built the way its operation builds it.
#[derive(Clone, Copy)]
enum P {
    B(&'static [u8]),
    /// `RENAME`: `a` is the old path's length.
    Rename(&'static str, &'static str),
    /// `SYMLINK`: `a` is the path's length.
    Link(&'static str, &'static str),
    /// `ATTR_SET`: type, name, value.
    Attr(u8, &'static str, &'static [u8]),
    /// `MAKE_INDEX`: type, name.
    Index(u8, &'static str),
}

#[derive(Clone, Copy)]
struct Case {
    name: &'static str,
    on: On,
    op: u16,
    flags: u16,
    rights: u32,
    a: u64,
    b: u64,
    payload: P,
    /// The request carries an endpoint (a handle).
    endpoint: bool,
    status: i32,
    /// The reply's `a`, when the row says one.
    want_a: Option<u64>,
    /// The reply's payload, when the row says one.
    want_payload: Option<&'static [u8]>,
}

const DENIED: i32 = -3; // checked against `Status::AccessDenied` below
const NOT_SUPPORTED: i32 = -4; // checked against `Status::NotSupported` below

fn row(name: &'static str, on: On, op: u16) -> Case {
    Case {
        name,
        on,
        op,
        flags: 0,
        rights: 0,
        a: 0,
        b: 0,
        payload: P::B(b""),
        endpoint: false,
        status: 0,
        want_a: None,
        want_payload: None,
    }
}

impl Case {
    fn flags(mut self, f: u16) -> Case {
        self.flags = f;
        self
    }
    fn rights(mut self, r: u32) -> Case {
        self.rights = r;
        self
    }
    fn a(mut self, a: u64) -> Case {
        self.a = a;
        self
    }
    fn b(mut self, b: u64) -> Case {
        self.b = b;
        self
    }
    fn pay(mut self, p: &'static str) -> Case {
        self.payload = P::B(p.as_bytes());
        self
    }
    fn p(mut self, p: P) -> Case {
        self.payload = p;
        self
    }
    fn ep(mut self) -> Case {
        self.endpoint = true;
        self
    }
    fn err(mut self, status: i32) -> Case {
        self.status = status;
        self
    }
    fn gives_a(mut self, a: u64) -> Case {
        self.want_a = Some(a);
        self
    }
    fn gives(mut self, p: &'static [u8]) -> Case {
        self.want_payload = Some(p);
        self
    }
}

fn status_of(code: i32) -> i32 {
    match code {
        DENIED => Status::AccessDenied.code(),
        NOT_SUPPORTED => Status::NotSupported.code(),
        c => c,
    }
}

const ELEVEN: [u8; 8] = 11u64.to_le_bytes();
const RW: u32 = pr::READ | pr::WRITE;
const LONG: &str = "0123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789";

fn table() -> Vec<Case> {
    use On::*;
    vec![
        // ---- Open ----
        row("open a file", Root, op::OPEN)
            .pay("file")
            .rights(pr::READ)
            .ep()
            .gives_a(1),
        row("open a nested file", Root, op::OPEN)
            .pay("dir/inner")
            .rights(pr::READ)
            .ep()
            .gives_a(1),
        row("open a directory with DIRECTORY", Root, op::OPEN)
            .pay("dir")
            .flags(fl::DIRECTORY)
            .rights(pr::READ)
            .ep()
            .gives_a(2),
        row(
            "open a directory without DIRECTORY is IS_DIRECTORY",
            Root,
            op::OPEN,
        )
        .pay("dir")
        .rights(pr::READ)
        .ep()
        .err(st::IS_DIRECTORY),
        row(
            "open a file with DIRECTORY is NOT_DIRECTORY",
            Root,
            op::OPEN,
        )
        .pay("file")
        .flags(fl::DIRECTORY)
        .rights(pr::READ)
        .ep()
        .err(st::NOT_DIRECTORY),
        row("open a missing name", Root, op::OPEN)
            .pay("nothing")
            .rights(pr::READ)
            .ep()
            .err(st::NOT_FOUND),
        row("open below a missing directory", Root, op::OPEN)
            .pay("nothing/x")
            .rights(pr::READ)
            .ep()
            .err(st::NOT_FOUND),
        row("open below a file", Root, op::OPEN)
            .pay("file/x")
            .rights(pr::READ)
            .ep()
            .err(st::NOT_DIRECTORY),
        row("open with CREATE makes the file", Root, op::OPEN)
            .pay("new")
            .flags(fl::CREATE)
            .rights(RW)
            .ep()
            .gives_a(1),
        row(
            "open with CREATE of an existing name opens it",
            Root,
            op::OPEN,
        )
        .pay("file")
        .flags(fl::CREATE)
        .rights(RW)
        .ep()
        .gives_a(1),
        row(
            "open with CREATE|EXCLUSIVE of an existing name",
            Root,
            op::OPEN,
        )
        .pay("file")
        .flags(fl::CREATE | fl::EXCLUSIVE)
        .rights(RW)
        .ep()
        .err(st::EXISTS),
        row(
            "open with CREATE needs CREATE on the connection",
            DirR,
            op::OPEN,
        )
        .pay("new")
        .flags(fl::CREATE)
        .rights(pr::READ)
        .ep()
        .err(DENIED),
        row("open needs READ on the directory", DirNr, op::OPEN)
            .pay("inner")
            .rights(pr::READ)
            .ep()
            .err(DENIED),
        row(
            "open asks for no more than the connection has",
            DirR,
            op::OPEN,
        )
        .pay("inner")
        .rights(RW)
        .ep()
        .err(DENIED),
        row("open a read-only node for writing", Root, op::OPEN)
            .pay("ro")
            .rights(pr::WRITE)
            .ep()
            .err(DENIED),
        row("open a read-only node for reading", Root, op::OPEN)
            .pay("ro")
            .rights(pr::READ)
            .ep()
            .gives_a(1),
        row("open a file asking ENUMERATE", Root, op::OPEN)
            .pay("file")
            .rights(pr::ENUMERATE)
            .ep()
            .err(st::BAD_REQUEST),
        row("open a file asking CREATE", Root, op::OPEN)
            .pay("file")
            .rights(pr::CREATE)
            .ep()
            .err(st::BAD_REQUEST),
        row("open with TRUNCATE and WRITE", Root, op::OPEN)
            .pay("file")
            .flags(fl::TRUNCATE)
            .rights(pr::WRITE)
            .ep()
            .gives_a(1),
        row("open with TRUNCATE and no WRITE", Root, op::OPEN)
            .pay("file")
            .flags(fl::TRUNCATE)
            .rights(pr::READ)
            .ep()
            .err(st::BAD_REQUEST),
        row("open a directory with TRUNCATE", Root, op::OPEN)
            .pay("dir")
            .flags(fl::TRUNCATE | fl::DIRECTORY)
            .rights(pr::WRITE)
            .ep()
            .err(st::BAD_REQUEST),
        row("open the empty path is the node itself", Root, op::OPEN)
            .rights(pr::READ)
            .ep()
            .gives_a(2),
        row(
            "open through a link in the middle stops the walk",
            Root,
            op::OPEN,
        )
        .pay("link/x")
        .rights(pr::READ)
        .ep()
        .err(st::SYMLINK)
        .gives_a(1)
        .gives(b"file"),
        row(
            "open a link as the last component stops the walk",
            Root,
            op::OPEN,
        )
        .pay("link")
        .rights(pr::READ)
        .ep()
        .err(st::SYMLINK)
        .gives_a(1)
        .gives(b"file"),
        row("open a link with NOFOLLOW opens the link", Root, op::OPEN)
            .pay("link")
            .flags(fl::NOFOLLOW)
            .rights(pr::READ)
            .ep()
            .gives_a(3),
        row(
            "open a link with EXCLUSIVE does not follow it",
            Root,
            op::OPEN,
        )
        .pay("link")
        .flags(fl::CREATE | fl::EXCLUSIVE)
        .rights(RW)
        .ep()
        .err(st::EXISTS),
        row("open with a leading slash", Root, op::OPEN)
            .pay("/file")
            .rights(pr::READ)
            .ep()
            .err(st::BAD_REQUEST),
        row("open with a dot-dot component", Root, op::OPEN)
            .pay("dir/../file")
            .rights(pr::READ)
            .ep()
            .err(st::BAD_REQUEST),
        row("open with a component over 255 bytes", Root, op::OPEN)
            .pay(LONG)
            .rights(pr::READ)
            .ep()
            .err(st::NAME_TOO_LONG),
        row("open with a control character in a name", Root, op::OPEN)
            .p(P::B(b"a\x01b"))
            .rights(pr::READ)
            .ep()
            .err(st::BAD_NAME),
        row("open without an endpoint", Root, op::OPEN)
            .pay("file")
            .rights(pr::READ)
            .err(st::BAD_REQUEST),
        // ---- Clone and Account ----
        row("clone a directory", Root, op::CLONE)
            .rights(pr::READ)
            .ep()
            .gives_a(2),
        row("clone a file connection", FileRw, op::CLONE)
            .rights(pr::READ)
            .ep()
            .gives_a(1),
        row(
            "clone asks for no more than the connection has",
            FileR,
            op::CLONE,
        )
        .rights(RW)
        .ep()
        .err(DENIED),
        row("clone ignores flags", Root, op::CLONE)
            .flags(fl::CREATE | fl::TRUNCATE)
            .rights(pr::READ)
            .ep()
            .gives_a(2),
        row("account", Root, op::ACCOUNT)
            .a(8 | 8 << 32)
            .rights(pr::READ)
            .ep()
            .gives_a(2),
        row(
            "account asks for no more than the connection has",
            DirR,
            op::ACCOUNT,
        )
        .a(8)
        .rights(RW)
        .ep()
        .err(DENIED),
        row("account with held bytes over 32 bits", Root, op::ACCOUNT)
            .b(1 << 32)
            .rights(pr::READ)
            .ep()
            .err(st::BAD_REQUEST),
        row(
            "account with a file-bytes field of the wrong length",
            Root,
            op::ACCOUNT,
        )
        .p(P::B(b"abc"))
        .rights(pr::READ)
        .ep()
        .err(st::BAD_REQUEST),
        row(
            "account with no room for its own first connection",
            Root,
            op::ACCOUNT,
        )
        .a(0)
        .rights(pr::READ)
        .ep()
        .err(st::QUOTA),
        // ---- framing ----
        row("an operation nobody defines", Root, 99).err(st::BAD_REQUEST),
        row("a handle on an operation that takes none", Root, op::MKDIR)
            .pay("x")
            .ep()
            .err(st::BAD_REQUEST),
        row(
            "a directory operation on a file connection",
            FileRw,
            op::READDIR,
        )
        .err(st::NOT_DIRECTORY),
        row("a file operation on a directory connection", Root, op::READ)
            .b(1)
            .err(st::IS_DIRECTORY),
        // ---- ReadDir ----
        row("readdir needs ENUMERATE", DirR, op::READDIR).err(DENIED),
        row("readdir", Dir, op::READDIR).gives_a(1),
        row("readdir with a cookie that is not a name", Dir, op::READDIR)
            .pay("a/b")
            .err(st::BAD_REQUEST),
        // ---- Mkdir, Unlink, Rename ----
        row("mkdir", Root, op::MKDIR).pay("new"),
        row("mkdir of an existing name", Root, op::MKDIR)
            .pay("dir")
            .err(st::EXISTS),
        row("mkdir needs WRITE", DirR, op::MKDIR)
            .pay("new")
            .err(DENIED),
        row("mkdir with a slash in the name", Root, op::MKDIR)
            .pay("a/b")
            .err(st::BAD_REQUEST),
        row("unlink a file", Root, op::UNLINK).pay("file"),
        row("unlink a non-empty directory", Root, op::UNLINK)
            .pay("dir")
            .err(st::NOT_EMPTY),
        row("unlink a missing name", Root, op::UNLINK)
            .pay("nothing")
            .err(st::NOT_FOUND),
        row("unlink needs WRITE", DirR, op::UNLINK)
            .pay("inner")
            .err(DENIED),
        row("rename", Root, op::RENAME).p(P::Rename("file", "moved")),
        row("rename into a directory", Root, op::RENAME).p(P::Rename("file", "dir/moved")),
        row("rename over a file replaces it", Root, op::RENAME).p(P::Rename("file", "dir/inner")),
        row(
            "rename with EXCLUSIVE onto an existing name",
            Root,
            op::RENAME,
        )
        .flags(fl::EXCLUSIVE)
        .p(P::Rename("file", "link"))
        .err(st::EXISTS),
        row("rename with EXCLUSIVE onto a free name", Root, op::RENAME)
            .flags(fl::EXCLUSIVE)
            .p(P::Rename("file", "free")),
        row("rename of a missing name", Root, op::RENAME)
            .p(P::Rename("nothing", "x"))
            .err(st::NOT_FOUND),
        row("rename a directory below itself", Root, op::RENAME)
            .p(P::Rename("dir", "dir/sub"))
            .err(st::BAD_REQUEST),
        row("rename with a length past the payload", Root, op::RENAME)
            .a(999)
            .pay("filefile")
            .err(st::BAD_REQUEST),
        row("rename needs WRITE", DirR, op::RENAME)
            .p(P::Rename("inner", "x"))
            .err(DENIED),
        // ---- Stat, FStat, GetSize, SetSize ----
        row("stat a file", Root, op::STAT).pay("file").gives_a(11),
        row(
            "stat the directory itself: its size is its entries",
            Root,
            op::STAT,
        )
        .gives_a(4),
        row("stat a nested file", Root, op::STAT)
            .pay("dir/inner")
            .gives_a(2),
        row("stat a missing name", Root, op::STAT)
            .pay("nothing")
            .err(st::NOT_FOUND),
        row("stat a link stops the walk", Root, op::STAT)
            .pay("link")
            .err(st::SYMLINK)
            .gives_a(1)
            .gives(b"file"),
        row("stat a link with NOFOLLOW", Root, op::STAT)
            .pay("link")
            .flags(fl::NOFOLLOW),
        row("stat needs READ", DirNr, op::STAT)
            .pay("inner")
            .err(DENIED),
        row("fstat", FileRw, op::FSTAT).gives_a(11),
        row("fstat on a write-only connection", FileW, op::FSTAT).gives_a(11),
        row("fstat with no right", FileNone, op::FSTAT).err(DENIED),
        row("getsize", FileR, op::GETSIZE).gives_a(11),
        row("getsize on a write-only connection", FileW, op::GETSIZE).gives_a(11),
        row("getsize with no right", FileNone, op::GETSIZE).err(DENIED),
        row("setsize", FileRw, op::SETSIZE).a(5),
        row("setsize needs WRITE", FileR, op::SETSIZE)
            .a(5)
            .err(DENIED),
        // ---- Read, Write, Append ----
        row("read", FileR, op::READ)
            .a(6)
            .b(5)
            .gives_a(5)
            .gives(b"world"),
        row("read the whole file", FileR, op::READ)
            .a(0)
            .b(100)
            .gives_a(11)
            .gives(b"hello world"),
        row("read past the end", FileR, op::READ)
            .a(100)
            .b(10)
            .gives_a(0)
            .gives(b""),
        row("read more than a message holds", FileR, op::READ)
            .b(file::MAX_IO as u64 + 1)
            .err(st::BAD_REQUEST),
        row("read needs READ", FileW, op::READ).b(1).err(DENIED),
        row("write", FileRw, op::WRITE).a(6).pay("there").gives_a(5),
        row("write past the end", FileRw, op::WRITE)
            .a(20)
            .pay("x")
            .gives_a(1),
        row("write needs WRITE", FileR, op::WRITE)
            .a(0)
            .pay("x")
            .err(DENIED),
        row("write a read-only node's connection", Ro, op::WRITE)
            .a(0)
            .pay("x")
            .err(DENIED),
        // (29 and 30, DATA_VMO and APPEND, are no operations: STR11)
        row("the old data_vmo number is no operation", FileRw, 29).err(st::BAD_REQUEST),
        row("the old append number is no operation", FileRw, 30).err(st::BAD_REQUEST),
        // ---- attributes ----
        row("attr_set", FileRw, op::ATTR_SET).p(P::Attr(2, "x", &[1, 0, 0, 0, 0, 0, 0, 0])),
        row("attr_set on a directory connection", Root, op::ATTR_SET).p(P::Attr(1, "x", b"text")),
        row("attr_set needs WRITE", FileR, op::ATTR_SET)
            .p(P::Attr(1, "x", b"v"))
            .err(DENIED),
        row("attr_set of an unknown type", FileRw, op::ATTR_SET)
            .p(P::Attr(9, "x", b"v"))
            .err(st::BAD_VALUE),
        row(
            "attr_set of a value that does not fit its type",
            FileRw,
            op::ATTR_SET,
        )
        .p(P::Attr(2, "x", b"short"))
        .err(st::BAD_VALUE),
        row("attr_set with a payload too short", FileRw, op::ATTR_SET)
            .p(P::B(b""))
            .err(st::BAD_REQUEST),
        row("attr_get of a missing attribute", FileR, op::ATTR_GET)
            .pay("x")
            .err(st::NO_ATTR),
        row("attr_get needs READ", FileW, op::ATTR_GET)
            .pay("x")
            .err(DENIED),
        row(
            "attr_remove of a missing attribute",
            FileRw,
            op::ATTR_REMOVE,
        )
        .pay("x")
        .err(st::NO_ATTR),
        row("attr_remove needs WRITE", FileR, op::ATTR_REMOVE)
            .pay("x")
            .err(DENIED),
        row("attr_list of a node with none", FileR, op::ATTR_LIST)
            .gives_a(0)
            .gives(b""),
        row("attr_list needs READ", FileW, op::ATTR_LIST).err(DENIED),
        row("make_index", Root, op::MAKE_INDEX).p(P::Index(1, "tag")),
        row("make_index of an unknown type", Root, op::MAKE_INDEX)
            .p(P::Index(9, "tag"))
            .err(st::BAD_VALUE),
        row("make_index needs WRITE", DirR, op::MAKE_INDEX)
            .p(P::Index(1, "tag"))
            .err(DENIED),
        row("make_index on a file connection", FileRw, op::MAKE_INDEX)
            .p(P::Index(1, "tag"))
            .err(st::NOT_DIRECTORY),
        row("query of an index that does not exist", Root, op::QUERY)
            .b(file::query_flags::EQ)
            .p(P::B(b"\x03\x00tag\x01\x00x"))
            .a(10)
            .err(st::NO_INDEX),
        row("query needs ENUMERATE", DirR, op::QUERY)
            .b(file::query_flags::EQ)
            .p(P::B(b"\x03\x00tag\x01\x00x"))
            .a(10)
            .err(DENIED),
        row("query with flags no one defines", Root, op::QUERY)
            .b(1 << 20)
            .err(st::BAD_REQUEST),
        // ---- GetVmo, Sync ----
        row("getvmo", FileR, op::GETVMO).gives_a(0).gives(&ELEVEN),
        row("getvmo needs READ", FileW, op::GETVMO).err(DENIED),
        row("sync on a directory", Root, op::SYNC),
        row("sync on a file", FileRw, op::SYNC),
        // ---- MakeRoom (STR10): a server with nothing waiting allows everything and wrote nothing back ----
        row("make_room for the budget", FileRw, op::MAKE_ROOM)
            .flags(file::room::BUDGET)
            .a(0)
            .b(8192)
            .gives_a(8192)
            .gives(&[0; 8]),
        row("make_room for the quota of an append", FileW, op::MAKE_ROOM)
            .flags(file::room::QUOTA)
            .a(file::room::AT_END)
            .b(100)
            .gives_a(100)
            .gives(&[0; 8]),
        row("make_room needs WRITE", FileR, op::MAKE_ROOM)
            .flags(file::room::BUDGET)
            .b(1)
            .err(DENIED),
        row("make_room with a why no one defines", FileRw, op::MAKE_ROOM)
            .flags(4)
            .b(1)
            .err(st::BAD_REQUEST),
        row("make_room with no why", FileRw, op::MAKE_ROOM)
            .b(1)
            .err(st::BAD_REQUEST),
        row("make_room on a directory", Root, op::MAKE_ROOM)
            .flags(file::room::BUDGET)
            .b(1)
            .err(st::IS_DIRECTORY),
        // ---- Symlink, Readlink ----
        row("symlink", Root, op::SYMLINK).p(P::Link("ln", "file")),
        row("symlink in a directory", Root, op::SYMLINK).p(P::Link("dir/ln", "inner")),
        row("symlink needs CREATE", DirR, op::SYMLINK)
            .p(P::Link("ln", "file"))
            .err(DENIED),
        row(
            "symlink that climbs above the connection",
            Root,
            op::SYMLINK,
        )
        .p(P::Link("ln", "../x"))
        .err(st::BAD_TARGET),
        row("symlink below a link", Root, op::SYMLINK)
            .p(P::Link("link/ln", "x"))
            .err(st::SYMLINK)
            .gives_a(1),
        row("symlink over an existing name", Root, op::SYMLINK)
            .p(P::Link("file", "x"))
            .err(st::EXISTS),
        row("symlink with a length past the payload", Root, op::SYMLINK)
            .a(99)
            .pay("ln")
            .err(st::BAD_REQUEST),
        row("readlink", Root, op::READLINK)
            .pay("link")
            .gives_a(4)
            .gives(b"file"),
        row("readlink of a file", Root, op::READLINK)
            .pay("file")
            .err(st::BAD_REQUEST),
        row("readlink of a missing name", Root, op::READLINK)
            .pay("nothing")
            .err(st::NOT_FOUND),
        row("readlink below a link", Root, op::READLINK)
            .pay("link/x")
            .err(st::SYMLINK)
            .gives_a(1),
        row("readlink needs READ", DirNr, op::READLINK)
            .pay("x")
            .err(DENIED),
    ]
}

fn conn_of(f: &Fixture, on: On) -> u64 {
    match on {
        On::Root => f.root,
        On::Dir => f.dir,
        On::DirR => f.dir_r,
        On::DirNr => f.dir_nr,
        On::FileRw => f.file_rw,
        On::FileR => f.file_r,
        On::FileW => f.file_w,
        On::FileNone => f.file_none,
        On::Ro => f.ro,
    }
}

#[test]
fn every_operation_right_and_error() {
    let mut failures = Vec::new();
    for c in table() {
        let mut f = Fixture::new();
        let key = conn_of(&f, c.on);
        let (a, payload): (u64, Vec<u8>) = match c.payload {
            P::B(b) => (c.a, b.to_vec()),
            P::Rename(old, new) => (old.len() as u64, [old.as_bytes(), new.as_bytes()].concat()),
            P::Link(path, target) => (
                path.len() as u64,
                [path.as_bytes(), target.as_bytes()].concat(),
            ),
            P::Attr(ty, name, value) => (
                c.a,
                file::encode_attr_set(ty, name.as_bytes(), value)
                    .unwrap()
                    .to_vec(),
            ),
            P::Index(ty, name) => (
                c.a,
                file::encode_make_index(ty, name.as_bytes())
                    .unwrap()
                    .to_vec(),
            ),
        };
        let ch = f.channel();
        let handle = c.endpoint.then_some(ch);
        let conns_before = f.srv.link.conns.len();
        let r = f
            .call(key, c.op, c.flags, c.rights, a, c.b, &payload, handle)
            .unwrap_or_else(|| panic!("{}: no reply", c.name));
        let want = status_of(c.status);
        let mut bad = Vec::new();
        if r.status != want {
            bad.push(format!("status {} (wanted {})", r.status, want));
        }
        if let Some(wa) = c.want_a {
            if r.a != wa {
                bad.push(format!("a {} (wanted {})", r.a, wa));
            }
        }
        if let Some(wp) = c.want_payload {
            if r.payload != wp {
                bad.push(format!("payload {:?} (wanted {:?})", r.payload, wp));
            }
        }
        if c.endpoint {
            let closed = f.srv.link.closed_handles.contains(&ch);
            let made = f.srv.link.conns.len() - conns_before;
            if (r.status == 0) == closed {
                bad.push(format!(
                    "the endpoint was {}",
                    if closed {
                        "closed on success"
                    } else {
                        "kept on failure"
                    }
                ));
            }
            if made != usize::from(r.status == 0) {
                bad.push(format!("{made} connections made"));
            }
        }
        if r.txid == 0 {
            bad.push("no txid".into());
        }
        if !bad.is_empty() {
            failures.push(format!("{}: {}", c.name, bad.join("; ")));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

// ---- sequences ----

#[test]
fn what_is_written_is_read_back_and_cut() {
    let mut f = Fixture::new();
    let c = f.open(f.root, "made", fl::CREATE, RW).unwrap();
    assert_eq!(f.ok(c, op::WRITE, 0, 0, b"abc").a, 3);
    assert_eq!(f.ok(c, op::WRITE, 3, 0, b"def").a, 3);
    assert_eq!(f.ok(c, op::READ, 0, 100, b"").payload, b"abcdef");
    assert_eq!(f.ok(c, op::GETSIZE, 0, 0, b"").a, 6);
    f.ok(c, op::SETSIZE, 2, 0, b"");
    assert_eq!(f.ok(c, op::READ, 0, 100, b"").payload, b"ab");
    // (a read tells the backend, once it was answered, where it went on from)
    assert_eq!(
        f.srv.backend.reads_after.last(),
        Some(&(f.srv.link.conn(c).unwrap().node, 0, 2))
    );
}

#[test]
fn a_refused_open_leaves_nothing_behind() {
    let mut f = Fixture::new();
    // CREATE|TRUNCATE without WRITE: refused after the file was made, so the file is taken away again
    assert_eq!(
        f.open(f.root, "made", fl::CREATE | fl::TRUNCATE, pr::READ),
        Err(st::BAD_REQUEST)
    );
    assert_eq!(f.open(f.root, "made", 0, pr::READ), Err(st::NOT_FOUND));
    // CREATE of a directory name asked as a file
    assert_eq!(
        f.open(f.root, "newdir", fl::CREATE | fl::DIRECTORY, pr::READ),
        Err(st::NOT_DIRECTORY)
    );
    assert_eq!(f.open(f.root, "newdir", 0, pr::READ), Err(st::NOT_FOUND));
    // an endpoint the port cannot serve: refused, and what was made for it is undone
    let bad = BAD_CHANNEL + 1;
    let r = f
        .call(f.root, op::OPEN, fl::CREATE, RW, 0, 0, b"made", Some(bad))
        .unwrap();
    assert_eq!(r.status, st::BAD_REQUEST);
    assert!(f.srv.link.closed_handles.contains(&bad));
    assert_eq!(f.open(f.root, "made", 0, pr::READ), Err(st::NOT_FOUND));
    // the connection count is as it was: nothing leaked a reference to the node
    let live = f.srv.link.conns.len();
    let c = f.open(f.root, "file", 0, pr::READ).unwrap();
    f.srv.close_conn(c);
    assert_eq!(f.srv.link.conns.len(), live);
    assert_eq!(f.srv.backend.closed_conns, 1);
}

#[test]
fn a_truncating_open_empties_the_file() {
    let mut f = Fixture::new();
    let c = f.open(f.root, "file", fl::TRUNCATE, pr::WRITE).unwrap();
    assert_eq!(f.ok(c, op::GETSIZE, 0, 0, b"").a, 0);
}

#[test]
fn a_listing_in_pages_has_every_name_once() {
    let mut f = Fixture::new();
    let all: Vec<String> = (0..300).map(|i| format!("n{i:03}")).collect();
    for n in &all {
        f.ok(f.root, op::MKDIR, 0, 0, n.as_bytes());
    }
    // the fixture's four names and 300 more, in bytewise order
    let mut want: Vec<String> = all.clone();
    want.extend(["dir", "file", "link", "ro"].map(String::from));
    want.sort();
    for (b, per_page) in [(0u64, 128usize), (258, 258 / 6)] {
        let (mut got, mut cookie) = (Vec::new(), String::new());
        loop {
            let (page, n) = f.names(f.root, &cookie, b);
            assert_eq!(n as usize, page.len(), "a is the number of entries");
            if page.is_empty() {
                break;
            }
            assert!(
                page.len() <= per_page,
                "{} entries on a page of at most {per_page}",
                page.len()
            );
            cookie = page.last().unwrap().1.clone();
            got.extend(page.into_iter().map(|(k, name)| {
                assert_eq!(
                    k,
                    if name.starts_with('n') {
                        2
                    } else if name == "link" {
                        3
                    } else if name == "dir" {
                        2
                    } else {
                        1
                    }
                );
                name
            }));
        }
        assert_eq!(got, want, "b = {b}");
    }
}

#[test]
fn attributes_are_set_read_listed_and_removed() {
    let mut f = Fixture::new();
    let c = f.file_rw;
    f.ok(
        c,
        op::ATTR_SET,
        0,
        0,
        &file::encode_attr_set(1, b"b", b"two").unwrap(),
    );
    f.ok(
        c,
        op::ATTR_SET,
        0,
        0,
        &file::encode_attr_set(1, b"a", b"one").unwrap(),
    );
    f.ok(
        c,
        op::ATTR_SET,
        0,
        0,
        &file::encode_attr_set(1, b"c", b"three").unwrap(),
    );
    let r = f.ok(c, op::ATTR_GET, 0, 0, b"b");
    assert_eq!((r.a, r.payload), (1, b"two".to_vec()));
    let names = |f: &mut Fixture, after: &[u8]| {
        let r = f.ok(f.file_rw, op::ATTR_LIST, 0, 0, after);
        (
            file::decode_names(&r.payload)
                .unwrap()
                .map(|n| n.to_vec())
                .collect::<Vec<_>>(),
            r.a,
        )
    };
    assert_eq!(
        names(&mut f, b""),
        (vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()], 0)
    );
    assert_eq!(names(&mut f, b"a"), (vec![b"b".to_vec(), b"c".to_vec()], 0));
    f.ok(c, op::ATTR_REMOVE, 0, 0, b"b");
    assert_eq!(names(&mut f, b""), (vec![b"a".to_vec(), b"c".to_vec()], 0));
    // many names: one reply holds what fits and says there is more
    let long = "x".repeat(200);
    for i in 0..400 {
        f.ok(
            c,
            op::ATTR_SET,
            0,
            0,
            &file::encode_attr_set(0, format!("{long}{i:03}").as_bytes(), b"v").unwrap(),
        );
    }
    let (first, more) = names(&mut f, b"");
    assert_eq!(more, 1);
    assert!(first.len() > 100 && first.len() < 400);
    let mut seen = first.len();
    let mut last = first.last().unwrap().clone();
    loop {
        let (page, more) = names(&mut f, &last);
        seen += page.len();
        if more == 0 {
            break;
        }
        last = page.last().unwrap().clone();
    }
    assert_eq!(seen, 402);
}

#[test]
fn a_query_finds_what_an_index_holds_and_pages() {
    let mut f = Fixture::new();
    f.ok(
        f.root,
        op::MAKE_INDEX,
        0,
        0,
        &file::encode_make_index(1, b"tag").unwrap(),
    );
    for n in ["a", "b", "c"] {
        let c = f
            .open(f.root, &format!("dir/{n}x"), fl::CREATE, RW)
            .unwrap();
        f.ok(
            c,
            op::ATTR_SET,
            0,
            0,
            &file::encode_attr_set(1, b"tag", n.as_bytes()).unwrap(),
        );
    }
    let q = file::Query {
        index: b"tag",
        term: file::QueryTerm::Range { lo: None, hi: None },
        after: None,
        max: 2,
    };
    let (b, payload) = q.encode().unwrap();
    let r = f.ok(f.root, op::QUERY, 2, b, &payload);
    let (hits, resume) = file::decode_hits(r.a, &r.payload).unwrap();
    let hits: Vec<_> = hits.map(|h| h.path.to_vec()).collect();
    assert_eq!(hits, [b"dir/ax".to_vec(), b"dir/bx".to_vec()]);
    assert_eq!(
        (r.a & file::query_reply::MORE, resume),
        (file::query_reply::MORE, None)
    );
    // an equality term finds the one
    let q = file::Query {
        index: b"tag",
        term: file::QueryTerm::Eq(b"c"),
        after: None,
        max: 10,
    };
    let (b, payload) = q.encode().unwrap();
    let r = f.ok(f.root, op::QUERY, 10, b, &payload);
    assert_eq!(r.a, 0);
    assert_eq!(file::decode_hits(r.a, &r.payload).unwrap().0.count(), 1);
}

#[test]
fn a_server_without_attributes_says_so() {
    let mut b = MemBackend::new();
    b.bare = true;
    let mut f = Fixture::with(b);
    let ns = Status::NotSupported.code();
    for (c, o, pay) in [
        (
            f.file_rw,
            op::ATTR_SET,
            file::encode_attr_set(1, b"x", b"v").unwrap().to_vec(),
        ),
        (f.file_rw, op::ATTR_GET, b"x".to_vec()),
        (f.file_rw, op::ATTR_REMOVE, b"x".to_vec()),
        (f.file_rw, op::ATTR_LIST, vec![]),
        (
            f.root,
            op::MAKE_INDEX,
            file::encode_make_index(1, b"t").unwrap().to_vec(),
        ),
    ] {
        assert_eq!(
            f.call(c, o, 0, 0, 0, 0, &pay, None).unwrap().status,
            ns,
            "op {o}"
        );
    }
    let q = file::Query {
        index: b"t",
        term: file::QueryTerm::Eq(b"x"),
        after: None,
        max: 1,
    };
    let (b, payload) = q.encode().unwrap();
    assert_eq!(
        f.call(f.root, op::QUERY, 0, 0, 1, b, &payload, None)
            .unwrap()
            .status,
        ns
    );
}

#[test]
fn a_connection_account_limits_what_is_opened_through_it() {
    let mut f = Fixture::new();
    // an account that holds two connections: its root (the ACCOUNT request's) and one more
    let ch = f.channel();
    let r = f
        .call(f.root, op::ACCOUNT, 0, pr::READ, 2, 0, b"", Some(ch))
        .unwrap();
    assert_eq!(r.status, 0);
    let acct = f.srv.link.last_key;
    let one = f.open(acct, "file", 0, pr::READ).unwrap();
    assert_eq!(f.open(acct, "file", 0, pr::READ), Err(st::QUOTA));
    // a connection that ends frees its place
    f.srv.close_conn(one);
    f.open(acct, "file", 0, pr::READ).unwrap();
    // an account may not be looser than its parent's: this one's `conns` is more than the parent has left
    let ch2 = f.channel();
    let r = f
        .call(acct, op::ACCOUNT, 0, pr::READ, 5, 0, b"", Some(ch2))
        .unwrap();
    assert_eq!(r.status, st::BAD_REQUEST);
    assert!(f.srv.link.closed_handles.contains(&ch2));
}

/// S4-SPEC section 4: `Clone` binds a fresh connection to the same node with **equal or fewer** rights. A connection with rights the
/// node itself would not grant to an `Open` (an account's root on a read-only node: its rights are nominal) is cloned with them
/// too: the shell shares a program's accounts with what it `exec`s this way, and their `/tmp` is writable through them.
#[test]
fn a_clone_of_a_read_only_directory_keeps_the_rights_of_the_connection() {
    let mut f = Fixture::new();
    f.srv.backend.fs.set_readonly(memfs::ROOT).unwrap();
    let all = pr::READ | pr::WRITE | pr::ENUMERATE | pr::CREATE;
    let ch = f.channel();
    let r = f
        .call(f.root, op::ACCOUNT, 0, all, 8, 0, b"", Some(ch))
        .unwrap();
    assert_eq!(r.status, 0);
    let acct = f.srv.link.last_key;
    let ch = f.channel();
    let r = f
        .call(acct, op::CLONE, 0, all, 0, 0, b"", Some(ch))
        .unwrap();
    assert_eq!(r.status, 0, "an equal-rights clone");
    let clone = f.srv.link.last_key;
    // what was made writable below stays so through the clone, and the node itself stays read-only
    f.open(clone, "dir/inner", 0, pr::WRITE).unwrap();
    assert_eq!(
        f.open(clone, "new", fl::CREATE, pr::WRITE),
        Err(Status::AccessDenied.code())
    );
    for (what, o, a, payload) in [
        ("mkdir", op::MKDIR, 0, &b"new"[..]),
        ("unlink", op::UNLINK, 0, b"file"),
        ("rename", op::RENAME, 4, b"filenew"),
        ("symlink", op::SYMLINK, 3, b"newfile"),
    ] {
        let r = f.call(clone, o, 0, 0, a, 0, payload, None).unwrap();
        assert_eq!(r.status, Status::AccessDenied.code(), "{what}");
    }
    // an `Open` with an empty path is a clone too
    f.open(acct, "", fl::DIRECTORY, pr::WRITE).unwrap();
    // and more rights than the connection has are refused as ever
    let ch = f.channel();
    let narrow = f
        .call(acct, op::CLONE, 0, pr::READ, 0, 0, b"", Some(ch))
        .unwrap();
    assert_eq!(narrow.status, 0);
    let narrow = f.srv.link.last_key;
    let ch = f.channel();
    let r = f
        .call(narrow, op::CLONE, 0, all, 0, 0, b"", Some(ch))
        .unwrap();
    assert_eq!(r.status, Status::AccessDenied.code());
}

#[test]
fn a_request_that_is_not_a_request() {
    let mut f = Fixture::new();
    // too short to carry its txid: the connection ends, and nothing is said
    assert_eq!(f.raw(f.root, &[1, 2], None), None);
    assert!(f.srv.link.conn(f.root).is_none());
    // too short for a request, but with a txid: answered under it
    let mut f = Fixture::new();
    let r = f.raw(f.root, &[7, 0, 0, 0, 9], None).unwrap();
    assert_eq!((r.txid, r.status), (7, st::BAD_REQUEST));
    assert!(f.srv.link.conn(f.root).is_some());
    // a length field that disagrees with the bytes, and bits no operation defines
    let mut msg = file::Request {
        txid: 5,
        op: op::GETSIZE,
        flags: 0,
        rights: 0,
        a: 0,
        b: 0,
        payload: b"",
    }
    .encode()
    .unwrap()
    .to_vec();
    msg.push(0);
    assert_eq!(
        f.raw(f.file_rw, &msg, None).unwrap().status,
        st::BAD_REQUEST
    );
    let mut msg = file::Request {
        txid: 6,
        op: op::GETSIZE,
        flags: 0,
        rights: 0,
        a: 0,
        b: 0,
        payload: b"",
    }
    .encode()
    .unwrap()
    .to_vec();
    msg[6] = 0xff;
    let r = f.raw(f.file_rw, &msg, None).unwrap();
    assert_eq!((r.txid, r.status), (6, st::BAD_REQUEST));
    // a handle that came with a request that takes none is closed
    let ch = f.channel();
    assert_eq!(
        f.call(f.file_rw, op::GETSIZE, 0, 0, 0, 0, b"", Some(ch))
            .unwrap()
            .status,
        st::BAD_REQUEST
    );
    assert!(f.srv.link.closed_handles.contains(&ch));
}

#[test]
fn a_link_in_the_middle_of_a_path_stops_the_walk() {
    let mut f = Fixture::new();
    // a link in the middle of a path stops the walk with the components consumed and the target
    let r = f
        .call(f.root, op::SYMLINK, 0, 0, 5, 0, b"lndirdir", None)
        .unwrap();
    assert_eq!(r.status, 0);
    let r = f
        .call(f.root, op::STAT, 0, 0, 0, 0, b"lndir/inner", None)
        .unwrap();
    assert_eq!(
        (r.status, r.a, r.payload),
        (st::SYMLINK, 1, b"dir".to_vec())
    );
}

// ---- a storage that misses (fsd's block cache) ----

/// What the server does with a request whose storage misses: it says nothing and changes nothing, keeps the request (and its endpoint) and stops
/// reading its connection; the backend's event for the wait finds it by its token, and it is run again.
#[test]
fn a_request_that_misses_waits_and_is_run_again_once() {
    let mut f = Fixture::new();
    f.srv.backend.miss = true;
    f.srv.backend.miss_wait = 42;
    // a mutation: nothing changes while the attempt misses
    assert_eq!(f.call(f.root, op::MKDIR, 0, 0, 0, 0, b"made", None), None);
    assert!(f.srv.backend.fs.lookup(memfs::ROOT, b"made").is_err());
    assert_eq!(f.srv.parked(), 1);
    assert!(f.srv.link.parked_keys.contains(&f.root));
    // an open: its endpoint stays open, and no connection is made
    let ch = f.channel();
    f.srv.backend.miss_wait = 43;
    let conns = f.srv.link.conns.len();
    assert_eq!(
        f.call(f.dir, op::OPEN, fl::CREATE, RW, 0, 0, b"fresh", Some(ch)),
        None
    );
    assert!(!f.srv.link.closed_handles.contains(&ch));
    assert_eq!(f.srv.link.conns.len(), conns);
    assert_eq!(f.srv.parked(), 2);
    // the storage answers the first: that request, and only it, runs again, and the connection is read again
    f.srv.backend.miss = false;
    let token = f.srv.backend.waits.remove(&42).unwrap();
    f.srv.link.replies.clear();
    f.srv.resume(token);
    assert_eq!(f.srv.link.replies.len(), 1, "one reply");
    let r = file::decode_reply(&f.srv.link.replies[0].1).unwrap();
    assert_eq!(r.status, 0);
    assert!(
        f.srv.backend.fs.lookup(memfs::ROOT, b"made").is_ok(),
        "done once"
    );
    assert!(!f.srv.link.parked_keys.contains(&f.root));
    assert_eq!(f.srv.parked(), 1);
    // a token that is spent does nothing
    f.srv.link.replies.clear();
    f.srv.resume(token);
    assert!(f.srv.link.replies.is_empty());
    // the open: run again, it makes its connection and keeps the endpoint
    let token = f.srv.backend.waits.remove(&43).unwrap();
    f.srv.resume(token);
    assert_eq!(f.srv.link.conns.len(), conns + 1);
    assert!(!f.srv.link.closed_handles.contains(&ch));
    assert_eq!(f.srv.parked(), 0);
}

#[test]
fn a_request_that_misses_again_waits_again() {
    let mut f = Fixture::new();
    f.srv.backend.miss = true;
    f.srv.backend.miss_wait = 1;
    assert_eq!(f.call(f.root, op::MKDIR, 0, 0, 0, 0, b"made", None), None);
    let token = f.srv.backend.waits.remove(&1).unwrap();
    // run again, and it misses on something else
    f.srv.backend.miss_wait = 2;
    f.srv.resume(token);
    assert_eq!(f.srv.parked(), 1);
    assert_eq!(
        f.srv.backend.waits.get(&2),
        Some(&token),
        "the same token, its new wait"
    );
    assert!(f.srv.link.parked_keys.contains(&f.root));
    f.srv.backend.miss = false;
    f.srv.link.replies.clear();
    f.srv.resume(token);
    assert_eq!(f.srv.link.replies.len(), 1);
    assert_eq!(f.srv.parked(), 0);
}

#[test]
fn a_parked_request_whose_connection_has_gone_is_dropped_with_its_endpoint() {
    let mut f = Fixture::new();
    f.srv.backend.miss = true;
    f.srv.backend.miss_wait = 1;
    let ch = f.channel();
    assert_eq!(
        f.call(f.dir, op::OPEN, 0, pr::READ, 0, 0, b"inner", Some(ch)),
        None
    );
    f.srv.close_conn(f.dir);
    f.srv.backend.miss = false;
    let token = f.srv.backend.waits.remove(&1).unwrap();
    f.srv.link.replies.clear();
    f.srv.resume(token);
    assert!(f.srv.link.replies.is_empty());
    assert!(f.srv.link.closed_handles.contains(&ch));
    assert_eq!(f.srv.parked(), 0);
}

/// A thousand requests wait, each for its own block: one completion runs one request, and what the server does to find it does not grow with
/// the thousand.
#[test]
fn one_completion_runs_one_of_a_thousand_parked_requests() {
    let mut f = Fixture::new();
    f.srv.backend.miss = true;
    for i in 0..1000u64 {
        f.srv.backend.miss_wait = i;
        assert_eq!(f.call(f.root, op::GETSIZE, 0, 0, 0, 0, b"", None), None);
    }
    assert_eq!(f.srv.parked(), 1000);
    assert_eq!(f.srv.backend.begins, 1000);
    f.srv.backend.miss = false;
    let token = f.srv.backend.waits.remove(&777).unwrap();
    f.srv.link.replies.clear();
    f.srv.resume(token);
    assert_eq!(f.srv.backend.begins, 1001, "one request run");
    assert_eq!(f.srv.link.replies.len(), 1);
    assert_eq!(f.srv.parked(), 999);
}

/// STR9: the reply of `OPEN` and `CLONE` of a regular file carries one stream when the backend has one, with the rights of the connection and the APPEND flag the open asked
/// for; a directory's, an account's and a server without streams' carry none.
#[test]
fn an_open_of_a_file_carries_its_stream() {
    let mut b = MemBackend::new();
    b.streams = true;
    let mut f = Fixture::with(b);
    let node = |f: &Fixture, c: u64| f.srv.link.conn(c).unwrap().node;
    let (c, s) = f.open_with_stream(f.root, "file", 0, pr::READ).unwrap();
    assert_eq!(s, Some(STREAM_BASE + 1));
    assert_eq!(
        f.srv.backend.stream_log[0],
        (node(&f, c), pr::READ, false),
        "READ only for a reader"
    );
    let (c, s) = f
        .open_with_stream(f.root, "file", fl::APPEND, pr::WRITE)
        .unwrap();
    assert_eq!(s, Some(STREAM_BASE + 2));
    assert_eq!(f.srv.backend.stream_log[1], (node(&f, c), pr::WRITE, true));
    // a directory carries none, and neither does a symlink's target walk's directory
    let (_, s) = f
        .open_with_stream(f.root, "dir", fl::DIRECTORY, pr::READ | pr::ENUMERATE)
        .unwrap();
    assert_eq!(s, None, "a directory has no data");
    // a clone of a file connection carries a stream of its own, with the clone's rights
    let r = {
        let ch = f.channel();
        f.call(f.file_rw, op::CLONE, 0, pr::READ, 0, 0, b"", Some(ch))
            .unwrap()
    };
    assert_eq!((r.status, r.handle), (0, Some(STREAM_BASE + 3)));
    assert_eq!(f.srv.backend.stream_log[2].1, pr::READ);
    // the root of an account is no way to a file's data
    let ch = f.channel();
    let r = f
        .call(f.file_rw, op::ACCOUNT, 0, pr::READ, 5, 0, b"", Some(ch))
        .unwrap();
    assert_eq!((r.status, r.handle), (0, None));
    assert_eq!(f.srv.backend.stream_log.len(), 3, "none was asked for");
}

/// A server that gave a stream answers `READ` and `WRITE` of its files with NOT_SUPPORTED, and one that gave none serves them (S4-SPEC section 7, 2026-12-20).
#[test]
fn a_file_with_a_stream_is_not_read_or_written_by_message() {
    let mut b = MemBackend::new();
    b.streams = true;
    let mut f = Fixture::with(b);
    let ns = Status::NotSupported.code();
    for (key, op, a, b, p) in [
        (f.file_rw, op::READ, 0, 5, &b""[..]),
        (f.file_rw, op::WRITE, 0, 0, &b"x"[..]),
    ] {
        let r = f.call(key, op, 0, 0, a, b, p, None).unwrap();
        assert_eq!(r.status, ns, "op {op}");
    }
    // the rights are still checked first, and the length and the rest stay messages
    let r = f.call(f.file_r, op::WRITE, 0, 0, 0, 0, b"x", None).unwrap();
    assert_eq!(r.status, Status::AccessDenied.code());
    assert_eq!(f.ok(f.file_rw, op::GETSIZE, 0, 0, b"").a, 11);
    let mut f = Fixture::new();
    assert_eq!(f.ok(f.file_rw, op::READ, 0, 5, b"").payload, b"hello");
}

/// A stream is asked for before the connection is made, and a refusal leaves nothing: the file an open made is gone, the endpoint closed, and no stream was kept.
#[test]
fn a_refused_stream_fails_the_open_and_undoes_what_it_made() {
    let mut b = MemBackend::new();
    b.streams = true;
    let mut f = Fixture::with(b);
    f.srv.backend.stream_refusal = Some(Status::NoMemory.code());
    assert_eq!(
        f.open(f.root, "made", fl::CREATE, RW),
        Err(Status::NoMemory.code())
    );
    assert_eq!(f.open(f.root, "made", 0, pr::READ), Err(st::NOT_FOUND));
    assert!(f.srv.backend.stream_log.is_empty());
    // an endpoint the port cannot serve: the stream that was made for it is closed again
    let bad = BAD_CHANNEL + 1;
    let r = f
        .call(f.root, op::OPEN, fl::CREATE, RW, 0, 0, b"made", Some(bad))
        .unwrap();
    assert_eq!((r.status, r.handle), (st::BAD_REQUEST, None));
    assert!(f.srv.link.closed_handles.contains(&bad));
    assert!(
        f.srv.link.closed_handles.contains(&(STREAM_BASE + 1)),
        "the stream made for a connection that was refused is closed"
    );
    assert_eq!(f.open(f.root, "made", 0, pr::READ), Err(st::NOT_FOUND));
}

/// APPEND is a flag of the stream and means writing: without WRITE the open is refused, as TRUNCATE is, and a file that was made for it is taken away.
#[test]
fn an_append_open_needs_write() {
    let mut b = MemBackend::new();
    b.streams = true;
    let mut f = Fixture::with(b);
    assert_eq!(
        f.open(f.root, "made", fl::CREATE | fl::APPEND, pr::READ),
        Err(st::BAD_REQUEST)
    );
    assert_eq!(f.open(f.root, "made", 0, pr::READ), Err(st::NOT_FOUND));
    assert!(f.srv.backend.stream_log.is_empty());
}

/// STR17: the handle an open answers is the lender's duplicate, and the connection is counted at the lender it was answered from: the write lender for a connection with WRITE,
/// the read lender for one with only READ. A directory, the root of an account and a connection with neither right are counted at none.
#[test]
fn an_open_counts_its_connection_at_the_lender_it_was_answered_from() {
    let mut b = MemBackend::new();
    b.streams = true;
    let mut f = Fixture::with(b);
    let file = f.srv.link.conn(f.file_rw).unwrap().node;
    let lent = |f: &Fixture, c: u64| f.srv.link.conn(c).unwrap().lent;
    let (r, s) = f.open_with_stream(f.root, "file", 0, pr::READ).unwrap();
    assert!(s.is_some());
    assert_eq!(lent(&f, r), Lent::Read);
    let (w, _) = f
        .open_with_stream(f.root, "file", 0, pr::READ | pr::WRITE)
        .unwrap();
    assert_eq!(lent(&f, w), Lent::Write, "WRITE wins");
    let (wo, _) = f.open_with_stream(f.root, "file", 0, pr::WRITE).unwrap();
    assert_eq!(lent(&f, wo), Lent::Write);
    assert_eq!(f.srv.backend.lent_counts(file), (1, 2));
    assert_eq!(f.srv.backend.lenders_made, 2, "one lender of each kind");
    // a clone is counted at the lender its own rights say
    let ch = f.channel();
    let r2 = f
        .call(w, op::CLONE, 0, pr::READ, 0, 0, b"", Some(ch))
        .unwrap();
    assert_eq!(r2.status, 0);
    assert!(r2.handle.is_some());
    assert_eq!(f.srv.backend.lent_counts(file), (2, 2));
    // a directory, an account's root and a file connection with no right of data are counted at none
    let (d, s) = f
        .open_with_stream(f.root, "dir", fl::DIRECTORY, pr::READ | pr::ENUMERATE)
        .unwrap();
    assert_eq!((s, lent(&f, d)), (None, Lent::None));
    let (n, s) = f.open_with_stream(f.root, "file", 0, 0).unwrap();
    assert_eq!((s, lent(&f, n)), (None, Lent::None));
    assert_eq!(f.srv.backend.lent_counts(file), (2, 2));
    // closing gives each back, and a lender is closed exactly when its count reaches 0
    f.srv.close_conn(w);
    assert_eq!(f.srv.backend.lent_counts(file), (2, 1));
    assert_eq!(f.srv.backend.lenders_closed, 0);
    f.srv.close_conn(wo);
    assert_eq!(f.srv.backend.lent_counts(file), (2, 0));
    assert_eq!(
        f.srv.backend.lenders_closed, 1,
        "the write lender went with its last connection"
    );
    f.srv.close_conn(r);
    assert_eq!(
        f.srv.backend.lenders_closed, 1,
        "the read lender has a connection left"
    );
}

/// STR17: the count of each lender over a long random run of opens, clones and closes equals a recount of the live connections, and a lender is closed exactly when its
/// count falls to 0 (the lenders made less those closed are the lenders with a count).
#[test]
fn the_lenders_counts_over_random_opens_and_closes_equal_a_recount() {
    let mut b = MemBackend::new();
    b.streams = true;
    let mut f = Fixture::with(b);
    let file = f.srv.link.conn(f.file_rw).unwrap().node;
    let other = f.srv.link.conn(f.ro).unwrap().node;
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut live: Vec<u64> = Vec::new();
    for _ in 0..3000 {
        match next() % 5 {
            0 | 1 => {
                let rights = [pr::READ, pr::WRITE, pr::READ | pr::WRITE, 0][(next() % 4) as usize];
                let name = if next() % 4 == 0 { "ro" } else { "file" };
                let rights = if name == "ro" {
                    rights & pr::READ
                } else {
                    rights
                };
                if let Ok((c, _)) = f.open_with_stream(f.root, name, 0, rights) {
                    live.push(c);
                }
            }
            2 if !live.is_empty() => {
                let from = live[(next() as usize) % live.len()];
                let conn = f.srv.link.conn(from).unwrap();
                let (have, is_dir) = (conn.rights, conn.is_dir);
                if !is_dir {
                    let rights = have & [pr::READ, pr::WRITE, pr::ALL][(next() % 3) as usize];
                    let ch = f.channel();
                    let r = f
                        .call(from, op::CLONE, 0, rights, 0, 0, b"", Some(ch))
                        .unwrap();
                    if r.status == 0 {
                        live.push(f.srv.link.last_key);
                    }
                }
            }
            _ if !live.is_empty() => {
                let i = (next() as usize) % live.len();
                f.srv.close_conn(live.swap_remove(i));
            }
            _ => {}
        }
        for node in [file, other] {
            let (mut r, mut w) = (0, 0);
            for c in &live {
                let c = f.srv.link.conn(*c).unwrap();
                if c.node == node {
                    match c.lent {
                        Lent::Read => r += 1,
                        Lent::Write => w += 1,
                        Lent::None => {}
                    }
                }
            }
            assert_eq!(f.srv.backend.lent_counts(node), (r, w), "a recount");
        }
        let counted = f
            .srv
            .backend
            .lent
            .values()
            .flat_map(|c| c.iter())
            .filter(|n| **n > 0)
            .count() as u32;
        assert_eq!(
            f.srv.backend.lenders_made - f.srv.backend.lenders_closed,
            counted,
            "a lender is closed exactly when its count reaches 0"
        );
    }
}

/// STR17: an open that is refused after the lender was counted gives it back (a connection the port cannot watch, and a lender the server cannot make), and a refusal at the
/// lender fails the open plainly with nothing made.
#[test]
fn a_refused_open_leaves_the_lenders_as_they_were() {
    let mut b = MemBackend::new();
    b.streams = true;
    let mut f = Fixture::with(b);
    let file = f.srv.link.conn(f.file_rw).unwrap().node;
    // the endpoint the port cannot serve: the lender counted for it goes back and the made lender is closed
    let bad = BAD_CHANNEL + 1;
    let r = f
        .call(
            f.root,
            op::OPEN,
            0,
            pr::READ | pr::WRITE,
            0,
            0,
            b"file",
            Some(bad),
        )
        .unwrap();
    assert_eq!((r.status, r.handle), (st::BAD_REQUEST, None));
    assert_eq!(f.srv.backend.lent_counts(file), (0, 0));
    assert_eq!(f.srv.backend.lenders_made, f.srv.backend.lenders_closed);
    // a server that cannot make its lender: a plain status, no connection, no count
    f.srv.backend.lender_refusal = Some(Status::NoMemory.code());
    assert_eq!(
        f.open(f.root, "file", 0, pr::READ),
        Err(Status::NoMemory.code())
    );
    assert_eq!(f.srv.backend.lent_counts(file), (0, 0));
    // and the next open is served
    assert!(f.open(f.root, "file", 0, pr::READ).is_ok());
    assert_eq!(f.srv.backend.lent_counts(file), (1, 0));
}

// ---- socket nodes (SKT6, OD434: S4-SPEC section 7, as amended 2026-12-20 (fourth)) ----

/// `MKSOCK` of `name` below `key`: the reply. `h` is the handle it carries (the write end of the socket's channel).
trait SockCalls {
    fn mksock(&mut self, key: u64, name: &str, kind: (u64, u8, u8), h: u64) -> Rep;
    fn connsock(&mut self, key: u64, path: &str) -> Rep;
}

impl SockCalls for Fixture {
    fn mksock(&mut self, key: u64, name: &str, (mode, ty, sf): (u64, u8, u8), h: u64) -> Rep {
        self.call(
            key,
            op::MKSOCK,
            0,
            0,
            mode,
            file::sock::operand(ty, sf),
            name.as_bytes(),
            Some(h),
        )
        .expect("a reply")
    }

    fn connsock(&mut self, key: u64, path: &str) -> Rep {
        self.call(key, op::CONNSOCK, 0, 0, 0, 0, path.as_bytes(), None)
            .expect("a reply")
    }
}

/// How many times `h` was closed by the server.
fn closes(f: &Fixture, h: u64) -> usize {
    f.srv.link.close_log.iter().filter(|c| **c == h).count()
}

#[test]
fn a_socket_node_is_made_listed_stat_and_reached_but_not_opened() {
    let mut f = Fixture::new();
    let h = f.channel();
    let r = f.mksock(f.dir, "s", (0o640, file::sock::STREAM, 0), h);
    assert_eq!(r.status, 0, "{r:?}");
    assert_eq!(closes(&f, h), 0, "the server keeps the handle");
    assert_eq!(f.srv.backend.fs.socket_count(), 1);
    // a stat gives the kind, the mode the bind asked for, and no size
    let r = f
        .call(f.root, op::STAT, 0, 0, 0, 0, b"dir/s", None)
        .unwrap();
    assert_eq!(r.status, 0);
    let s = file::StatInfo::decode(r.a, &r.payload).unwrap();
    assert_eq!((s.kind, s.mode, s.size), (file::KIND_SOCKET, 0o640, 0));
    // the listing says so too
    let (names, _) = f.names(f.dir, "", 0);
    assert!(names.contains(&(4, "s".to_string())), "{names:?}");
    // a connect answers the type and a duplicate, never the node's own handle, and the server still holds its own
    let r = f.connsock(f.root, "dir/s");
    assert_eq!((r.status, r.a), (0, u64::from(file::sock::STREAM)));
    let d = r.handle.expect("a duplicate");
    assert_ne!(d, h);
    assert_eq!(f.srv.backend.dup_of.get(&d), Some(&h));
    assert_eq!(closes(&f, h), 0);
    // an open is refused with its own status, and the endpoint it carried is closed; a create-exclusive finds the name taken
    for oflags in [0, fl::CREATE, fl::CREATE | fl::EXCLUSIVE] {
        let ch = f.channel();
        let r = f
            .call(
                f.root,
                op::OPEN,
                oflags,
                pr::READ | pr::WRITE,
                0,
                0,
                b"dir/s",
                Some(ch),
            )
            .unwrap();
        let want = if oflags & fl::EXCLUSIVE != 0 {
            st::EXISTS
        } else {
            st::IS_SOCKET
        };
        assert_eq!(r.status, want, "open with flags {oflags}");
        assert!(f.srv.link.closed_handles.contains(&ch));
    }
    // the name is taken for a second bind, which leaves the first node and its handle alone, and closes the endpoint it carried
    let h2 = f.channel();
    let r = f.mksock(f.dir, "s", (0o600, file::sock::DATAGRAM, 0), h2);
    assert_eq!(r.status, st::EXISTS);
    assert_eq!(
        closes(&f, h2),
        1,
        "a refused bind's handle is closed once, by the handler"
    );
    assert_eq!(closes(&f, h), 0);
    assert_eq!(f.srv.backend.fs.socket_count(), 1);
    // a socket of another type
    for (name, ty) in [("d", file::sock::DATAGRAM), ("q", file::sock::SEQPACKET)] {
        let hh = f.channel();
        assert_eq!(f.mksock(f.dir, name, (0o666, ty, 0), hh).status, 0);
        let r = f.connsock(f.root, &format!("dir/{name}"));
        assert_eq!((r.status, r.a), (0, u64::from(ty)));
    }
}

/// SKT6: `chmod` and `chown` reach a socket node through an `OPEN` with `OPEN_NODE`, which answers attribute and stat operations and nothing of data.
#[test]
fn a_socket_node_is_opened_for_its_attributes_and_nothing_else() {
    let mut f = Fixture::new();
    let h = f.channel();
    assert_eq!(
        f.mksock(f.dir, "s", (0o640, file::sock::STREAM, 0), h)
            .status,
        0
    );
    let open = |f: &mut Fixture, flags: u16, rights: u32, b: u64| {
        let ch = f.channel();
        let r = f
            .call(f.root, op::OPEN, flags, rights, 0, b, b"dir/s", Some(ch))
            .unwrap();
        (r, ch)
    };
    // without the bit it is IS_SOCKET, as before
    let (r, _) = open(&mut f, 0, pr::READ | pr::WRITE, 0);
    assert_eq!(r.status, st::IS_SOCKET);
    // with it: a connection, which sets the mode, and a stat shows it
    let (r, ch) = open(&mut f, 0, pr::READ | pr::WRITE, file::OPEN_NODE);
    assert_eq!(r.status, 0, "{r:?}");
    assert!(!f.srv.link.closed_handles.contains(&ch));
    let key = f.srv.link.last_key;
    let mode = 0o600u64.to_le_bytes();
    let payload = file::encode_attr_set(2, file::ATTR_POSIX_MODE, &mode).unwrap();
    let r = f
        .call(key, op::ATTR_SET, 0, 0, 0, 0, &payload, None)
        .unwrap();
    assert_eq!(r.status, 0, "{r:?}");
    let r = f
        .call(f.root, op::STAT, 0, 0, 0, 0, b"dir/s", None)
        .unwrap();
    let s = file::StatInfo::decode(r.a, &r.payload).unwrap();
    assert_eq!((s.kind, s.mode), (file::KIND_SOCKET, 0o600));
    // nothing but the attribute and stat operations goes through it: BAD_REQUEST, whatever the backend would say
    for o in [
        op::READ,
        op::WRITE,
        op::SETSIZE,
        op::GETSIZE,
        op::MAKE_ROOM,
        op::LOCK,
    ] {
        let r = f.call(key, o, 0, 0, 0, 16, &[], None).unwrap();
        assert_eq!(
            r.status,
            st::BAD_REQUEST,
            "op {o} on a node-only connection"
        );
    }
    for o in [op::CLONE, op::LOCK_OWNER] {
        let ch = f.channel();
        let r = f.call(key, o, 0, pr::READ, 0, 0, &[], Some(ch)).unwrap();
        assert_eq!(
            r.status,
            st::BAD_REQUEST,
            "op {o} on a node-only connection"
        );
        assert!(f.srv.link.closed_handles.contains(&ch));
    }
    let r = f.call(key, op::FSTAT, 0, 0, 0, 0, &[], None).unwrap();
    assert_eq!(r.status, 0, "fstat is allowed: {r:?}");
    // a flag that means data is refused before a connection is made
    for oflags in [fl::TRUNCATE, fl::APPEND, fl::DIRECTORY] {
        let (r, ch) = open(&mut f, oflags, pr::WRITE, file::OPEN_NODE);
        assert_eq!(r.status, st::BAD_REQUEST, "flags {oflags}");
        assert!(f.srv.link.closed_handles.contains(&ch));
    }
    // the right to create or enumerate is not one a node has
    let (r, ch) = open(&mut f, 0, pr::READ | pr::CREATE, file::OPEN_NODE);
    assert_eq!(r.status, st::BAD_REQUEST);
    assert!(f.srv.link.closed_handles.contains(&ch));
    assert_eq!(closes(&f, h), 0, "the node still holds its handle");
}

#[test]
fn a_removed_socket_node_closes_its_handle_once() {
    let mut f = Fixture::new();
    let (a, b, c) = (f.channel(), f.channel(), f.channel());
    for (n, h) in [("a", a), ("b", b), ("c", c)] {
        assert_eq!(
            f.mksock(f.dir, n, (0o600, file::sock::STREAM, 0), h).status,
            0
        );
    }
    // unlink: the handle goes, once, and the name is free (and a connect to it finds nothing)
    assert_eq!(
        f.call(f.dir, op::UNLINK, 0, 0, 0, 0, b"a", None)
            .unwrap()
            .status,
        0
    );
    assert_eq!((closes(&f, a), closes(&f, b), closes(&f, c)), (1, 0, 0));
    assert_eq!(f.connsock(f.root, "dir/a").status, st::NOT_FOUND);
    assert_eq!(f.srv.backend.fs.socket_count(), 2);
    // a rename keeps the node and its handle ...
    let r = f.call(f.dir, op::RENAME, 0, 0, 1, 0, b"bz", None).unwrap();
    assert_eq!(r.status, 0);
    assert_eq!(closes(&f, b), 0);
    assert_eq!(f.connsock(f.root, "dir/z").status, 0);
    // ... and one that replaces a socket closes the replaced one's handle
    let r = f.call(f.dir, op::RENAME, 0, 0, 1, 0, b"zc", None).unwrap();
    assert_eq!(r.status, 0);
    assert_eq!(
        closes(&f, b),
        0,
        "the node that moved onto the name keeps its handle"
    );
    assert_eq!(closes(&f, c), 1, "a socket replaced by a rename is gone");
    assert_eq!(f.srv.backend.fs.socket_count(), 1);
    assert_eq!(
        f.srv.link.close_log.len(),
        f.srv.link.closed_handles.len(),
        "no handle was closed twice"
    );
}

#[test]
fn every_right_of_a_socket_node_is_refused_in_turn() {
    let mut f = Fixture::new();
    // (a directory connection for each right, without that right alone)
    let all = pr::READ | pr::WRITE | pr::ENUMERATE | pr::CREATE;
    let no_create = f
        .open(f.root, "dir", fl::DIRECTORY, all & !pr::CREATE)
        .unwrap();
    let no_write = f
        .open(f.root, "dir", fl::DIRECTORY, all & !pr::WRITE)
        .unwrap();
    let h = f.channel();
    // a bind needs CREATE: DirR (READ) and the connection without it are refused, the handle closed, no node made
    for key in [f.dir_r, no_create] {
        let h = f.channel();
        let r = f.mksock(key, "s", (0o600, file::sock::STREAM, 0), h);
        assert_eq!(r.status, Status::AccessDenied.code(), "no CREATE");
        assert_eq!(closes(&f, h), 1);
    }
    assert_eq!(f.srv.backend.fs.socket_count(), 0);
    // WRITE is not what a bind needs (a directory with CREATE alone may make a socket, as a file)
    assert_eq!(
        f.mksock(no_write, "s", (0o600, file::sock::STREAM, 0), h)
            .status,
        0
    );
    // a connect needs WRITE, as an open for writing does
    assert_eq!(
        f.connsock(no_write, "s").status,
        Status::AccessDenied.code()
    );
    assert_eq!(f.connsock(f.dir_r, "s").status, Status::AccessDenied.code());
    assert_eq!(f.connsock(f.dir, "s").status, 0);
    // a connection on a file takes neither (the operations are a directory's)
    let h = f.channel();
    let r = f.mksock(f.file_rw, "s", (0o600, file::sock::STREAM, 0), h);
    assert_eq!(r.status, st::NOT_DIRECTORY);
    assert_eq!(closes(&f, h), 1);
    assert_eq!(f.connsock(f.file_rw, "s").status, st::NOT_DIRECTORY);
}

#[test]
fn a_bind_and_a_connect_that_are_malformed_are_refused() {
    let mut f = Fixture::new();
    // the type, the flags, the mode and the name; each refusal closes the handle and makes nothing
    let bad_operands: [(u64, u64); 5] = [
        (0o600, 0),                               // no type
        (0o600, 4),                               // a type nobody defines
        (0o600, 1 | 2 << 8),                      // a flag nobody defines
        (0o600, 1 | 1 << 16),                     // bits above the two bytes
        (0o10000, u64::from(file::sock::STREAM)), // a mode with bits that are no permission
    ];
    for (a, b) in bad_operands {
        let h = f.channel();
        let r = f
            .call(f.dir, op::MKSOCK, 0, 0, a, b, b"s", Some(h))
            .unwrap();
        assert_eq!(r.status, st::BAD_REQUEST, "{a:#o} {b:#x}");
        assert_eq!(closes(&f, h), 1);
    }
    for name in ["", "a/b", "..", "a\0b"] {
        let h = f.channel();
        let r = f.mksock(f.dir, name, (0o600, file::sock::STREAM, 0), h);
        assert_ne!(r.status, 0, "{name:?}");
        assert_eq!(closes(&f, h), 1);
    }
    // a bind with no handle, and a connect with one, are not requests
    let r = f
        .call(f.dir, op::MKSOCK, 0, 0, 0o600, 1, b"s", None)
        .unwrap();
    assert_eq!(r.status, st::BAD_REQUEST);
    let h = f.channel();
    let r = f
        .call(f.dir, op::CONNSOCK, 0, 0, 0, 0, b"inner", Some(h))
        .unwrap();
    assert_eq!(r.status, st::BAD_REQUEST);
    assert_eq!(closes(&f, h), 1);
    assert_eq!(f.srv.backend.fs.socket_count(), 0);
    // a connect to what is not a socket: a file is a bad request, a directory a directory, a name that is not there is not found
    assert_eq!(f.connsock(f.root, "dir/inner").status, st::BAD_REQUEST);
    assert_eq!(f.connsock(f.root, "dir").status, st::IS_DIRECTORY);
    assert_eq!(f.connsock(f.root, "nothing").status, st::NOT_FOUND);
    assert_eq!(f.connsock(f.root, "").status, st::BAD_REQUEST);
}

#[test]
fn a_link_on_the_path_of_a_connect_stops_the_walk_as_for_a_stat() {
    let mut f = Fixture::new();
    let h = f.channel();
    assert_eq!(
        f.mksock(f.dir, "s", (0o600, file::sock::STREAM, 0), h)
            .status,
        0
    );
    // a link to the socket, and a link to its directory: the client follows them, the server stops the walk with the target
    let r = f
        .call(f.root, op::SYMLINK, 0, 0, 2, 0, b"lkdir/s", None)
        .unwrap();
    assert_eq!(r.status, 0);
    let r = f
        .call(f.root, op::SYMLINK, 0, 0, 3, 0, b"lkddir", None)
        .unwrap();
    assert_eq!(r.status, 0);
    let r = f.connsock(f.root, "lk");
    assert_eq!(
        (r.status, r.a, r.payload),
        (st::SYMLINK, 1, b"dir/s".to_vec())
    );
    assert_eq!(r.handle, None);
    let r = f.connsock(f.root, "lkd/s");
    assert_eq!(
        (r.status, r.a, r.payload),
        (st::SYMLINK, 1, b"dir".to_vec())
    );
}

#[test]
fn a_server_that_cannot_hold_a_channel_refuses_a_bind() {
    let mut b = MemBackend::new();
    b.no_sockets = true;
    let mut f = Fixture::with(b);
    let h = f.channel();
    let r = f.mksock(f.dir, "s", (0o600, file::sock::STREAM, 0), h);
    assert_eq!(r.status, Status::NotSupported.code());
    assert_eq!(
        closes(&f, h),
        1,
        "the handle stays the caller's: the handler closes it"
    );
    assert_eq!(f.srv.backend.fs.socket_count(), 0);
}

#[test]
fn the_account_that_made_a_socket_node_pays_for_it_and_its_handle() {
    // (the fixture's six nodes in the room of nine: three sockets fit, the fourth is the quota's)
    let mut b = MemBackend::new();
    b.fs = memfs::Fs::new(memfs::Limits {
        max_nodes: 9,
        ..memfs::Limits::default()
    })
    .unwrap();
    let mut f = Fixture::with(b);
    let live = f.srv.backend.fs.node_count();
    let mut made = Vec::new();
    for i in 0.. {
        let h = f.channel();
        let r = f.mksock(f.dir, &format!("s{i}"), (0o600, file::sock::STREAM, 0), h);
        if r.status != 0 {
            assert_eq!(r.status, st::QUOTA);
            assert_eq!(
                closes(&f, h),
                1,
                "a refused bind's handle is the handler's to close"
            );
            break;
        }
        made.push(h);
        assert!(i < 100, "the limit never came");
    }
    assert_eq!(made.len(), 9 - live);
    // taking the nodes away gives the room back, and every handle was closed once
    for i in 0..made.len() {
        let name = format!("s{i}");
        assert_eq!(
            f.call(f.dir, op::UNLINK, 0, 0, 0, 0, name.as_bytes(), None)
                .unwrap()
                .status,
            0
        );
    }
    assert!(made.iter().all(|h| closes(&f, *h) == 1));
    assert_eq!(f.srv.backend.fs.node_count(), live);
    let h = f.channel();
    assert_eq!(
        f.mksock(f.dir, "again", (0o600, file::sock::STREAM, 0), h)
            .status,
        0
    );
}

/// The node a connection is to be on cannot be held (the disk failed, say): the open answers what failed, not that the request was bad.
#[test]
fn an_open_whose_node_cannot_be_held_answers_why() {
    let mut f = Fixture::new();
    f.srv.backend.hold_refusal = Some(-114);
    let root = f.root;
    assert_eq!(f.open(root, "file", 0, pr::READ), Err(-114));
}
