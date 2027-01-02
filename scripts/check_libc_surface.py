#!/usr/bin/env python3
"""The C library's surface, audited before it is listed (DL6, slice 6B).

Checks the built `oslibc` rlib against `libc/include/`:

* every symbol the library exports (global, default visibility, not a Rust name) is declared in a header, or is named in
  `libos/symbols.txt` at `LIBOS_PRIVATE` (a test hook, no interface) or in `libos/local.txt` (kept local by `libos.so`'s version script);
* every function and object a header declares is exported, or is named in `libc/declared-only.txt` (declared for sources to compile, not provided);
* neither list holds a name that no longer belongs in it;
* the layouts programs compile in (`LAYOUTS` below) are written out as compile-time assertions, on the Rust types (`libc/src/layout.rs`) and on
  the headers (`libc/tests/c/layout.c`, part of `ctest`); the files must be as `--write-layout` writes them, so a changed layout is a changed line.

`check_libc_surface.py [USER_BUILD_DIR]` (default `target/user/riscv64gc-unknown-riscv-os/debug`, built by `scripts/user_cargo.sh build`),
`--write-layout` after a change of a layout, `--self-test` (no build and no compiler: planted faults must be reported).
"""
import glob
import json
import os
import re
import shutil
import struct
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
INCLUDE = os.path.join(ROOT, "libc", "include")
SYMBOLS = os.path.join(ROOT, "libos", "symbols.txt")
LOCAL = os.path.join(ROOT, "libos", "local.txt")
DECLARED_ONLY = os.path.join(ROOT, "libc", "declared-only.txt")
LAYOUT_RS = os.path.join(ROOT, "libc", "src", "layout.rs")
LAYOUT_C = os.path.join(ROOT, "libc", "tests", "c", "layout.c")
DEFAULT_BUILD = os.path.join(ROOT, "target", "user", "riscv64gc-unknown-riscv-os", "debug")

# ---------------------------------------------------------------------------------------------- the layouts


def record(ctype, rtype, fields):
    """A struct both sides define: its size, alignment and each field's offset and size. `fields` is `c` or `c:rust` names; `~` after one leaves
    the size out (the Rust field stands for more than the header's)."""
    facts = [(f"sizeof({ctype})", f"core::mem::size_of::<{rtype}>()"), (f"_Alignof({ctype})", f"core::mem::align_of::<{rtype}>()")]
    for f in fields.split():
        c, _, r = f.rstrip("~").partition(":")
        r = r or c
        facts.append((f"__builtin_offsetof({ctype}, {c})", f"core::mem::offset_of!({rtype}, {r})"))
        if not f.endswith("~"):
            facts.append((f"sizeof((({ctype} *)0)->{c})", f"field_size(|x: &{rtype}| &x.{r})"))
    return facts


def const(cexpr, rexpr):
    """A number the Rust side keeps as a constant, or writes by: `rexpr` is the constant, or the literal the code uses."""
    return [(cexpr, str(rexpr))]


def by_offset(ctype, size, **fields):
    """A struct the library reads or writes by raw offset: the numbers here are the ones the code uses, and the header must give them."""
    return const(f"sizeof({ctype})", size) + [f for c, at in fields.items() for f in const(f"__builtin_offsetof({ctype}, {c})", at)]


HEADERS = (
    "dlfcn.h dirent.h getopt.h glob.h grp.h locale.h netdb.h poll.h pthread.h pwd.h regex.h sched.h search.h semaphore.h setjmp.h signal.h "
    "sys/epoll.h sys/ioctl.h sys/select.h sys/signalfd.h sys/socket.h sys/stat.h sys/time.h sys/times.h sys/uio.h termios.h time.h "
    "ucontext.h wchar.h fcntl.h netinet/in.h spawn.h sys/resource.h sys/un.h sys/utsname.h"
).split()

LAYOUTS = [
    record("Dl_info", "crate::dlfcn::DlInfo", "dli_fname:fname dli_fbase:fbase dli_sname:sname dli_saddr:saddr"),
    # signals
    record("struct sigaction", "crate::sig::SigAction", "sa_handler:handler sa_mask:mask sa_flags:flags"),
    # (the signal frame, `sigframe`, and `waitid` write these by offset)
    const("__builtin_offsetof(siginfo_t, si_addr)", 16),
    const("__builtin_offsetof(siginfo_t, si_status)", 24),
    const("__builtin_offsetof(ucontext_t, uc_mcontext.__fpregs.__d.__fcsr)", "sigframe::UC_FPREGS + sigframe::FP_FCSR"),
    # (`ssi_ptr`, written inside `Siginfo::rest`)
    const("__builtin_offsetof(struct signalfd_siginfo, ssi_ptr)", 48),
    record("siginfo_t", "crate::sig::SigInfo", "si_signo si_errno si_code si_pid si_uid si_value"),
    const("sizeof(siginfo_t)", "sigframe::SIGINFO_SIZE"),
    record("stack_t", "crate::sig::StackT", "ss_sp:sp ss_flags:flags ss_size:size"),
    record("struct sigevent", "crate::ptimer::SigEvent", "sigev_value:value sigev_signo:signo sigev_notify:notify sigev_notify_thread_id:un~"),
    const("sizeof(ucontext_t)", "sigframe::UC_SIZE"),
    const("__builtin_offsetof(ucontext_t, uc_flags)", "sigframe::UC_FLAGS"),
    const("__builtin_offsetof(ucontext_t, uc_link)", "sigframe::UC_LINK"),
    const("__builtin_offsetof(ucontext_t, uc_stack)", "sigframe::UC_STACK"),
    const("__builtin_offsetof(ucontext_t, uc_sigmask)", "sigframe::UC_SIGMASK"),
    const("__builtin_offsetof(ucontext_t, uc_mcontext)", "sigframe::UC_MCONTEXT"),
    const("__builtin_offsetof(ucontext_t, uc_mcontext.__gregs)", "sigframe::UC_REGS"),
    const("__builtin_offsetof(ucontext_t, uc_mcontext.__fpregs)", "sigframe::UC_FPREGS"),
    const("sizeof(mcontext_t)", "sigframe::UC_SIZE - sigframe::UC_MCONTEXT"),
    record("struct signalfd_siginfo", "crate::fdkinds::Siginfo",
           "ssi_signo:signo ssi_errno:errno ssi_code:code ssi_pid:pid ssi_uid:uid ssi_fd:fd ssi_tid:tid ssi_band:band "
           "ssi_overrun:overrun ssi_trapno:trapno ssi_status:status ssi_int:rest~"),
    const("sizeof(jmp_buf)", "core::mem::size_of::<crate::setjmp::JmpBuf>()"),
    # sockets and readiness
    record("struct msghdr", "crate::msg::MsgHdr", "msg_name msg_namelen msg_iov msg_iovlen msg_control msg_controllen msg_flags"),
    record("struct mmsghdr", "crate::msg::MMsgHdr", "msg_hdr msg_len"),
    record("struct iovec", "crate::search::IoVec", "iov_base:base iov_len:len"),
    record("struct addrinfo", "crate::netdb::AddrInfo",
           "ai_flags ai_family ai_socktype ai_protocol ai_addrlen ai_addr ai_canonname ai_next"),
    record("fd_set", "crate::poll::FdSet", "fds_bits:bits"),
    record("struct pollfd", "crate::poll::PollFd", "fd events revents"),
    record("struct epoll_event", "crate::poll::EpollEvent", "events data"),
    # files
    record("struct stat", "crate::fd::Stat",
           "st_dev st_ino st_mode st_nlink st_uid st_gid st_rdev st_size st_blksize st_blocks st_atim st_mtim st_ctim"),
    record("struct dirent", "crate::compat::Dirent", "d_ino d_off d_reclen d_type d_name"),
    record("glob_t", "crate::glob::Glob", "gl_pathc gl_pathv gl_offs gl_flags"),
    record("struct termios", "crate::term::Termios", "c_iflag c_oflag c_cflag c_lflag c_line c_cc c_ispeed c_ospeed"),
    record("struct winsize", "crate::term::Winsize", "ws_row ws_col ws_xpixel ws_ypixel"),
    # time
    record("struct timespec", "crate::fd::Timespec", "tv_sec tv_nsec"),
    record("struct timespec", "crate::thread::Timespec", "tv_sec tv_nsec"),
    record("struct timespec", "crate::wallclock::Timespec", "tv_sec:sec tv_nsec:nsec"),
    record("struct timespec", "crate::fdkinds::Timespec", "tv_sec:sec tv_nsec:nsec"),
    record("struct itimerspec", "crate::fdkinds::Itimerspec", "it_interval:interval it_value:value"),
    record("struct itimerspec", "crate::ptimer::Itimerspec", "it_interval:interval it_value:value"),
    record("struct timeval", "crate::ptimer::Timeval", "tv_sec:sec tv_usec:usec"),
    record("struct itimerval", "crate::ptimer::Itimerval", "it_interval:interval it_value:value"),
    record("struct tm", "crate::time::Tm", "tm_sec:sec tm_min:min tm_hour:hour tm_mday:mday tm_mon:mon tm_year:year tm_wday:wday "
           "tm_yday:yday tm_isdst:isdst tm_gmtoff:gmtoff tm_zone:zone"),
    record("struct tms", "crate::compat::Tms", "tms_utime:utime tms_stime:stime tms_cutime:cutime tms_cstime:cstime"),
    # threads
    record("pthread_attr_t", "crate::thread::Attr",
           "stacksize detached inheritsched:inherit schedpolicy:policy schedpriority:priority stackaddr"),
    record("pthread_mutex_t", "crate::thread::Mutex_", "state kind count owner"),
    record("pthread_mutexattr_t", "crate::thread::MutexAttr", "kind"),
    record("pthread_cond_t", "crate::thread::Cond", "seq state mutex"),
    record("pthread_barrier_t", "crate::psync::Barrier", "in_use lock arrived count gen flags reserved"),
    record("pthread_barrierattr_t", "crate::psync::PsAttr", "pshared"),
    record("pthread_rwlock_t", "crate::psync::RwLock", "word flags writer"),
    record("pthread_rwlockattr_t", "crate::psync::PsAttr", "pshared"),
    record("sem_t", "crate::psync::Sem", "word flags magic reserved"),
    record("struct __os_cleanup", "crate::cancel::Cleanup", "__next:next __routine:routine __arg:arg"),
    record("struct sched_param", "crate::sched::SchedParam", "sched_priority"),
    # the rest
    record("struct option", "crate::compat::COption", "name has_arg flag val"),
    record("regex_t", "crate::compat::RegexT", "re_nsub __priv:private"),
    record("regmatch_t", "crate::compat::RegMatch", "rm_so rm_eo"),
    record("struct passwd", "crate::compat::Passwd", "pw_name pw_passwd pw_uid pw_gid pw_gecos pw_dir pw_shell"),
    record("struct group", "crate::compat::Group", "gr_name gr_passwd gr_gid gr_mem"),
    record("struct lconv", "crate::misc::Lconv", "decimal_point thousands_sep grouping"),
    record("ENTRY", "crate::search::Entry", "key data"),
    record("mbstate_t", "crate::wchar::MbState", "__b:bytes __n:len"),
    record("posix_spawn_file_actions_t", "crate::spawn::FileActions", "__actions:list"),
    # read or written by raw offset (`fd/locks.rs`, `unixshim::rights`, `compat.rs`, `socket.rs`)
    by_offset("struct flock", 32, l_type=0, l_whence=2, l_start=8, l_len=16, l_pid=24),
    by_offset("struct cmsghdr", "unixshim::rights::CMSG_HDR", cmsg_len=0, cmsg_level=8, cmsg_type=12),
    by_offset("struct ucred", "unixshim::rights::UCRED", pid=0, uid=4, gid=8),
    by_offset("struct rusage", 144, ru_utime=0, ru_stime=16),
    by_offset("struct utsname", 6 * 65, sysname=0, nodename=65, release=2 * 65, version=3 * 65, machine=4 * 65, domainname=5 * 65),
    by_offset("struct rlimit", 16, rlim_cur=0, rlim_max=8),
    by_offset("struct linger", 8, l_onoff=0, l_linger=4),
    by_offset("cpu_set_t", 16 * 8, __bits=0),
    by_offset("struct sockaddr", 16, sa_family=0, sa_data=2),
    by_offset("struct sockaddr_in", 16, sin_family=0, sin_port=2, sin_addr=4),
    by_offset("struct sockaddr_un", 110, sun_family=0, sun_path=2),
    by_offset("struct in_addr", 4, s_addr=0),
]


# Records of the headers that no layout above names, and why that is right.
UNCHECKED = {
    "union sigval": "a union of an int and a pointer; its place in `sigevent` and `siginfo_t` is checked",
    "epoll_data_t": "a union; its place in `epoll_event` is checked",
    "union __riscv_mc_fp_state": "checked through `ucontext_t`",
    "struct sigcontext": "checked as `mcontext_t`",
    "struct ucontext_t": "checked as `ucontext_t`",
    "siginfo_t": "checked above",
    "max_align_t": "a type for alignment; the library reads none",
    "union epoll_data": "as `epoll_data_t`",
    "struct entry": "checked as `ENTRY`",
    "struct _thrd_arg": "`threads.h`'s own, made and read by its inline functions in the program",
    "posix_spawnattr_t": "the library does not look at it",
    "struct hostent": "the calls that give one are not provided (libc/declared-only.txt)",
    "struct servent": "the calls that give one are not provided (libc/declared-only.txt)",
    "struct mntent": "the library never fills one: `getmntent` ends at once",
    "struct statvfs": "the library never fills one: `statvfs` is `ENOSYS`",
    "struct utimbuf": "the library does not read one: `utime` is `ENOSYS`",
    "struct timezone": "the library ignores it",
}


def unlisted(records):
    """The records of the headers that no layout names: a struct added to a header is audited or says why not."""
    named = {c for c, _ in facts() for c in re.findall(r"\(\(?\(?((?:struct |union )?\w+)", c)}
    return [f"the header's `{r}` has no layout in LAYOUTS (nor a reason in UNCHECKED)" for r in sorted(records - named - set(UNCHECKED))]


def facts():
    return [f for group in LAYOUTS for f in group]


def render(values):
    """The two generated files, from the numbers the headers give for each fact."""
    rs = [
        "//! Generated by `scripts/check_libc_surface.py --write-layout` from the headers' layouts: do not edit. The types C programs compile in, held to",
        "//! `libc/include` (DL6): `libc/tests/c/layout.c` asserts the same numbers of the headers. A changed line here is a changed ABI.",
        "",
        "const fn field_size<T, F>(_: fn(&T) -> &F) -> usize {",
        "    core::mem::size_of::<F>()",
        "}",
        "",
        "#[rustfmt::skip]",
        "// (a number the code writes by is asserted against itself until the header says otherwise)",
        "#[allow(clippy::assertions_on_constants, clippy::eq_op)]",
        "const _: () = {",
    ]
    c = [
        "/* Generated by scripts/check_libc_surface.py --write-layout: do not edit. libc/src/layout.rs asserts the same numbers of the Rust types. */",
        "#define _GNU_SOURCE",
    ]
    c += [f"#include <{h}>" for h in HEADERS]
    for (cexpr, rexpr), v in zip(facts(), values):
        rs.append(f"    assert!({rexpr} == {v});")
        c.append(f'_Static_assert({cexpr} == {v}, "{cexpr}");')
    rs.append("};")
    return "\n".join(rs) + "\n", "\n".join(c) + "\n"


# ---------------------------------------------------------------------------------------------- the compiler


def find_clang():
    for c in [os.environ.get("CC_RISCV"), "/opt/homebrew/opt/llvm/bin/clang", "clang", "/usr/local/opt/llvm/bin/clang"]:
        if not c or not shutil.which(c):
            continue
        out = subprocess.run([c, "--print-targets"], capture_output=True, text=True).stdout
        if "riscv64" in out:
            return c
    sys.exit("check_libc_surface: no clang with a riscv64 target (set CC_RISCV)")


def clang(args, source):
    cmd = [find_clang(), "--target=riscv64-unknown-elf", "-mabi=lp64d", "-ffreestanding", "-nostdlibinc", f"-I{INCLUDE}", "-x", "c"]
    r = subprocess.run(cmd + args + ["-"], input=source, capture_output=True, text=True)
    if r.returncode != 0:
        sys.exit(f"check_libc_surface: clang failed:\n{r.stderr[-4000:]}")
    return r.stdout


def header_values():
    source = "#define _GNU_SOURCE\n" + "".join(f"#include <{h}>\n" for h in HEADERS)
    source += "".join(f"const long long fact_{i} = {c};\n" for i, (c, _) in enumerate(facts()))
    out = clang(["-S", "-emit-llvm", "-o", "-"], source)
    got = {int(i): int(v) for i, v in re.findall(r"^@fact_(\d+) = .*\bconstant i64 (\d+)", out, re.M)}
    if sorted(got) != list(range(len(facts()))):
        sys.exit("check_libc_surface: clang did not give every layout's number")
    return [got[i] for i in range(len(facts()))]


def mentions(node, ids):
    """Every id among `ids` that `node`'s tree refers to."""
    if isinstance(node, dict):
        if node.get("id") in ids:
            yield node["id"]
        for v in node.values():
            yield from mentions(v, ids)
    elif isinstance(node, list):
        for v in node:
            yield from mentions(v, ids)


def declarations():
    """What the headers declare and do not define (name to `func` or `object`), and the records they define."""
    headers = sorted(os.path.relpath(p, INCLUDE) for p in glob.glob(os.path.join(INCLUDE, "**", "*.h"), recursive=True))
    source = "#define _GNU_SOURCE\n" + "".join(f"#include <{h}>\n" for h in headers)
    tree = json.loads(clang(["-fsyntax-only", "-Xclang", "-ast-dump=json"], source))
    seen, records, unnamed = {}, set(), set()
    for n in tree["inner"]:
        kind = n.get("kind")
        if n.get("isImplicit"):
            continue
        if kind == "RecordDecl" and n.get("completeDefinition"):
            if n.get("name"):
                records.add(f"{n['tagUsed']} {n['name']}")
            else:
                unnamed.add(n["id"])
        elif kind == "TypedefDecl":
            # (`typedef struct {...} x;` is known by the typedef's name)
            for found in list(mentions(n.get("inner", []), unnamed)):
                unnamed.discard(found)
                records.add(n["name"])
        elif kind in ("FunctionDecl", "VarDecl"):
            local = n.get("storageClass") == "static" or any(c.get("kind") == "CompoundStmt" for c in n.get("inner", []))
            what = "func" if kind == "FunctionDecl" else "object"
            seen[n["name"]] = (what, seen.get(n["name"], (what, False))[1] or local)
    # (a record a layout names by its typedef is named by that; a tag with a typedef of its own is listed by its tag)
    return {name: what for name, (what, local) in seen.items() if not local}, records


# ---------------------------------------------------------------------------------------------- the library


def members(data):
    """The members of an `ar` archive."""
    assert data[:8] == b"!<arch>\n", "not an archive"
    at, long_names = 8, b""
    while at + 60 <= len(data):
        name = data[at : at + 16].decode().rstrip()
        size = int(data[at + 48 : at + 58])
        body = data[at + 60 : at + 60 + size]
        at += 60 + size + (size & 1)
        if name.startswith("#1/"):
            body = body[int(name[3:]) :]
        elif name == "//":
            long_names = body
            continue
        yield body


def symbols(obj):
    """`(name, binding, type, visibility, defined, size)` of an ELF64 object's symbol table; nothing for another kind of file."""
    if obj[:4] != b"\x7fELF":
        return
    shoff = struct.unpack_from("<Q", obj, 0x28)[0]
    shnum = struct.unpack_from("<H", obj, 0x3C)[0]
    sections = [struct.unpack_from("<IIQQQQIIQQ", obj, shoff + 64 * i) for i in range(shnum)]
    for s in sections:
        if s[1] != 2:  # SHT_SYMTAB
            continue
        strings = obj[sections[s[6]][4] : sections[s[6]][4] + sections[s[6]][5]]
        for at in range(s[4], s[4] + s[5], 24):
            name, info, other, shndx, _, size = struct.unpack_from("<IBBHQQ", obj, at)
            yield strings[name : strings.index(b"\0", name)].decode(), info >> 4, info & 15, other & 3, shndx != 0, size


def exports(objects):
    """What a shared library made of these objects would export with no version script: a global or weak definition whose name is not Rust's, and
    which no object marks hidden or internal (the linker takes the most constraining visibility of all mentions). Each with what it is (`func`,
    `object`, or what is wrong with its symbol)."""
    defined, hidden = {}, set()
    for obj in objects:
        for name, binding, kind, visibility, is_defined, size in symbols(obj):
            if binding not in (1, 2) or name.startswith(("_R", "_ZN", "anon.", ".L")):
                continue
            if visibility in (1, 2):
                hidden.add(name)
            if is_defined:
                what = {1: "object", 2: "func"}.get(kind, "untyped")
                defined[name] = what if size else f"{what} of no size"
    return {name: what for name, what in defined.items() if name not in hidden}


def library(build):
    found = glob.glob(os.path.join(build, "build", "oslibc", "*", "out", "liboslibc-*.rlib"))
    found += glob.glob(os.path.join(build, "deps", "liboslibc-*.rlib"))
    if not found:
        sys.exit(f"check_libc_surface: no liboslibc rlib under {build}: run scripts/user_cargo.sh build")
    with open(max(found, key=os.path.getmtime), "rb") as f:
        return list(members(f.read()))


# ---------------------------------------------------------------------------------------------- the check


def names(path):
    with open(path) as f:
        return [line.split("#")[0].strip() for line in f if line.split("#")[0].strip()]


def judge(exported, declared, private, declared_only, tests):
    """The faults of a surface. `exported` and `declared` map a name to what it is; `tests` is the text of the C test programs."""
    faults = []
    for n, what in sorted(exported.items()):
        # (a symbol with no type or size does not link from a program that is not position-independent, and copy relocations use the size)
        want = declared.get(n, "func")
        if what != want:
            faults.append(f"`{n}` is exported as {what} and should be {want} (an assembly symbol needs `.type` and `.size`)")
    declared, exported = set(declared), set(exported)
    for n in sorted(exported - declared - set(private)):
        faults.append(f"`{n}` is exported and no header declares it: declare it, keep it local (libos/local.txt), or list a test hook at LIBOS_PRIVATE (libos/symbols.txt)")
    for n in sorted(declared - exported - set(declared_only)):
        faults.append(f"`{n}` is declared in libc/include and the library does not export it")
    for n in private:
        if not n.startswith("__os_"):
            faults.append(f"private `{n}`: a private symbol starts `__os_`")
        if n in declared:
            faults.append(f"private `{n}` is declared in a header: it is part of the interface")
        elif n not in exported:
            faults.append(f"private `{n}` is not exported: take it out of libos/symbols.txt")
        elif not re.search(rf"\b{n}\b", tests):
            faults.append(f"private `{n}` is used by no C test: it is no test hook (hide it)")
    for n in declared_only:
        if n in exported or n not in declared:
            faults.append(f"`{n}` does not belong in libc/declared-only.txt: it is exported, or no header declares it")
    for label, listed in (("libos/symbols.txt", private), ("libc/declared-only.txt", declared_only)):
        for n in sorted({n for n in listed if listed.count(n) > 1}):
            faults.append(f"`{n}` is twice in {label}")
    return faults


def stale(values):
    faults = []
    for path, want in zip((LAYOUT_RS, LAYOUT_C), render(values)):
        have = open(path).read() if os.path.exists(path) else ""
        if have != want:
            faults.append(f"{os.path.relpath(path, ROOT)} is not what the headers say: a layout changed (`--write-layout`, and read the diff)")
    return faults


def self_test():
    def obj(syms):
        strings, table = b"\0", b"\0" * 24
        for name, binding, kind, visibility, defined, size in syms:
            table += struct.pack("<IBBHQQ", len(strings), binding << 4 | kind, visibility, 1 if defined else 0, 0, size)
            strings += name.encode() + b"\0"
        header = bytearray(64)
        header[:4] = b"\x7fELF"
        shoff = 64 + len(table) + len(strings)
        struct.pack_into("<Q", header, 0x28, shoff)
        struct.pack_into("<H", header, 0x3C, 3)
        sections = [(0,) * 10, (0, 2, 0, 0, 64, len(table), 2, 1, 8, 24), (0, 3, 0, 0, 64 + len(table), len(strings), 0, 0, 1, 0)]
        return bytes(header) + table + strings + b"".join(struct.pack("<IIQQQQIIQQ", *s) for s in sections)

    got = exports([
        obj([("puts", 1, 2, 0, True, 4), ("helper", 1, 2, 0, True, 4), ("_RNv3foo", 1, 2, 0, True, 4), ("local", 0, 2, 0, True, 4),
             ("memcpy", 1, 0, 0, False, 0), ("stub", 1, 0, 0, True, 0)]),
        obj([("helper", 1, 0, 2, False, 0)]),
    ])
    assert got == {"puts": "func", "stub": "untyped of no size"}, got
    exported = {"puts": "func", "__os_hook": "func"}
    declared = {"puts": "func", "gone": "func"}
    ok = (exported, declared, ["__os_hook"], ["gone"], "__os_hook();")
    assert judge(*ok) == [], judge(*ok)
    plants = {
        "an export no header declares": ({**exported, "stray": "func"}, declared, ["__os_hook"], ["gone"], "__os_hook"),
        "an export of the wrong kind": ({**exported, "puts": "untyped of no size"}, declared, ["__os_hook"], ["gone"], "__os_hook"),
        "a declaration nothing provides": (exported, {**declared, "missing": "func"}, ["__os_hook"], ["gone"], "__os_hook"),
        "a hook a header declares": (exported, {**declared, "__os_hook": "func"}, ["__os_hook"], ["gone"], "__os_hook"),
        "a private name that is no hook": ({**exported, "x": "func"}, declared, ["__os_hook", "x"], ["gone"], "__os_hook x"),
        "a hook no test uses": (exported, declared, ["__os_hook"], ["gone"], "__os_hooked"),
        "a stale private line": ({"puts": "func"}, declared, ["__os_hook"], ["gone"], "__os_hook"),
        "a stale declared-only line": ({**exported, "gone": "func"}, declared, ["__os_hook"], ["gone"], "__os_hook"),
    }
    for what, plant in plants.items():
        assert judge(*plant), f"planted and not reported: {what}"
    assert unlisted({"struct stat", "fd_set"}) == []
    assert unlisted({"struct stat", "struct fresh"}), "planted and not reported: a struct with no layout"
    # a planted wrong offset is a different file, so the check reports it (and the compilers refuse it)
    values = list(range(len(facts())))
    rs, c = render(values)
    wrong = values[:1] + [values[1] + 8] + values[2:]
    assert render(wrong)[0] != rs and render(wrong)[1] != c
    print(f"check_libc_surface: self-test ok ({len(plants)} planted faults, a planted record and offset, a hidden symbol)")


def main(argv):
    if argv == ["--self-test"]:
        return self_test()
    if argv == ["--write-layout"]:
        for path, text in zip((LAYOUT_RS, LAYOUT_C), render(header_values())):
            with open(path, "w") as f:
                f.write(text)
        return None
    build = argv[0] if argv else DEFAULT_BUILD
    exported = exports(library(build))
    private = [line.split("@")[0] for line in names(SYMBOLS) if line.endswith("@LIBOS_PRIVATE")]
    local, declared_only = names(LOCAL), names(DECLARED_ONLY)
    exported = {n: what for n, what in exported.items() if n not in local}
    tests = "".join(open(p).read() for p in glob.glob(os.path.join(ROOT, "libc", "tests", "c", "**", "*.c"), recursive=True))
    declared, records = declarations()
    faults = judge(exported, declared, private, declared_only, tests) + unlisted(records) + stale(header_values())
    for f in faults:
        print(f"check_libc_surface: {f}", file=sys.stderr)
    if faults:
        sys.exit(1)
    print(f"check_libc_surface: ok ({len(exported) - len(private)} public, {len(private)} private, {len(declared_only)} declared only, {len(facts())} layout facts)")
    return None


if __name__ == "__main__":
    main(sys.argv[1:])
