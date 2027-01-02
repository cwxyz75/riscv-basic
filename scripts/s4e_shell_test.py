#!/usr/bin/env python3
"""S4e acceptance check: the shell session (kernel feature `interactive`: init supervises
memfsd, launcher, consoled and sh), driven over the serial port like a user.

Expectations are derived by hand from S4-SPEC.md section 8 (not from a run). The console echoes
what is typed after the prompt, so a command shows up as `$ <command>` on one line; a prompt
with nothing typed yet is unterminated and joins the next thing printed (`$ ^C`).

Usage: s4e_shell_test.py INTERACTIVE_KERNEL_ELF [--part N] [--break-expectation]
Four parts, each a boot of its own (`S4_PART=N` is the same as `--part N`; the default runs all four one after the other).
`S4_TRACE=1` prints when each step began and how long it took.
"""
# 100 spawns may take at most this many times the calibration step below. `main` measures 8.0 to 8.2 (2026-12-30, a quiet Mac, four harts); the bound was set
# at 2.7 times the healthy time of an earlier kernel (ratio 4.1 to 4.2), and the old 12.9 s regression (ratio about 18) still fails it. The ratio does not see
# what makes both halves slower alike (the C library's stdio did: its per-byte cost is `count_c_stdio_*` of `make os-count`).
RATIO_BOUND = 11.0
import os
import queue
import re
import sys
import time

sys.path.insert(0, os.path.dirname(__file__))
import s4a_serial_test as base  # noqa: E402
import posix_tests  # noqa: E402


TRACE = bool(os.environ.get("S4_TRACE"))


def fail(session, msg):
    print(f"s4e shell test FAILED: {msg}")
    print(f"last lines: {[l[:80] for l in session.seen[-8:]]}")
    # (a verdict that failed is further back than the last lines: the run is not to be repeated to learn which)
    print(f"failed: {[l for l in session.seen if b' FAIL' in l or b'panic' in l]}")
    print(f"partial line: {getattr(session, 'partial', None)!r}")
    # what the machine said after the failing step (a service that died, a fault): without it a failure cannot be attributed
    time.sleep(4)
    while not session.lines.empty():
        print("after:", session.lines.get()[:200])
    session.p.kill()
    sys.exit(1)


base.fail = fail


class Session(base.Session):
    """A session that can tell when the shell is waiting at its prompt. The prompt is an
    unterminated line (`$ `), so the line reader cannot see it: keep the partial line visible and
    wait for it before typing. (Typing early is legal, but then the echo of the first characters
    can come before the prompt, and the expected lines would depend on timing.)"""

    def __init__(self, kernel):
        self.partial = b""
        self.began = time.time()
        self.wait_for_prompt = True
        super().__init__(kernel)

    def _pump(self):
        buf = b""
        while True:
            c = self.p.stdout.read(1)
            if not c:
                break
            if c == b"\r":
                continue
            if c == b"\n":
                self.lines.put(buf)
                buf = b""
            else:
                buf += c
            self.partial = buf
        if buf:
            self.lines.put(buf)
        self.lines.put(None)

    def prompt(self):
        deadline = time.time() + base.TIMEOUT
        while self.partial not in (b"$ ", b"> "):
            if time.time() > deadline:
                fail(self, "timed out waiting for the prompt")
            time.sleep(0.002)

    def step(self, send, want, what):
        if self.wait_for_prompt:
            self.prompt()
        t0 = time.time()
        r = super().step(send, want, what)
        if TRACE:  # (S4_TRACE=1: when each step began, in seconds since the session began, to balance the parts)
            print(f"trace {t0 - self.began:7.1f} s +{time.time() - t0:5.1f} s: {what}", flush=True)
        # (the shell test has a 7-minute budget in CI: a step that takes long says so, to find where the time goes)
        if time.time() - t0 >= 3:
            print(f"slow step ({time.time() - t0:.1f} s): {what}", flush=True)
        return r

BANNER = b"riscv-os S4 ready"
LINES_TXT_LINES = 3  # bootfs/home/lines.txt: one, two, three
LINES_HEAD2 = [b"one", b"two"]
BIN = [b"authd", b"basic", b"blkd", b"bomb", b"busybox", b"cat", b"cdyn", b"clockd", b"consoled", b"crash", b"ctest", b"devd", b"devmgr", b"dhcpc", b"dltest", b"dynmissing", b"dyntest", b"dynversion", b"echo", b"fetch", b"forkbomb", b"free", b"fsd", b"gzip", b"hello", b"hog", b"httpd", b"init", b"ipchog", b"kilo", b"launcher", b"ls", b"lua", b"lua-dyn", b"memd", b"memfsd", b"netd", b"netdrv", b"netinfo", b"netsup", b"nproc", b"oshello", b"oshello-dyn", b"pidd", b"ping", b"probe", b"procd", b"ps", b"registryd", b"rngd", b"sessiond", b"sh", b"spin", b"sqlite3", b"sqlite3-dyn", b"udpecho", b"unixd", b"volmgr", b"waitkid"]


UUID = "6673642d73756974652d766f6c756d65"  # the volume etc/mounts calls `store`


def make_volume():
    """A doofs volume made by the host tool, attached as a virtio-blk-pci disk: the volume manager finds it, the table names it
    `store`, and /etc/trusted grants it to ls, cat and ctest at /mnt/store (FS-SPEC 5e)."""
    import subprocess
    import tempfile
    here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    if subprocess.run(["cargo", "build", "-q", "-p", "doofs-tools"], cwd=here).returncode != 0:
        print("s4e shell test FAILED: could not build the host tools")
        sys.exit(1)
    # (2 MiB: the C mount test fills the volume to see ENOSPC, and the fill is most of its time. Not smaller: a promise of blocks for dirty pages is priced for the worst case, 67 blocks for one page and about 105 for five on a
    # volume with a tree two levels deep, and the volume keeps 64 blocks for deleting; on 256 blocks a SQLite database of 150 KiB with its journal or log, or two processes appending to one file, left room for one such promise at a time)
    img = tempfile.NamedTemporaryFile(prefix="s4e-vol-", suffix=".img", delete=False).name
    r = subprocess.run([os.path.join(here, "target", "debug", "mkfs-doofs"), "--uuid", UUID, "--label", "shelltest",
                        "--size-mib", "2", img], capture_output=True, text=True)
    if r.returncode != 0:
        print(f"s4e shell test FAILED: mkfs-doofs: {r.stderr}")
        sys.exit(1)
    return here, img



HERE_C = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "libc", "tests", "c")


# What the host says each C program prints (`posix_tests.py`; on a Linux host, CI, it is built and run live and must equal the committed transcript: some
# seconds to a minute each) is worked out by one thread meanwhile, in the order the part needs it, while the guest runs the steps before, and not at
# the step that needs it with the guest idle at its prompt (on CI that was a third of this job's time).
EXPECTED = {
    "mmap": posix_tests.mmap_expected,
    "pts": posix_tests.pts_expected,
    "pshared_c": posix_tests.pshared_c_expected,
    "pshared": posix_tests.pshared_expected,
    "malloc": posix_tests.malloc_c_expected,
    "fdthreads": posix_tests.fdthreads_c_expected,
    "limits": lambda: posix_tests.wait_c_expected("limits"),
    "files": posix_tests.files_c_expected,
    "paths": lambda: posix_tests.wait_c_expected("paths", "paths"),
    "rwlock": posix_tests.rwlock_c_expected,
}
# the transcripts each section reads, in the order it reads them (a name that is not fetched is never read: the section does not ask)
NEEDS = {}
_results = {}


def start_expected(names):
    """Work out the transcripts of `names` (in this order) in one thread: they run host programs that share a build directory."""
    import threading
    done = {n: threading.Event() for n in names}

    def work():
        for n in names:
            try:
                _results[n] = (EXPECTED[n](), None)
            except BaseException as e:  # (a `SystemExit` that says the host's transcript is not the committed one: raised where it is read)
                _results[n] = (None, e)
            done[n].set()
    _results.clear()
    _results.update({"_done": done})
    threading.Thread(target=work, daemon=True).start()


def expect(name):
    """The transcript, once the thread has it (an error it met is raised here)."""
    _results["_done"][name].wait()
    value, err = _results[name]
    if err is not None:
        raise err
    return value



def sec_basics(s):
    step = s.step
    step_re = lambda send, want, what: expect_re(s, send, want, what)
    # builtins
    step(b"help\n", [b"$ help", b"builtins: cd pwd exit help halt",
                     b"programs: ls cat echo probe spin hog bomb ipchog"], "help")
    step(b"pwd\n", [b"$ pwd", b"/home"], "pwd at start")
    step(b"\n", [b"$ "], "an empty line")
    step(b"# only a comment\n", [b"$ # only a comment"], "a comment")

    # programs on the fixtures
    step(b"ls\n", [b"$ ls", b"hello.txt", b"lines.txt", b"sub/"], "ls of the working directory")
    step(b"ls sub\n", [b"$ ls sub", b"inner.txt"], "ls of a subdirectory")
    step(b"ls /\n", [b"$ ls /", b"bin/", b"dev/", b"etc/", b"home/", b"include/", b"lib/", b"mnt/", b"run/", b"share/", b"svc/", b"tmp/", b"usr/"], "ls of the root (trusted)")
    step(b"ls /bin\n", [b"$ ls /bin"] + BIN, "ls of /bin: sorted bytewise")
    step(b"cat hello.txt\n", [b"$ cat hello.txt", b"hello, world"], "cat")
    step(b"cat lines.txt sub/inner.txt\n",
         [b"$ cat lines.txt sub/inner.txt", b"one", b"two", b"three", b"inner"], "cat of two files")
    step(b"cat /etc/trusted\n", [b"$ cat /etc/trusted", b"ls store", b"cat store", b"ctest store", b"sqlite3 store"], "the trust list")
    step(b"echo a   'b  c' \"d\"\n", [b"$ echo a   'b  c' \"d\"", b"a b  c d"], "echo and quoting")
    step(b"echo\n", [b"$ echo", b""], "echo with no arguments")

    # errors of programs, with their exit codes
    step(b"cat nope\n", [b"$ cat nope", b"cat: nope: not found", b"[exit 1]"], "cat: missing file")
    step(b"cat sub\n", [b"$ cat sub", b"cat: sub: not a file", b"[exit 1]"], "cat: a directory")
    step(b"cat ../x\n", [b"$ cat ../x", b"cat: ../x: not found", b"[exit 1]"], "cat: a path with .. is resolved as in a C program")
    step(b"ls nope\n", [b"$ ls nope", b"ls: nope: not found", b"[exit 1]"], "ls: missing directory")
    step(b"ls hello.txt\n", [b"$ ls hello.txt", b"ls: hello.txt: not a directory", b"[exit 1]"],
         "ls: a file")

    # pipelines
    step(b"echo hi | cat\n", [b"$ echo hi | cat", b"hi"], "a two-stage pipeline")
    step(b"echo one|cat|cat\n", [b"$ echo one|cat|cat", b"one"], "a three-stage pipeline")
    step(b"ls sub | cat | cat\n", [b"$ ls sub | cat | cat", b"inner.txt"], "ls into cat")
    step(b"cat nope | cat\n", [b"$ cat nope | cat", b"cat: nope: not found", b"[exit 1]"],
         "a failing first stage is reported")

    # SGN11: a program that leaves a writer of its redirected output behind: the shell does not wait for it, and what was written is there
    left = b"ctest signals leaves-writer > /tmp/left.txt"
    step(left + b"\n", [b"$ " + left], "a program that leaves a writer of its redirected output behind")
    step(b"print (to-json (read-file /tmp/left.txt))\n", [b"$ print (to-json (read-file /tmp/left.txt))", b'"early\\n"'], "what it wrote is in the file")

    # cd and pwd are lexical
    step(b"cd sub\n", [b"$ cd sub"], "cd")
    step(b"pwd\n", [b"$ pwd", b"/home/sub"], "pwd after cd")
    step(b"ls\n", [b"$ ls", b"inner.txt"], "ls in the new directory")
    step(b"cat inner.txt\n", [b"$ cat inner.txt", b"inner"], "cat in the new directory")
    step(b"cd ../..\n", [b"$ cd ../.."], "cd to the root")
    step(b"pwd\n", [b"$ pwd", b"/"], "pwd at the root")
    step(b"cd ..\n", [b"$ cd .."], "cd above the root stays at the root (the chroot rule)")
    step(b"pwd\n", [b"$ pwd", b"/"], "pwd is still /")
    step(b"cd nope\n", [b"$ cd nope", b"cd: nope: not found"], "cd to a missing directory")
    step(b"cd home/hello.txt\n", [b"$ cd home/hello.txt", b"cd: home/hello.txt: not a directory"],
         "cd to a file")
    step(b"cd /home/sub\n", [b"$ cd /home/sub"], "cd with an absolute path")
    step(b"pwd\n", [b"$ pwd", b"/home/sub"], "pwd after an absolute cd")
    step(b"cd\n", [b"$ cd", b"cd: usage: cd <dir>"], "cd without an argument")
    step(b"cd /home\n", [b"$ cd /home"], "back to /home")

    # shell errors
    step(b"frob\n", [b"$ frob", b"sh: frob: not found"], "an unknown command")
    step(b"bin/ls\n", [b"$ bin/ls", b"sh: bin/ls: bad command name"], "a command name with a slash")
    step(b"echo 'x\n", [b"$ echo 'x", b"sh: unterminated quote"], "an unterminated quote")
    step(b"| ls\n", [b"$ | ls", b"sh: empty command in pipeline"], "an empty stage")
    step(b"ls | cd sub\n", [b"$ ls | cd sub", b"sh: cd: a builtin cannot be piped"], "a piped builtin")
    step(b"echo ok | frob\n", [b"$ echo ok | frob", b"sh: frob: not found"], "an unknown stage")
    step(b"echo still alive\n", [b"$ echo still alive", b"still alive"], "the shell after errors")

    # volumes (FS-SPEC 5e): the volume manager serves the host-made disk, the mount table names it `store`, and /etc/trusted
    # grants it to ls, cat and ctest at /mnt/store. The volume comes up a moment after the prompt.
    time.sleep(4)
    step(b"ls /mnt/store\n", [b"$ ls /mnt/store"], "the new volume is empty")
    step(b"ctest mount /mnt/store\n",
         [b"$ ctest mount /mnt/store",
          b"ok: create a file in the volume", b"ok: write it", b"ok: close it", b"ok: open it again",
          b"ok: read the same bytes", b"ok: stat reports its size", b"ok: rename inside the volume",
          b"ok: the old name is gone", b"ok: unlink it", b"ok: make a directory", b"ok: remove it",
          b"ok: a path with .. does not leave the volume",
          b"ok: getcwd returns an absolute path", b"ok: chdir into the volume", b"ok: getcwd names it",
          b"ok: chdir with .. climbs out of the volume to the root's /home", b"ok: and getcwd says so",
          b"ok: open a directory by path", b"ok: openat with .. from a path-annotated directory descriptor",
          b"ok: `..` above the root stays at the root", b"ok: the empty path names nothing",
          b"ok: write to /dev/null", b"ok: read zeros from /dev/zero", b"ok: write a file in the private /tmp",
          b"ok: a new file has the default mode 0644", b"ok: one link, its size and a modification time", b"ok: chmod, then stat shows the mode", b"ok: access sees the execute bit", b"ok: and sees it cleared", b"ok: chown sets the advisory owner and group", b"ok: fchmod and fstat on a descriptor", b"ok: mkdir applies the umask", b"ok: make a symlink", b"ok: lstat describes the link itself", b"ok: stat follows it", b"ok: readlink gives the target text", b"ok: symlinkat and readlinkat", b"ok: an absolute link target is refused", b"ok: hard links are refused", b"ok: a UTF-8 name works on the volume and is listed as it was written", b"ok: a name that is not UTF-8 is refused with EILSEQ on the volume", b"ok: and in /tmp", b"ok: a control character in a name is refused (mkdir)", b"ok: a UTF-8 name works in /tmp",
          b"ok: writing past the end of the volume is ENOSPC", b"ok: the file goes", b"ok: and the space comes back when it does",
          b"ok: leave a file for the next session",
          b"mount: 0 failures"],
         "a C program makes, reads, renames and removes files in the granted volume")
    step(b"ls /mnt/store\n", [b"$ ls /mnt/store", b"kept"], "what it left behind")
    step(b"ls -l /mnt/store\n", [b"$ ls -l /mnt/store", b"-rw-r--r-- 21 kept"], "ls -l shows the advisory mode and the size")
    step(b"ls -l /home\n", [b"$ ls -l /home", b"-rw-r--r-- 13 hello.txt", b"-rw-r--r-- 14 lines.txt", b"drwxr-xr-x 1 sub/"],
         "ls -l on the boot image: files 0644, directories 0755")
    step(b"ls -l /usr\n", [b"$ ls -l /usr", b"lrwxrwxrwx 6 bin -> ../bin", b"lrwxrwxrwx 10 include -> ../include",
                           b"lrwxrwxrwx 6 lib -> ../lib", b"lrwxrwxrwx 8 share -> ../share"],
         "ls -l shows links and their targets")
    step(b"ls /tmp\n", [b"$ ls /tmp"], "the program's private /tmp is gone with it")
    # D39: it lasts as long as anything the program started. `ctest chaintmp` ends at once and leaves a `fork` child, a spawned program and one that
    # `exec`s; they use the directory 2, 3 and 4 seconds later. The shell looks for it at once, and again when they have all ended
    # (`/tmp` of the shell's own holds the programs' directories; `ls` would be a program with its own)
    # (`/tmp/j*/*`, which looks in each directory: a literal last part would name a file in every one of them, and the writer the step on
    # redirected output leaves behind still has its own, empty one)
    got = expect_re(s, b"ctest chaintmp; print /tmp/j*/*; busybox sleep 7\n",
                    [b"$ ctest chaintmp; print /tmp/j*/*; busybox sleep 7", b"chaintmp: left three running", re.compile(rb'\["/tmp/j[0-9]+/first"\]'),
                     b"chaintmp forked: /tmp is there", b"chaintmp spawned: /tmp is there", b"chaintmp execd: /tmp is there"],
                    "a program's /tmp lasts while anything it started does")
    gone = got[2].split(b'"')[1].rsplit(b"/", 1)[0]
    expect_re(s, b"print /tmp/*\n", [b"$ print /tmp/*", re.compile(rb'(?!.*"' + gone + rb'").*"/tmp/left\.txt".*')], "and goes with the last")
    # (D39) and so does what the shell serves it: what hush leaves running forks no more from a live program, and still starts programs, which have its
    # /tmp too (`> /tmp/late` is the shell's own file: what the programs left behind write is in it)
    cmd = "busybox hush -c 'busybox echo early; busybox echo late > /tmp/a; busybox sleep 1 && busybox cat /tmp/a &' > /tmp/late"
    step(cmd.encode() + b"\n", [b"$ " + cmd.encode()], "a program leaves a shell running that starts programs")
    step(b"busybox sleep 4; print (to-json (read-file /tmp/late))\n",
         [b"$ busybox sleep 4; print (to-json (read-file /tmp/late))", b'"early\\nlate\\n"'], "it starts them after its parent ended")
    step(b"cat /mnt/store/kept\n", [b"$ cat /mnt/store/kept", b"kept across sessions"], "cat reads inside the volume")
    step(b"echo hi | cat /mnt/store/kept\n", [b"$ echo hi | cat /mnt/store/kept", b"kept across sessions"],
         "a pipeline with a volume path")
    # a program that is not named in /etc/trusted gets no volume, and nothing named by the table leaks to it
    step(b"probe\n", [b"$ probe", b"open /etc/trusted: -108", b"open ../x: -108", b"write ./f: -3",
                      b"clone: ok", b"clone all: -3", b"root: absent", b"dev null: 0", b"dev zero: 0", b"tmp: 0", b"spawn: 0"],
         "probe has no volume (and its job has room for a process, OD247)")
    # SH4: `ns` lists the table the shell holds; `confine` narrows what programs started inside can reach, and only narrows
    step(b"ns\n", [b"$ ns", b'[{"path":"/","rights":"r"},{"path":".","rights":"r"},{"path":"/dev","rights":"rw"},{"path":"/tmp","rights":"rw"},{"path":"/run","rights":"rw"},{"path":"/proc","rights":"r"},{"path":"/svc","rights":"r"}]'],
         "ns lists the shell's table")
    step(b'confine { "/home": "r" } do cat /home/hello.txt end\n',
         [b'$ confine { "/home": "r" } do cat /home/hello.txt end', b"hello, world"], "confine: a granted path is readable")
    step(b'confine { "/home": "r" } do cat /etc/trusted end\n',
         [b'$ confine { "/home": "r" } do cat /etc/trusted end', b"cat: /etc/trusted: not found", b"[exit 1]"],
         "confine: a path that was not granted is not there, even for a trusted program")
    step(b'confine { "/home": "rw" } do cat /home/hello.txt end\n',
         [b'$ confine { "/home": "rw" } do cat /home/hello.txt end', b"sh: confine: permission denied"],
         "confine cannot widen: the shell's root is read-only")
    step(b'confine { "/mnt/store": "r" } do ls /mnt/store end\n',
         [b'$ confine { "/mnt/store": "r" } do ls /mnt/store end', b"kept"], "confine: a volume from the registry")
    step(b'confine { "/nope": "r" } do ls end\n',
         [b'$ confine { "/nope": "r" } do ls end', b"sh: confine: not found"], "confine: a grant that does not exist")
    step(b"ls /\n", [b"$ ls /", b"bin/", b"dev/", b"etc/", b"home/", b"include/", b"lib/", b"mnt/", b"run/", b"share/", b"svc/", b"tmp/", b"usr/"],
         "the confinement ended with the block")
    # SKT6 (OD434): a bound local socket is a node of the file tree. `probe sock` binds one in /run with the write end of a channel, connects to it, tries to open it
    # (ENXIO: the status IS_SOCKET, -123) and binds the name again (EEXIST: -101); then `ls -l` shows an `s` and `find -type s` finds it, from other programs
    step(b"probe sock /run a.sock\n", [b"$ probe sock /run a.sock", b"mksock /run/a.sock: 0", b"connsock: 0 type 1", b"open: -123", b"mksock again: -101"],
         "a program binds a socket node in /run, connects to it, cannot open it, and finds the name taken")
    step(b"ls -l /run\n", [b"$ ls -l /run", b"srw-r----- 0 a.sock"], "ls -l shows a socket node as s, with the mode its bind asked for")
    step(b"busybox find /run -type s\n", [b"$ busybox find /run -type s", b"/run/a.sock"], "find -type s finds it")
    step(b"busybox chmod 600 /run/a.sock\n", [b"$ busybox chmod 600 /run/a.sock"], "chmod reaches a socket node")
    step(b"ls -l /run\n", [b"$ ls -l /run", b"srw------- 0 a.sock"], "and ls -l shows the new mode")
    step(b"busybox find /run -type f\n", [b"$ busybox find /run -type f"], "and it is no regular file")
    # (`%-d` is a flag of glibc's, which the C library's `strftime` reads: the day of the month with no padding)
    expect_re(s, b"busybox date '+%-d'\n", [b"$ busybox date '+%-d'", re.compile(rb"[1-9]|[12][0-9]|3[01]")], "date +%-d prints the day unpadded")
    # the node outlived the program that made it, as on Unix, and every other job of the session uses the session's /run
    step(b"ls /run\n", [b"$ ls /run", b"a.sock"], "a job of the default namespace uses the session's /run: the node is still there when its owner is gone")
    # a program started with a new scope has a /run of its own (today a `confine` block is the sandboxing command): it cannot see the session's, and what it binds goes with it
    step(b'confine { "/home": "r" } do ls /run end\n', [b'$ confine { "/home": "r" } do ls /run end'],
         "a program in a new scope has a /run of its own: the session's node is not in it")
    step(b'confine { "/home": "r" } do probe sock /run b.sock end\n',
         [b'$ confine { "/home": "r" } do probe sock /run b.sock end', b"mksock /run/b.sock: 0", b"connsock: 0 type 1", b"open: -123", b"mksock again: -101"],
         "and it may bind there")
    step(b"ls /run\n", [b"$ ls /run", b"a.sock"], "what it bound is not in the session's /run, and its own /run is gone with it")
    # SH5: the line editor. The shell puts the terminal in raw mode and edits the line itself, so what it writes is derived
    # by hand from the editor's rules (ish/src/line.rs): a typed character is echoed, Backspace is BS SP BS, a character
    # typed in the middle reprints the rest and moves back with ESC [ 1 D, Enter moves to the end of the line first.
    step(b"echo hel\x7flo\r", [b"$ echo hel\x08 \x08lo", b"helo"], "editing: backspace")
    step(b"echo ac\x1b[Db\r", [b"$ echo ac\x1b[1Dbc\x1b[1D\x1b[1C", b"abc"], "editing: Left, then a character in the middle")
    step(b"echo hist\r", [b"$ echo hist", b"hist"], "history: a command is run")
    step(b"\x1b[A\r", [b"$ echo hist", b"hist"], "history: Up brings it back")
    step(b"cat hel\t\r", [b"$ cat hello.txt ", b"hello, world"], "completion: a file name from the shell's table")
    step(b"ls su\t\x03", [b"$ ls sub/^C"], "completion: a directory gets a slash and no space")
    step(b"ech\t hi\r", [b"$ echo  hi", b"hi"], "completion: a program name from /bin")
    step(b"if true do\r", [b"$ if true do"], "a block that is not finished")
    step(b"echo ml\r", [b"> echo ml"], "the continuation prompt")
    step(b"end\r", [b"> end", b"ml"], "the block runs when it is complete")
    # (repeated: on a slow machine the event once overtook the byte typed just before it, `echo ab^C` and then `c`)
    for _ in range(25):
        step(b"echo abc\x03", [b"$ echo abc^C"], "Ctrl-C abandons the line being typed")
    step(b"echo ok\r", [b"$ echo ok", b"ok"], "the shell after an abandoned line")
    step(b"while true do end\r", [b"$ while true do end"], "a loop written in shell code")
    time.sleep(1)
    s.wait_for_prompt = False  # the shell is busy: there is no prompt to wait for
    step(b"\x03", [b"^C"], "Ctrl-C stops the loop")
    s.wait_for_prompt = True
    step(b"echo alive\r", [b"$ echo alive", b"alive"], "the shell after an interrupted loop")
    # the session ends and a fresh one starts: the volume is durable
    step(b"exit\n", [b"$ exit", b"sessiond: autologin: user", BANNER], "a new session")
    time.sleep(4)
    step(b"cat /mnt/store/kept\n", [b"$ cat /mnt/store/kept", b"kept across sessions"], "the file in the next session")

    # BASIC (S7a): the home computer's interpreter as an ordinary program on the terminal
    step(b"basic\n", [b"$ basic", b"READY."], "basic starts and prompts")
    s.wait_for_prompt = False  # basic has no "$ " prompt: the steps below talk to BASIC
    step(b"PRINT 6*7\n", [b"PRINT 6*7", b" 42 ", b"READY."], "basic evaluates an immediate statement")
    step(b'10 PRINT "FROM A PROGRAM"\n', [b'10 PRINT "FROM A PROGRAM"', b"READY."], "basic stores a program line")
    step(b"RUN\n", [b"RUN", b"FROM A PROGRAM", b"READY."], "basic runs it")
    step(b"PRINT 2+2\n", [b"PRINT 2+2", b" 4 ", b"READY."], "basic stays alive")
    step(b"\x04", [], "Ctrl-D at an empty line ends basic")
    s.prompt()  # (exit 0 prints nothing: the shell is simply back at its prompt)
    step(b"basic\n", [b"$ basic", b"READY."], "basic again")
    s.wait_for_prompt = False
    step(b"BYE\n", [b"BYE"], "BYE ends basic")
    s.prompt()
    s.wait_for_prompt = True
    step(b"echo back at the shell\n", [b"$ echo back at the shell", b"back at the shell"],
         "the shell after basic")

    # Lua (S7d): the upstream interpreter's read-eval-print loop on the terminal
    s.wait_for_prompt = True
    step(b"lua\n", [b"$ lua", b"Lua 5.4.8  Copyright (C) 1994-2025 Lua.org, PUC-Rio"], "lua starts")
    s.wait_for_prompt = False  # lua's own prompt is "> "

    def lua_prompt():  # (typing before the prompt is printed would interleave it with the echo)
        deadline = time.time() + base.TIMEOUT
        while s.partial != b"> ":
            if time.time() > deadline:
                fail(s, "timed out waiting for lua's prompt")
            time.sleep(0.002)

    lua_prompt()
    step(b"print(6*7)\n", [b"> print(6*7)", b"42"], "lua evaluates a statement")
    lua_prompt()
    step(b"x = 5\n", [b"> x = 5"], "lua assigns")
    lua_prompt()
    step(b"x * 2\n", [b"> x * 2", b"10"], "lua prints the value of an expression")
    lua_prompt()
    step(b"for i=1,3 do io.write(i, ' ') end print()\n",
         [b"> for i=1,3 do io.write(i, ' ') end print()", b"1 2 3 "], "lua runs a loop")
    lua_prompt()
    step(b"error('oops')\n", [b"> error('oops')", b"stdin:1: oops", b"stack traceback:",
                              b"\t[C]: in function 'error'", b"\tstdin:1: in main chunk", b"\t[C]: in ?"],
         "lua reports an error and carries on")
    lua_prompt()
    step(b"print(x)\n", [b"> print(x)", b"5"], "lua kept its state")
    lua_prompt()
    step(b"\x04", [b"> "], "Ctrl-D at an empty line ends lua")
    s.prompt()
    s.wait_for_prompt = True
    step(b"echo back from lua\n", [b"$ echo back from lua", b"back from lua"], "the shell after lua")

    # confinement: `probe` has only a read-only working directory
    step(b"probe\n", [b"$ probe", b"open /etc/trusted: -108", b"open ../x: -108",
                      b"write ./f: -3", b"clone: ok", b"clone all: -3", b"root: absent",
                      b"dev null: 0", b"dev zero: 0", b"tmp: 0", b"spawn: 0"],
         "probe: nothing outside the working directory")

    # accounts (T293, OD191, QDEF2): each program's connections to the memory filesystem (its working directory and its /tmp) are in one
    # account that has no count of its own, so both entries get all fifty the probe asks for, and so does the program's child
    def line_with(send, echo, what):
        s.prompt()
        s.p.stdin.write(send)
        s.p.stdin.flush()
        got = s.next_line(what)
        if got != echo:
            fail(s, f"{what}: expected {echo!r}, got {got!r}")

    line_with(b"probe accounts once\n", b"$ probe accounts once", "probe accounts once")
    m = re.fullmatch(rb"clones (\d+) tmp (\d+)", s.next_line("probe accounts once"))
    if not m or int(m.group(1)) != 50 or int(m.group(2)) != 50:
        fail(s, f"a program has no connection limit of its own (QDEF2): got {m and m.group(0)!r}, want clones 50 tmp 50")
    line_with(b"probe accounts child\n", b"$ probe accounts child", "probe accounts child")
    child = re.fullmatch(rb"clones (\d+) tmp (\d+)", s.next_line("the child's line"))
    parent = re.fullmatch(rb"parent clones (\d+) tmp (\d+) child status 0", s.next_line("the parent's line"))
    if not child or not parent or int(child.group(1)) != 50 or int(child.group(2)) != 50 or int(parent.group(1)) != 50 or int(parent.group(2)) != 50:
        fail(s, f"neither a program nor its child has a connection limit of its own (QDEF2): got {child and child.group(0)!r} / {parent and parent.group(0)!r}")

    # (the limits of a program's job, S4.5: a bomb of processes and threads, a hog of memory and one of queued data, moved to `uv5_sessions_test.py`: a
    # program has no limit of its own now, and the session's quota is what stops them, OD406)

    # Ctrl-C
    step(b"spin\n", [b"$ spin", b"spinning"], "a running job")
    s.wait_for_prompt = False  # a job is running: there is no prompt until it is gone
    step(b"\x03", [b"^C", b"[exit -2002]"], "Ctrl-C kills the job")
    s.wait_for_prompt = True
    step(b"echo after\n", [b"$ echo after", b"after"], "one prompt after the kill (no extra prompt)")
    step(b"\x03", [b"$ ^C"], "Ctrl-C at an idle prompt")
    step(b"echo idle\n", [b"$ echo idle", b"idle"], "the shell after an idle Ctrl-C")
    # the terminal for a program (T124): modes, the size, and a read that returns on one key (the shell asks the console server)
    step(b"ctest signals tty\n", [b"$ ctest signals tty", b"isatty 1", b"mode: canon=1 echo=1 isig=1", b"size 80x24", b"mode: raw, press a key".replace(b"mode: ", b"")], "tcgetattr, TIOCGWINSZ and tcsetattr from a program")
    s.wait_for_prompt = False
    step(b"x", [b"got x", b"mode now: canon=0 echo=0", b"timeout read 0"], "a key reaches the program without Enter or an echo; VMIN 0 and VTIME time out")
    s.wait_for_prompt = True
    step(b"echo cooked again\n", [b"$ echo cooked again", b"cooked again"], "the terminal is cooked again when the program ends")
    # only the foreground job owns the terminal: a background program is refused (the program prints nothing and exits 1)
    step(b'bgt = spawn { "out": "discard" } ctest signals tty\n', [b'$ bgt = spawn { "out": "discard" } ctest signals tty'], "a background program that asks for the terminal")
    step(b"rbg = wait $bgt\n", [b"$ rbg = wait $bgt"], "wait for it")
    step(b"print $rbg.status\n", [b"$ print $rbg.status", b"1"], "it was refused (tcgetattr failed)")
    # kilo, an unmodified text editor (raw mode, the window size, a read that times out): type two letters, save, quit, and the file has them
    def until(pat, what):
        while True:
            line = s.next_line(what)
            if pat in line:
                return line

    s.prompt()
    s.p.stdin.write(b"busybox hush -c 'kilo /tmp/k.txt; busybox cat /tmp/k.txt'\n")
    s.p.stdin.flush()
    s.wait_for_prompt = False
    until(b"~", "kilo draws its screen")
    s.p.stdin.write(b"hi")
    s.p.stdin.flush()
    until(b"1 lines", "kilo shows what was typed (a one-line file)")
    s.p.stdin.write(b"\x13")  # Ctrl-S
    s.p.stdin.flush()
    time.sleep(0.5)  # (its "bytes written" message is a partial line: no newline follows it)
    s.p.stdin.write(b"\x11")  # Ctrl-Q
    s.p.stdin.flush()
    while not s.next_line("kilo quits and cat shows the file").endswith(b"hi"):
        pass  # (cat's output follows kilo's last screen on the same line: the cursor is shown again, then the file)
    s.wait_for_prompt = True
    step(b"echo after kilo\n", [b"$ echo after kilo", b"after kilo"], "the terminal is cooked again after the editor")
    # the POSIX additions of the libc gap survey (LIBC-GAPS.md): the *at family, error, execlp, strings.h, creat, ...
    step(b"ctest posix2\n", [b"$ ctest posix2", b"ok: open a directory descriptor", b"ok: openat makes a file below the descriptor", b"ok: fstatat sees it", b"ok: fstatat with AT_FDCWD and an absolute path", b"ok: fstatat of a missing name is ENOENT", b"ok: faccessat", b"ok: fchmodat", b"ok: mkdirat", b"ok: renameat", b"ok: linkat is refused", b"ok: mkfifoat is not supported", b"ok: unlinkat removes a file", b"ok: unlinkat with AT_REMOVEDIR removes a directory", b"ok: and a missing name fails", b"ok: a bad descriptor is EBADF", b"ok: bcmp", b"ok: bcopy overlaps like memmove", b"ok: index and rindex", b"ok: creat", b"ok: creat truncates", b"ok: ftello", b"ok: mkostemp", b"ok: strxfrm in the C locale is a copy", b"ok: getopt_long returns short and long options in order", b"ok: and the operands are moved behind them (`--` ends the options)", b"ok: an abbreviated long option and its index", b"ok: an unknown long option is '?'", b"ok: mbrtowc decodes a two-byte character", b"ok: mbrtowc refuses bytes that are not UTF-8 with EILSEQ", b"ok: a character split across two calls (-2, then the rest)", b"ok: wcrtomb encodes three bytes", b"ok: and refuses a surrogate", b"ok: mbstowcs and wcslen", b"ok: wcwidth: wide, narrow, combining", b"ok: the wide classes and case", b"ok: wctype and iswctype", b"ok: fscanf reads three fields", b"ok: the rest of the stream is where the format stopped", b"ok: repeated fscanf calls continue where the last one ended", b"ok: a field that is not a number fails with no conversions", b"ok: sigwait returns a blocked pending signal", b"ctest: cannot open file: No such file or directory", b"ctest:f.c:7: bad 3", b"ok: error counts its messages (the text is on standard error)", b"from execlp", b"ok: execlp runs a program found by name", b"from-script arg", b"ok: a script with a #! line runs", b"spawned-sh", b"ok: posix_spawn of /bin/sh runs the compat shell", b"ok: a missing script is ENOENT", b"ok: a file with no #! line is ENOEXEC", b"ok: the rest of POSIX's errno names have Linux's numbers and messages", b"ok: strerror texts", b"ok: MB_CUR_MAX, LC_MESSAGES, AT_EACCESS, FNM_FILE_NAME and FNM_LEADING_DIR", b"ok: the remaining termios names", b"ok: thrd_create", b"ok: thrd_join returns the result", b"ok: a mutex, a condition variable, thread-specific data and call_once", b"ok: semaphore counts", b"ok: sem_timedwait times out", b"ok: and succeeds after a post", b"ok: a named semaphore is made, waited, closed and removed", b"ok: mtx_trylock", b"ok: mmap anywhere gives page-aligned memory", b"ok: and it is zeroed", b"ok: mprotect to read-only keeps the contents", b"ok: writable with executable is ENOTSUP", b"ok: and back to read-write", b"ok: munmap of the middle pages", b"ok: leaves the rest as it was", b"ok: unmapping a hole is not an error", b"ok: a protect over the hole is ENOMEM", b"ok: the rest goes", b"ok: MAP_FIXED maps where it is told", b"ok: and replaces what was there", b"ok: a refused MAP_FIXED leaves the old mapping alone", b"ok: a mapping of a descriptor that is not open is EBADF", b"ok: PROT_NONE maps a guard range", b"ok: mprotect gives part of it access: zeroed and writable", b"ok: taking access away and giving it back keeps the contents", b"ok: the guard range goes", b"ok: a touch of a guard page is SIGSEGV", b"ok: a touch of a written page protected to none is SIGSEGV", b"ok: a MAP_FIXED over 65 mappings is made in parts, all of it new", b"ok: a zero length is EINVAL", b"posix2: 0 failures"], "the POSIX additions")
    # SQLite, unmodified: the same SQL through ours and the host's sqlite3 (the oracle); then a database file that two processes use
    # (a journal, fsync, truncate, rename on the memory file system) and one on the disk volume (the file system under test)
    import subprocess as sp
    sql_scripts = [
        "create table t(a integer primary key, b text); insert into t(b) values (char(120)),(char(121)),(char(122)); select a, b from t order by a desc;",
        "create table t(a); insert into t values (1),(2),(3),(4); select sum(a), avg(a), min(a), max(a), count(*) from t;",
        "select upper(char(104,105)), length(char(104,105,106)), hex(char(97)), abs(-5), round(3.14159, 2), 7/2, 7.0/2, 7%3;",
        "create table u(v); begin; insert into u values (1),(2); rollback; select count(*) from u; begin; insert into u values (3); commit; select * from u;",
        "create table t(a, b); insert into t values (1, 10),(2, 20),(3, 30); create table s(a, c); insert into s values (2, 200),(3, 300); select t.a, b, c from t join s on t.a = s.a order by t.a;",
        "select json_extract(json_array(1,2,3), char(36,91,49,93)), json_object(char(107), 1);",
        "with recursive n(i) as (select 1 union all select i+1 from n where i<5) select group_concat(i, char(44)) from n;",
    ]
    for sql in sql_scripts:
        want = sp.run(["sqlite3", ":memory:", sql], capture_output=True, text=True).stdout.splitlines()
        send = "sqlite3 :memory: '" + sql + "'\n"
        step(send.encode(), [b"$ " + send.strip().encode()] + [w.encode() for w in want], "sqlite: " + sql[:50])
    # two processes, one database file (in the shared /tmp of a script)
    db_sql = ["create table t(a, b)", "insert into t values (1, char(120)), (2, char(121))", "update t set b = char(122) where a = 2", "delete from t where a = 1", "select * from t"]
    want = sp.run(["sqlite3", ":memory:", "; ".join(db_sql) + ";"], capture_output=True, text=True).stdout.splitlines()
    cmd = "busybox hush -c '" + "; ".join(f'sqlite3 /tmp/d.db "{q}"' for q in db_sql) + "'\n"
    step(cmd.encode(), [b"$ " + cmd.strip().encode()] + [w.encode() for w in want], "sqlite: a database file across processes")
    # SQLite with its database mapped into memory (S11-MMAP): `PRAGMA mmap_size` on /tmp (the memory file system, whose files are VMOs), in two
    # processes, the second reading and updating what the first wrote; the host's sqlite3 gives the answers (it prints the size it was set to)
    mm1 = "pragma mmap_size=1048576; create table t(a integer, b text); with recursive c(x) as (select 1 union all select x+1 from c where x<3000) insert into t select x, hex(randomblob(20)) from c; select count(*), sum(a) from t"
    mm2 = "pragma mmap_size=1048576; select count(*), sum(a) from t; update t set b = char(120) where a % 2 = 0; select count(*) from t where b = char(120); pragma integrity_check"
    import tempfile
    with tempfile.TemporaryDirectory() as td:
        hostdb = os.path.join(td, "m.db")
        want1 = sp.run(["sqlite3", hostdb, mm1], capture_output=True, text=True).stdout.splitlines()
        want2 = sp.run(["sqlite3", hostdb, mm2], capture_output=True, text=True).stdout.splitlines()
        want = want1 + want2
    cmd = f"busybox hush -c 'sqlite3 /tmp/m.db \"{mm1}\"; sqlite3 /tmp/m.db \"{mm2}\"'\n"
    step(cmd.encode(), [b"$ " + cmd.strip().encode()] + [w.encode() for w in want], "sqlite: a database file mapped into memory, across processes")
    # the same on the disk volume (doofs): journal file, fsync, truncate, rename
    vol = "sqlite3 /mnt/store/s.db 'create table if not exists t(a); delete from t; insert into t values (1),(2),(3); select count(*) from t'\n"
    step(vol.encode(), [b"$ " + vol.strip().encode(), b"3"], "sqlite: a database on the disk volume")
    # ... with `PRAGMA mmap_size`: SQLite maps the file (a shared mapping of a disk file: the pages are fsd's page cache, T316, T317), so the
    # answers are the host's; the transcript is the same as the /tmp one above
    # (two commands of the shell, not one of hush: `busybox` holds no volume and what it starts holds no more, so a hush could not open the disk)
    for sql, w in ((mm1, want1), (mm2, want2)):
        cmd = f"sqlite3 /mnt/store/m.db \"{sql}\"\n"
        step(cmd.encode(), [b"$ " + cmd.strip().encode()] + [x.encode() for x in w], "sqlite: a database on the disk volume with mmap_size set, across processes")
    step(b"sqlite3 /mnt/store/s.db 'select sum(a) from t; pragma integrity_check'\n", [b"$ sqlite3 /mnt/store/s.db 'select sum(a) from t; pragma integrity_check'", b"6", b"ok"], "sqlite: it is still there, and intact")
    # SQLite in WAL mode on the disk volume (T317, the oracle for writable shared mappings of a disk file): the write-ahead log is a file of the
    # volume and its index (the `-shm` file) is a shared writable mapping of one, which the processes that use the database all store to and load from;
    # a connection that is the last to close checkpoints the log into the database and removes both. Three processes, the host's sqlite3 gives the answers.
    wal1 = "pragma journal_mode=wal; create table if not exists w(a); delete from w; insert into w values (10),(20),(30); select sum(a) from w"
    wal2 = "pragma journal_mode; insert into w values (5); select count(*), sum(a) from w; pragma integrity_check"
    wal3 = "select count(*), sum(a) from w; pragma wal_checkpoint(truncate); pragma integrity_check"
    with tempfile.TemporaryDirectory() as td:
        hostdb = os.path.join(td, "w.db")
        wal_want = [sp.run(["sqlite3", hostdb, q], capture_output=True, text=True).stdout.splitlines() for q in (wal1, wal2, wal3)]
    for sql, w in zip((wal1, wal2, wal3), wal_want):
        cmd = f"sqlite3 /mnt/store/w.db \"{sql}\"\n"
        step(cmd.encode(), [b"$ " + cmd.strip().encode()] + [x.encode() for x in w], "sqlite: a WAL-mode database on the disk volume, in a process of its own each time")
    # GNU gzip, unmodified: it reads what the host's gzip wrote, and what it writes the host's zlib reads (the oracles)
    import gzip as pygz
    import zlib
    text = "".join(f"row {i}: the quick brown fox {i * 7919 % 1000}\n" for i in range(6)).encode()
    host_gz = pygz.compress(text, 9, mtime=0)
    octal = "".join(f"\\{b:03o}" for b in host_gz)
    text_oct = "".join(f"\\{b:03o}" if b in b"\\%" or b < 32 and b != 10 else chr(b) if b != 10 else "\\n" for b in text)
    md5 = __import__("hashlib").md5(text).hexdigest() + "  -"
    # (one script: /tmp is private to a command)
    script = (
        f'busybox printf "{octal}" > /tmp/h.gz; gzip -dc /tmp/h.gz | busybox md5sum; '
        f'busybox printf "{text_oct}" > /tmp/t.txt; gzip -9nc /tmp/t.txt | busybox od -b; echo END-GZ; '
        "gzip -9nc /tmp/t.txt > /tmp/t.gz; gzip -l /tmp/t.gz | busybox wc -l; gzip -dc /tmp/t.gz | busybox md5sum; "
        "busybox rm /tmp/t.gz; gzip -nk /tmp/t.txt && busybox ls /tmp/t.txt.gz; echo END-ALL"
    )
    assert len(script) < 1000, len(script)  # (an argument is at most 1024 bytes)
    s.prompt()
    s.p.stdin.write(("busybox hush -c '" + script + "'\n").encode())
    s.p.stdin.flush()
    got = []
    while True:
        line = s.next_line("gzip script")
        if line == b"END-GZ":
            break
        got.append(line)
    want_md5 = md5.encode()
    if want_md5 not in got:
        fail(s, f"gzip: it did not inflate what the host deflated: {got[-3:]}")
    data = bytes(int(w, 8) for l in got if re.fullmatch(rb"[0-7]{7}( +[0-7]{3})+", l.strip()) for w in l.split()[1:])
    try:
        back = zlib.decompress(data, 31)
    except zlib.error as e:
        fail(s, f"gzip: the host's zlib could not read our output ({e}): {got}")
    if back != text:
        fail(s, "gzip: the host's zlib did not read back what our gzip wrote")
    rest = []
    while True:
        line = s.next_line("gzip script end")
        if line == b"END-ALL":
            break
        rest.append(line)
    if rest != [b"2", want_md5, b"/tmp/t.txt.gz"]:
        fail(s, f"gzip: -l, the round trip or -k: {rest}")
    # tar (the BusyBox applet): an archive it writes is read by the host's tar module, and it extracts what it wrote, also through gzip
    import io
    import tarfile
    script = (
        "busybox mkdir /tmp/d /tmp/e; busybox printf \"hello\\n\" > /tmp/d/a.txt; busybox printf \"world!\\n\" > /tmp/d/b.txt; "
        "busybox tar cf /tmp/x.tar -C /tmp d; busybox ls -l /tmp/x.tar | busybox wc -l; "
        "busybox tar cf - -C /tmp d | busybox od -b; echo END-TAR; "
        "busybox tar xf /tmp/x.tar -C /tmp/e; busybox cat /tmp/e/d/a.txt /tmp/e/d/b.txt; "
        "busybox tar cf - -C /tmp d | gzip -c | gzip -dc | busybox tar tf - | busybox sort; echo END-ALL"
    )
    s.prompt()
    s.p.stdin.write(("busybox hush -c '" + script + "'\n").encode())
    s.p.stdin.flush()
    got = []
    while True:
        line = s.next_line("tar script")
        if line == b"END-TAR":
            break
        got.append(line)
    data = bytearray()
    for l in got:
        if re.fullmatch(rb"[0-7]{7}", l.strip()):  # (the closing offset: the length, after a `*`)
            data += bytes(data[-16:]) * ((int(l, 8) - len(data)) // 16)
        m = re.fullmatch(rb"([0-7]{7})( +[0-7]{3})+", l.strip())
        if m:
            off = int(l.split()[0], 8)
            if off > len(data):  # (`*`: od left out lines equal to the one before)
                data += bytes(data[-16:]) * ((off - len(data)) // 16)
            data += bytes(int(w, 8) for w in l.split()[1:])
    try:
        tf = tarfile.open(fileobj=io.BytesIO(bytes(data)))
        names = sorted(m.name for m in tf.getmembers())
        contents = {m.name: tf.extractfile(m).read() for m in tf.getmembers() if m.isfile()}
    except tarfile.TarError as e:
        fail(s, f"tar: the host's tarfile could not read the archive ({e})")
    if names != ["d", "d/a.txt", "d/b.txt"] or contents != {"d/a.txt": b"hello\n", "d/b.txt": b"world!\n"}:
        fail(s, f"tar: the host read {names} {contents}")
    rest = []
    while True:
        line = s.next_line("tar script end")
        if line == b"END-ALL":
            break
        rest.append(line)
    if rest != [b"hello", b"world!", b"d/", b"d/a.txt", b"d/b.txt"]:
        fail(s, f"tar: extract and the pipe through gzip: {rest}")
    # a spawn request whose strings are in a VMO of the program's own pager (T377: a VMO is legal tender): the shell asks the pager, waits for it
    # with a read request charged to that program, serves another program's request meanwhile, and starts the program when the pager has supplied its pages
    step(b"hello shellpager\n", [b"$ hello shellpager", b"stalled: the shell asked this program's pager for a page",
                                  b"served meanwhile: another program's request, while this one waited for the pager",
                                  b"released: status 0, the child was given every argument"],
         "a spawn request that waits for its program's pager does not hold up another program's")
    # a program that leaves while the shell waits for its pager: the shell drops the pending request, which closes its read request (70 such programs, one after
    # another: nothing is left behind of any of them; the cancel's ledger is tested exactly in the suite, `a_cancelled_read_request_returns_its_memory`)
    step(b"hello shellpager gone\n", [b"$ hello shellpager gone", b"left: the request was dropped while the shell waited for the pager"],
         "a program that leaves its request while the shell waits for its pager")
    for _ in range(70):
        step(b"hello shellpager gone\n", [b"$ hello shellpager gone", b"left: the request was dropped while the shell waited for the pager"],
             "and again: no thread is left behind")
    # Ctrl-C is the signal SIGINT for a program that handles it (the shell keeps it off the console server's kill list)
    step(b"ctest signals int-handler\n", [b"$ ctest signals int-handler", b"ready"], "a program that handles SIGINT")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x03", [b"^C", b"got SIGINT", b"[exit 5]"], "Ctrl-C is delivered as the signal, and the program ends itself")
    s.wait_for_prompt = True
    step(b"ctest signals int-ignore\n", [b"$ ctest signals int-ignore", b"ready"], "a program that ignores SIGINT")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x03", [b"^C", b"survived"], "Ctrl-C does not end a program that ignores it")
    s.wait_for_prompt = True
    # a program that holds Ctrl-C off and never waits cannot hold the console: Ctrl-\\ ends the job without asking it (T149)
    step(b"ctest signals int-hold\n", [b"$ ctest signals int-hold", b"ready"], "a program that ignores SIGINT and never waits")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x03", [b"^C"], "Ctrl-C does not end a program that ignores it and never waits")
    time.sleep(0.5)
    step(b"\x1c", [b"^\\", b"[exit -2003]"], "Ctrl-backslash ends a job that ignores Ctrl-C (killed by SIGQUIT)")
    s.wait_for_prompt = True
    # Ctrl-Z stops the foreground job (the kernel's process_suspend), the shell lists it, `fg` brings it back, Ctrl-C ends it (SIG2)
    step(b"spin\n", [b"$ spin", b"spinning"], "a job to stop")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x1a", [b"^Z", b"[1]+  Stopped  spin"], "Ctrl-Z stops the job")
    s.wait_for_prompt = True
    step(b"print (jobs)\n", [b"$ print (jobs)", b'[{"id":1,"state":"Stopped","name":"spin"}]'], "jobs lists the stopped job")
    step(b"bg\n", [b"$ bg", b"[1]+  spin &"], "bg lets it run in the background")
    step(b"print (jobs)\n", [b"$ print (jobs)", b'[{"id":1,"state":"Running","name":"spin"}]'], "jobs shows it running")
    step(b"echo the shell is free\n", [b"$ echo the shell is free", b"the shell is free"], "the shell is free while the job runs")
    step(b"fg\n", [b"$ fg", b"spin"], "fg brings the job to the foreground")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x1a", [b"^Z", b"[1]+  Stopped  spin"], "Ctrl-Z stops it again")
    s.wait_for_prompt = True
    step(b"fg\n", [b"$ fg", b"spin"], "fg again")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x03", [b"^C", b"[exit -2002]"], "Ctrl-C ends the foreground job")
    s.wait_for_prompt = True
    step(b"print (len (jobs))\n", [b"$ print (len (jobs))", b"0"], "the table is empty again")
    # a Ctrl-C typed together with the command, before the job is even registered, still ends it
    # (the job may or may not have printed its first line yet)
    step(b"spin\n\x03", [b"$ spin"], "a command and Ctrl-C in one write")
    s.wait_for_prompt = False
    while True:
        line = s.next_line("the early Ctrl-C")
        if line == b"spinning":
            continue
        if line != b"^C":
            fail(s, f"early Ctrl-C: expected ^C, got {line!r}")
        break
    line = s.next_line("the early Ctrl-C report")
    if line == b"spinning":  # (printed between the echo and the report)
        line = s.next_line("the early Ctrl-C report")
    if line != b"[exit -2002]":
        fail(s, f"early Ctrl-C: expected [exit -2002], got {line!r}")
    s.wait_for_prompt = True
    step(b"echo calm\n", [b"$ echo calm", b"calm"], "one prompt after an early Ctrl-C")
    step(b"spin | cat\n", [b"$ spin | cat", b"spinning"], "a running pipeline")
    s.wait_for_prompt = False
    step(b"\x03", [b"^C", b"[exit -2002]", b"[exit -2002]"], "Ctrl-C kills every stage")
    s.wait_for_prompt = True
    step(b"echo again\n", [b"$ echo again", b"again"], "the shell after a pipeline kill")

    # SGN10: a job is one process group, the terminal's foreground group: a pipeline of three with a program's child in it
    piped = b"ctest signals with-child | busybox cat | busybox cat"
    name = b"[2]+  Stopped  " + piped
    step(piped + b"\n", [b"$ " + piped, b"ready"], "a three-process pipeline with a grandchild")
    s.wait_for_prompt = False
    # (at once: `ready` is the first program's, and the shell is still starting the others, which the key's signal does not find)
    step(b"\x1a", [b"^Z", name], "Ctrl-Z while the pipeline is being started stops all of it")
    s.wait_for_prompt = True
    step(b"fg\n", [b"$ fg", piped], "fg gives it the terminal again")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x1a", [b"^Z", name], "Ctrl-Z stops the whole job")
    s.wait_for_prompt = True
    step(b"fg\n", [b"$ fg", piped], "and fg brings it back again")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x03", [b"^C"] + [b"[exit -2002]"] * 3, "Ctrl-C ends the three stages and not the shell")
    s.wait_for_prompt = True
    # (the later stages read nothing: one that found the end of its input before the key reached it would end with 0, and say nothing)
    sleepers = b"ctest signals with-child | busybox sleep 100 | busybox sleep 100"
    step(sleepers + b"\n", [b"$ " + sleepers, b"ready"], "a pipeline whose later stages do not read")
    s.wait_for_prompt = False
    # (at once, as the Ctrl-Z above: a program the key ends before it runs has ended of the signal, and its start has not failed)
    step(b"\x1c", [b"^\\"] + [b"[exit -2003]"] * 3, "Ctrl-backslash while it is being started ends all three stages")
    s.wait_for_prompt = True
    expect_re(s, b"ps\n", [b"$ ps", b"PID STATE COMMAND", re.compile(rb"\d+ R sh"), re.compile(rb"\d+ R ps")], "the grandchild is ended too")
    # a job whose own output the shell is reading cannot be left stopped (nothing would read it on): Ctrl-Z does not wedge the shell,
    # neither for a captured command nor for a command run for each line of one
    step(b"print (busybox sleep 100)\n", [b"$ print (busybox sleep 100)"], "a captured command")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x1a", [b"^Z"], "Ctrl-Z does not stop it for good")
    time.sleep(0.5)
    step(b"\x03", [b"^C", b"[exit -2002]"], "and Ctrl-C ends it")
    s.wait_for_prompt = True
    step(b"spin | each @ l do busybox sleep 2 end\n", [b"$ spin | each @ l do busybox sleep 2 end"], "a command for each line")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x1a", [], "Ctrl-Z while the inner command runs")
    time.sleep(0.5)
    step(b"\x03", [], "Ctrl-C ends the pipeline")
    for _ in range(4):
        line = s.next_line("the end of the pipeline")
        if line not in (b"^Z", b"^C"):
            break
    if line != b"[exit -2002]":
        fail(s, f"each under Ctrl-Z: expected [exit -2002], got {line!r}")
    s.wait_for_prompt = True
    step(b"echo not wedged\n", [b"$ echo not wedged", b"not wedged"], "the shell reads on")
    # the group a job was filed under is gone (its first stage ended) and the other stage has made one of its own: `fg` still finds it
    step(b"busybox echo x | ctest signals own-group\n", [b"$ busybox echo x | ctest signals own-group", b"own"], "a program that takes the terminal for a group of its own")
    s.wait_for_prompt = False
    time.sleep(0.5)
    expect_stopped = re.compile(rb"\[\d+\]\+  Stopped  ctest signals own-group")
    s.p.stdin.write(b"\x1a")
    s.p.stdin.flush()
    for want in (b"^Z", expect_stopped):
        line = s.next_line("Ctrl-Z stops it")
        if not (line == want if isinstance(want, bytes) else want.fullmatch(line)):
            fail(s, f"own-group: expected {want!r}, got {line!r}")
    s.wait_for_prompt = True
    step(b"fg\n", [b"$ fg", b"ctest signals own-group"], "fg gives it the terminal")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x03", [b"^C", b"[exit -2002]"], "and Ctrl-C reaches it")
    s.wait_for_prompt = True
    # Ctrl-C while the shell's own command reads the terminal ends that command, and nothing that is started after it
    s.p.stdin.write(b"lines\n")
    s.p.stdin.flush()
    s.wait_for_prompt = False
    time.sleep(0.5)
    s.p.stdin.write(b"\x03")
    s.p.stdin.flush()
    for want in (b"$ lines", b"^C"):
        line = s.next_line("Ctrl-C ends the builtin's read")
        if line != want:
            fail(s, f"an interrupted read: expected {want!r}, got {line!r}")
    s.wait_for_prompt = True
    s.prompt()
    step(b"busybox echo after\n", [b"$ busybox echo after", b"after"], "a program after an interrupted read runs")
    # the key typed with the command: it is pending when the read starts
    s.prompt()
    s.wait_for_prompt = False
    s.p.stdin.write(b"lines\n\x03")
    s.p.stdin.flush()
    s.wait_for_prompt = False
    for want in (b"$ lines", b"^C"):
        line = s.next_line("a Ctrl-C typed with the command ends its read")
        if line != want:
            fail(s, f"a read with the key already typed: expected {want!r}, got {line!r}")
    s.wait_for_prompt = True
    s.prompt()
    step(b"busybox echo after\n", [b"$ busybox echo after", b"after"], "and the next program runs")
    step(b"ctest signals foreground\n", [b"$ ctest signals foreground", b"foreground 1 1", b"own group 0", b"no such group 1"], "tcgetpgrp and tcsetpgrp of a C program")
    # SGN10 (OD436): the escape key ends a program that turned ISIG off and blocked every signal; at the prompt it does nothing
    step(b"ctest signals deaf\n", [b"$ ctest signals deaf", b"deaf"], "a program in raw mode that blocks every signal")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x03", [b"byte 3"], "Ctrl-C is a byte to it")
    step(b"\x1d", [b"[exit -1]"], "the escape key ends it")
    s.wait_for_prompt = True
    step(b"\x1d", [], "the escape key at the prompt")
    step(b"echo still here\n", [b"$ echo still here", b"still here"], "leaves the shell alone")

    # jobs (SHELL-SPEC J1-J9, SH4b): spawn returns at once, poll sees it running, a bounded wait times out and leaves it
    # running, kill ends it, and Ctrl-C during a wait is an `interrupted` failure that try can catch and defer survives
    step(b'k = spawn { "out": "discard" } spin\n', [b'$ k = spawn { "out": "discard" } spin'], "a background job starts at once")
    step(b"print (poll $k)\n", [b"$ print (poll $k)", b"null"], "the job is still running")
    step(b'try do wait { "timeout": 300 } $k end catch e do print $e.kind end\n',
         [b'$ try do wait { "timeout": 300 } $k end catch e do print $e.kind end', b"timeout"], "a bounded wait times out")
    step(b"print (poll $k)\n", [b"$ print (poll $k)", b"null"], "the job survived the timeout")
    step(b"fn w do defer do print cleanup end; wait $k end\n", [b"$ fn w do defer do print cleanup end; wait $k end"], "a function that waits")
    step(b"try do w end catch e do print caught $e end\n", [b"$ try do w end catch e do print caught $e end"], "waiting for the job")
    time.sleep(1)
    s.wait_for_prompt = False
    step(b"\x03", [b"cleanup", b"caught interrupted"], "Ctrl-C ends the wait: defer runs, try catches")
    s.wait_for_prompt = True
    step(b"print (poll $k)\n", [b"$ print (poll $k)", b"null"], "the job is still running after the interrupt")
    step(b"w\n", [b"$ w"], "an uncaught interrupt in a wait")
    time.sleep(1)
    s.wait_for_prompt = False
    step(b"\x03", [b"cleanup", b"^C"], "Ctrl-C ends the wait: defer runs, the shell reports it")
    s.wait_for_prompt = True
    step(b"kill $k\n", [b"$ kill $k"], "kill ends the job")
    step(b"r = wait $k\n", [b"$ r = wait $k"], "the killed job's result")
    step(b"print $r.status\n", [b"$ print $r.status", b"-1"], "the killed job's status")
    step(b"echo done\n", [b"$ echo done", b"done"], "the shell after the jobs")
    # SGN11: Ctrl-Z is SIGTSTP, so a vi-like program's handler puts the screen back before it stops, and draws it again on `fg`
    step(b"ctest signals vi\n", [b"$ ctest signals vi", b"screen up"], "a full-screen program")
    s.wait_for_prompt = False
    time.sleep(0.5)
    s.p.stdin.write(b"\x1a")
    s.p.stdin.flush()
    for want in (b"^Z", b"screen restored", re.compile(rb"\[\d+\]\+  Stopped  ctest signals vi")):
        line = s.next_line("Ctrl-Z to the full-screen program")
        if not (line == want if isinstance(want, bytes) else want.fullmatch(line)):
            fail(s, f"vi: expected {want!r}, got {line!r}")
    s.wait_for_prompt = True
    step(b"fg\n", [b"$ fg", b"ctest signals vi", b"screen redrawn"], "fg draws the screen again")
    s.wait_for_prompt = False
    step(b"q\n", [b"q", b"vi read q"], "and it reads on")
    s.wait_for_prompt = True
    # SGN11: a job that ended behind is told once, at the next prompt
    step(b"busybox sleep 2\n", [b"$ busybox sleep 2"], "a job to send behind")
    s.wait_for_prompt = False
    time.sleep(0.5)
    s.p.stdin.write(b"\x1a")
    s.p.stdin.flush()
    for want in (b"^Z", re.compile(rb"\[\d+\]\+  Stopped  busybox sleep 2")):
        line = s.next_line("Ctrl-Z to sleep")
        if not (line == want if isinstance(want, bytes) else want.fullmatch(line)):
            fail(s, f"sleep: expected {want!r}, got {line!r}")
    s.wait_for_prompt = True
    expect_re(s, b"bg\n", [b"$ bg", re.compile(rb"\[\d+\]\+  busybox sleep 2 &")], "bg lets it end behind")
    time.sleep(3)
    expect_re(s, b"\n", [b"$ "], "an empty line, after which the job is told of")
    expect_re(s, b"\n", [re.compile(rb"\[\d+\]\+  Done  busybox sleep 2"), b"$ "], "told at the next prompt")
    step(b"echo once\n", [b"$ echo once", b"once"], "and only once")


def sec_job_pipeline(s):
    """SGN12 (SIG4's acceptance): a pipeline that spins is stopped, resumed and interrupted as one job. A part of its own, which CI runs at two and at four harts."""
    step = s.step
    stopped = b"[1]+  Stopped  spin | cat"
    step(b"spin | cat\n", [b"$ spin | cat", b"spinning"], "a spinning pipeline")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x1a", [b"^Z", stopped], "Ctrl-Z stops it")
    s.wait_for_prompt = True
    step(b"print (jobs)\n", [b"$ print (jobs)", b'[{"id":1,"state":"Stopped","name":"spin | cat"}]'], "jobs lists it stopped")
    step(b"bg\n", [b"$ bg", b"[1]+  spin | cat &"], "bg resumes it behind")
    step(b"print (jobs)\n", [b"$ print (jobs)", b'[{"id":1,"state":"Running","name":"spin | cat"}]'], "jobs shows it running")
    step(b"fg\n", [b"$ fg", b"spin | cat"], "fg brings it to the foreground")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x1a", [b"^Z", stopped], "Ctrl-Z stops it again")
    s.wait_for_prompt = True
    step(b"fg\n", [b"$ fg", b"spin | cat"], "and fg resumes it")
    s.wait_for_prompt = False
    time.sleep(0.5)
    # (had `fg` not resumed it, the shell would have said it is stopped before the key's echo)
    step(b"\x1a", [b"^Z", stopped], "it was running: Ctrl-Z stops it a third time")
    s.wait_for_prompt = True
    step(b"fg\n", [b"$ fg", b"spin | cat"], "fg for the last time")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x03", [b"^C", b"[exit -2002]", b"[exit -2002]"], "Ctrl-C ends every stage")
    s.wait_for_prompt = True
    step(b"print (len (jobs))\n", [b"$ print (len (jobs))", b"0"], "the table is empty")


def sec_busybox(s):
    step = s.step
    step_re = lambda send, want, what: expect_re(s, send, want, what)
    step(b"rmany = 0\n", [b"$ rmany = 0"], "a binding for the result of the job waited for below (`set` changes only a binding that exists)")
    # BusyBox applets (UV8): the real upstream programs, the subset in third_party/busybox/config
    cpus = os.environ.get("OS_SMP", "1").encode()
    step(b"busybox echo hello from busybox\n", [b"$ busybox echo hello from busybox", b"hello from busybox"], "an applet: echo")
    step(b"busybox seq 3\n", [b"$ busybox seq 3", b"1", b"2", b"3"], "an applet: seq")
    step(b"busybox basename /a/b/c.txt .txt\n", [b"$ busybox basename /a/b/c.txt .txt", b"c"], "an applet: basename")
    step(b"busybox dirname /a/b/c.txt\n", [b"$ busybox dirname /a/b/c.txt", b"/a/b"], "an applet: dirname")
    step(b"busybox wc -l lines.txt\n", [b"$ busybox wc -l lines.txt", b"%d lines.txt" % LINES_TXT_LINES], "an applet: wc")
    step(b"busybox head -n 2 lines.txt\n", [b"$ busybox head -n 2 lines.txt"] + LINES_HEAD2, "an applet: head")
    step(b"busybox cat hello.txt\n", [b"$ busybox cat hello.txt", b"hello, world"], "an applet: cat")
    # patterns are expanded by the shell (T126 item 3)
    step(b"echo *.txt\n", [b"$ echo *.txt", b"hello.txt lines.txt"], "a pattern in the working directory")
    step(b"echo s*/in*.txt\n", [b"$ echo s*/in*.txt", b"sub/inner.txt"], "a pattern with a directory component")
    step(b"busybox wc -l *.txt\n", [b"$ busybox wc -l *.txt", b"        1 hello.txt", b"        3 lines.txt", b"        4 total"], "a pattern given to an applet")
    step(b"echo /ho*/he*\n", [b"$ echo /ho*/he*", b"/home/hello.txt"], "an absolute pattern")
    step(b"echo *.nope\n", [b"$ echo *.nope", b"sh: no match for *.nope"], "a pattern that matches nothing")
    # redirection for programs (T126 item 2): a program's output to a file and its input from one
    step(b"busybox wc -l < lines.txt\n", [b"$ busybox wc -l < lines.txt", b"3"], "a program reading a file as its input")
    step(b"busybox sort -r lines.txt > /tmp/sorted.txt\n", [b"$ busybox sort -r lines.txt > /tmp/sorted.txt"], "a program writing a file")
    step(b"print (to-json (read-file /tmp/sorted.txt))\n", [b"$ print (to-json (read-file /tmp/sorted.txt))", b'"two\\nthree\\none\\n"'], "the file the program wrote")
    step(b"busybox tr a-z A-Z < hello.txt > /tmp/up.txt\n", [b"$ busybox tr a-z A-Z < hello.txt > /tmp/up.txt"], "a program reading and writing files")
    step(b"print (to-json (read-file /tmp/up.txt))\n", [b"$ print (to-json (read-file /tmp/up.txt))", b'"HELLO, WORLD\\n"'], "its output")
    step(b"busybox seq 100000 >> /tmp/up.txt\n", [b"$ busybox seq 100000 >> /tmp/up.txt"], "a program appending a larger output")
    step(b"print (len (read-file /tmp/up.txt))\n", [b"$ print (len (read-file /tmp/up.txt))", b"588908"], "the appended file is complete, written by the program itself")
    step(b"busybox seq 3 > /home/nope.txt\n", [b"$ busybox seq 3 > /home/nope.txt", b"sh: /home/nope.txt: permission denied"], "the image is not writable by redirection")
    step(b"busybox sort -r lines.txt\n", [b"$ busybox sort -r lines.txt", b"two", b"three", b"one"], "an applet: sort")
    step(b"busybox tail -n 1 lines.txt\n", [b"$ busybox tail -n 1 lines.txt", b"three"], "an applet: tail")
    step(b"busybox cut -c1-2 lines.txt\n", [b"$ busybox cut -c1-2 lines.txt", b"on", b"tw", b"th"], "an applet: cut")
    step(b"cat hello.txt | busybox tr a-z A-Z\n", [b"$ cat hello.txt | busybox tr a-z A-Z", b"HELLO, WORLD"], "an applet reading a pipe: tr")
    step(b"cat lines.txt | busybox uniq | busybox wc -l\n", [b"$ cat lines.txt | busybox uniq | busybox wc -l", b"3"], "two applets in a pipeline: uniq, wc")
    # (the digests are computed here, by Python, from the same file: an independent oracle)
    import hashlib
    hello = open(os.path.join(os.path.dirname(__file__), "..", "bootfs", "home", "hello.txt"), "rb").read()
    step(b"busybox md5sum hello.txt\n", [b"$ busybox md5sum hello.txt", hashlib.md5(hello).hexdigest().encode() + b"  hello.txt"], "an applet: md5sum")
    step(b"busybox sha256sum hello.txt\n", [b"$ busybox sha256sum hello.txt", hashlib.sha256(hello).hexdigest().encode() + b"  hello.txt"], "an applet: sha256sum")
    # regular expressions (the pregex crate behind regcomp): grep, sed, awk, expr
    step(b"busybox grep -n t lines.txt\n", [b"$ busybox grep -n t lines.txt", b"2:two", b"3:three"], "an applet: grep")
    step(b"busybox grep -c o lines.txt\n", [b"$ busybox grep -c o lines.txt", b"2"], "grep -c")
    step(b"busybox grep -E '^(one|three)$' lines.txt\n", [b"$ busybox grep -E '^(one|three)$' lines.txt", b"one", b"three"], "grep -E")
    step(b"busybox sed s/o/0/ lines.txt\n", [b"$ busybox sed s/o/0/ lines.txt", b"0ne", b"tw0", b"three"], "an applet: sed")
    step(b"busybox sed -n '/^t/p' lines.txt\n", [b"$ busybox sed -n '/^t/p' lines.txt", b"two", b"three"], "sed -n with an address")
    step(b"busybox awk '{ print NR \": \" $1 }' lines.txt\n", [b"$ busybox awk '{ print NR \": \" $1 }' lines.txt", b"1: one", b"2: two", b"3: three"], "an applet: awk")
    step(b"busybox expr 2 + 3\n", [b"$ busybox expr 2 + 3", b"5"], "an applet: expr")
    step(b"busybox expr foo : 'f\\(o*\\)'\n", [b"$ busybox expr foo : 'f\\(o*\\)'", b"oo"], "expr with a regular expression")
    step(b"busybox uname -s\n", [b"$ busybox uname -s", b"riscv-os"], "an applet: uname")
    step(b"busybox find . -name '*.txt' | busybox sort\n", [b"$ busybox find . -name '*.txt' | busybox sort", b"./hello.txt", b"./lines.txt", b"./sub/inner.txt"], "an applet: find (fnmatch and directories)")
    step(b"busybox ls -1\n", [b"$ busybox ls -1", b"hello.txt", b"lines.txt", b"sub"], "an applet: ls (sorted)")
    step(b"busybox ls -r | busybox cat\n", [b"$ busybox ls -r | busybox cat", b"sub", b"lines.txt", b"hello.txt"], "ls -r")
    step(b"busybox nproc\n", [b"$ busybox nproc", cpus], "an applet: nproc (reads /proc/cpuinfo)")
    step(b"busybox test -f hello.txt\n", [b"$ busybox test -f hello.txt"], "test: a file")
    step(b"busybox test -d hello.txt\n", [b"$ busybox test -d hello.txt", b"[exit 1]"], "test: not a directory")
    import base64
    step(b"busybox base64 hello.txt\n", [b"$ busybox base64 hello.txt", base64.b64encode(hello).strip()], "an applet: base64")
    step(b"busybox sha1sum hello.txt\n", [b"$ busybox sha1sum hello.txt", hashlib.sha1(hello).hexdigest().encode() + b"  hello.txt"], "an applet: sha1sum")
    step(b"busybox nosuchapplet\n", [b"$ busybox nosuchapplet", b"nosuchapplet: applet not found", b"[exit 127]"], "an unknown applet")

    # a pipeline has no count of stages (it was refused above 16: "too many commands in pipeline"), and a canonical line may be 4095 bytes
    # (it was cut at 255): twenty stages, every one of them the foreground job's, are ended by one Ctrl-C and none is left.
    # The first stage says a line and then waits for the terminal, so the line comes out of the last one when all twenty run: then the key is the
    # terminal's SIGINT to the foreground group, and each of the twenty says it ended by it.
    twenty = b" | ".join([b"busybox cat hello.txt -"] + [b"busybox cat"] * 19)
    step(twenty + b"\n", [b"$ " + twenty, hello.strip()], "a 20-stage pipeline")
    s.wait_for_prompt = False
    step(b"\x03", [b"^C"] + [b"[exit -2002]"] * 20, "Ctrl-C ends every one of the twenty stages")
    s.wait_for_prompt = True
    step_re(b"ps\n", [b"$ ps", b"PID STATE COMMAND", re.compile(rb"\d+ R sh"), re.compile(rb"\d+ R ps")], "none of the twenty is left")
    # the same key typed at once, while the stages are still being started (T31). Since SGN10 (OD486) a key is a signal at the moment it is typed and
    # not a byte the shell finds later: the line may not be started at all, or some stages end by the signal and one started after it ends by the end of
    # its input (status 0, which says nothing). So the count is not fixed; nothing but those statuses is said, and none of the twenty is left.
    step(twenty.replace(b" hello.txt -", b" -") + b"\n", [b"$ " + twenty.replace(b" hello.txt -", b" -")], "a 20-stage pipeline, interrupted at once")
    s.wait_for_prompt = False
    step(b"\x03", [b"^C"], "Ctrl-C while the stages are being started")
    ended = 0
    deadline = time.time() + base.TIMEOUT
    while not (s.partial == b"$ " and s.lines.empty()):
        if time.time() > deadline:
            fail(s, "no prompt after a Ctrl-C during the start of a pipeline")
        try:
            line = s.lines.get(timeout=1)
        except queue.Empty:
            continue
        ended += 1
        if line != b"[exit -2002]" or ended > 20:
            fail(s, f"Ctrl-C during the start of a pipeline: {line!r} ({ended})")
    s.wait_for_prompt = True
    step_re(b"ps\n", [b"$ ps", b"PID STATE COMMAND", re.compile(rb"\d+ R sh"), re.compile(rb"\d+ R ps")], "none of the twenty is left")
    # a 1000-byte line typed to a program in canonical mode comes back whole
    step(b"cat\n", [b"$ cat"], "cat reads the terminal")
    s.wait_for_prompt = False
    line = b"x" * 1000
    step(line + b"\n", [line, line], "a 1000-byte line is echoed and read by cat whole")
    step(b"\x03", [b"^C", b"[exit -2002]"], "Ctrl-C ends cat")
    s.wait_for_prompt = True
    step(b"busybox --list | busybox grep -x xargs\n", [b"$ busybox --list | busybox grep -x xargs", b"xargs"], "busybox --list names the applets")
    step_re(b"busybox --list | busybox wc -l\n", [b"$ busybox --list | busybox wc -l", re.compile(rb"8[0-9]|9[0-9]|1[0-9][0-9]")], "... the configured applets (the count follows scripts/busybox_configure.sh)")
    # programs that start programs (UV8, OD118): the shell is the broker, each program holds only what its starter held
    step(b"busybox env -i A=1 B=2\n", [b"$ busybox env -i A=1 B=2", b"A=1", b"B=2"], "env prints the environment it was given")
    step(b"busybox env FOO=bar busybox echo exec-works\n", [b"$ busybox env FOO=bar busybox echo exec-works", b"exec-works"], "env starts a program (exec)")
    step(b"busybox env FOO=bar busybox env | busybox grep FOO\n", [b"$ busybox env FOO=bar busybox env | busybox grep FOO", b"FOO=bar"], "the child gets the environment and the pipe")
    step(b"busybox env busybox false\n", [b"$ busybox env busybox false", b"[exit 1]"], "the child's exit status is the parent's")
    step(b"busybox env nosuchapplet\n", [b"$ busybox env nosuchapplet", b"env: can't execute 'nosuchapplet': No such file or directory", b"[exit 127]"], "starting what does not exist")
    step(b"busybox seq 3 | busybox xargs busybox echo got\n", [b"$ busybox seq 3 | busybox xargs busybox echo got", b"got 1 2 3"], "xargs runs a program on its input")
    step(b"busybox seq 3 | busybox xargs -n 1 busybox echo item\n", [b"$ busybox seq 3 | busybox xargs -n 1 busybox echo item", b"item 1", b"item 2", b"item 3"], "xargs runs it once per item (vfork and wait)")
    step(b"busybox seq 3 | busybox xargs -n 1 echo bare\n", [b"$ busybox seq 3 | busybox xargs -n 1 echo bare", b"bare 1", b"bare 2", b"bare 3"], "xargs runs a separate program (`echo`) by name")
    step_re(b"busybox printf '\\377\\n' | busybox xargs busybox echo | busybox od -b\n", [b"$ busybox printf '\\377\\n' | busybox xargs busybox echo | busybox od -b", re.compile(rb"0000000 +377 012 *"), b"0000002"], "an argument that is not UTF-8 reaches the program as it is")
    step(b"busybox find . -name '*.txt' -exec busybox echo found '{}' ';' | busybox sort\n", [b"$ busybox find . -name '*.txt' -exec busybox echo found '{}' ';' | busybox sort", b"found ./hello.txt", b"found ./lines.txt", b"found ./sub/inner.txt"], "find -exec")
    # the shell serves a program's requests while it reads that program's captured output (it used to wait for the library's timeout)
    step(b"cap = run { \"out\": \"capture\" } busybox find . -name hello.txt -exec busybox echo found '{}' ';'\n", [b"$ cap = run { \"out\": \"capture\" } busybox find . -name hello.txt -exec busybox echo found '{}' ';'"], "a captured program that starts a program")
    step(b"print $cap.status\n", [b"$ print $cap.status", b"0"], "... ends well")
    step(b"print $cap.out\n", [b"$ print $cap.out", b'["found ./hello.txt"]'], "... and its child's output is captured")
    step_re(b"busybox time busybox echo timed\n", [b"$ busybox time busybox echo timed", b"timed", re.compile(rb"real\t\d+m [\d.]+s"), re.compile(rb"user\t\d+m [\d.]+s"), re.compile(rb"sys\t\d+m [\d.]+s")], "time runs a program")
    # a calibration in the same boot: a fixed amount of guest work (200000 lines through a pipe), so that the spawn bound below is a ratio and
    # the spread of the CI runners (3.9 to 9.8 s for the same code, T174) drops out
    # (the order of the count and of `time`'s three lines is not fixed: `time` makes its standard error its standard output (`dup2`), which lets go of the
    # pipe's write end before it prints, as on any system, so `wc` may see the end, and print, first)
    cal = expect_unordered_re(s, b"busybox time busybox seq 200000 | busybox wc -l\n", b"$ busybox time busybox seq 200000 | busybox wc -l",
                              [re.compile(rb"real\t\d+m [\d.]+s"), re.compile(rb"user\t\d+m [\d.]+s"), re.compile(rb"sys\t\d+m [\d.]+s"), b"200000"],
                              "the calibration")
    m = re.fullmatch(rb"real\t(\d+)m ([\d.]+)s", cal[0])
    cal_secs = max(int(m.group(1)) * 60 + float(m.group(2)), 0.05)
    # the spawn rate: 100 programs started one after another by xargs (a `vfork`, a request to the shell, a launch, a wait each)
    got = step_re(b"busybox seq 100 | busybox time busybox xargs -n 1 busybox true\n",
                  [b"$ busybox seq 100 | busybox time busybox xargs -n 1 busybox true", re.compile(rb"real\t\d+m [\d.]+s"), re.compile(rb"user\t\d+m [\d.]+s"), re.compile(rb"sys\t\d+m [\d.]+s")],
                  "100 spawns")
    m = re.fullmatch(rb"real\t(\d+)m ([\d.]+)s", got[1])
    secs = int(m.group(1)) * 60 + float(m.group(2))
    print(f"spawn rate: 100 programs in {secs:.2f} s of guest time ({100 / max(secs, 0.01):.0f} per second); calibration {cal_secs:.2f} s, ratio {secs / cal_secs:.1f}", flush=True)
    # (12.9 s when the shell watched only the first program's spawn channel: a request from any other waited for a 100 ms timeout; what a
    # healthy kernel measures: at `RATIO_BOUND`)
    if secs > RATIO_BOUND * cal_secs:
        fail(s, f"100 spawns took {secs:.1f} s, {secs / cal_secs:.1f} times the calibration ({cal_secs:.2f} s); the bound is {RATIO_BOUND}")
    # the compat shell (SH7): BusyBox hush, which has a mode for systems that cannot fork. Each script's expected output is what the
    # host's own `sh` prints for it (an independent oracle).
    hush_scripts = [
        "echo a; echo b",
        "echo a | tr a-z A-Z",
        "x=$(echo sub); echo got $x",
        "for i in 1 2 3; do echo n$i; done",
        "f() { echo in f $1; }; f arg; f other",
        "(echo in subshell; exit 3); echo status $?",
        "case abc in a*) echo matched;; *) echo no;; esac",
        "false || echo or; true && echo and; ! false && echo not",
        "seq 5 | head -n 2 | tr 1 X",
        "seq 3 | while read n; do echo r$n; done",
        "i=0; while [ $i -lt 3 ]; do i=$((i+1)); done; echo $i",
        "export V=1; env | grep ^V=",
        "set -- a b c; echo $# $2 ${3}; shift; echo $@",
        "trap \"echo trapped\" EXIT; echo body",
        "sleep 1 & echo bg; wait; echo done",
        "echo ${HOME:-none} ${UNSET:-dflt}",
        "echo $((6*7)) $(echo nested $(echo deep))",
        "echo hello > /tmp/o; cat /tmp/o",
        "echo one > /tmp/o; echo two >> /tmp/o; cat /tmp/o",
        "seq 3 > /tmp/n; while read x; do echo got $x; done < /tmp/n",
        "{ echo a; echo b; } > /tmp/g; cat /tmp/g",
        "echo to-stderr 2> /tmp/e >&2; cat /tmp/e",
        "echo x > /tmp/h; { read l; echo got $l; } < /tmp/h",
    ]
    import subprocess as sp
    # (twice: the NOMMU-free build has two shells, hush and ash as `busybox sh`, which fork: OD247 gives a program 256 processes)
    for shname in ("hush", "sh"):
      for script in hush_scripts:
        want = sp.run(["/bin/sh", "-c", script], capture_output=True, text=True, env={"PATH": "/usr/bin:/bin", "HOME": "/home"}).stdout.splitlines()
        send = f"busybox {shname} -c '" + script.replace("'", "") + "'\n"
        step_re(send.encode(), [b"$ " + send.strip().encode()] + [re.compile(re.escape(w.encode())) for w in want], f"{shname}: " + script)
    # here-documents (T139): scripts with newlines, typed as ish strings (`\n` and `\t` are JSON escapes there)
    heredocs = [
        "cat <<EOF\\nhello $((1+2))\\nEOF\\n",
        "cat <<'EOF'\\nno $expansion $((1+2))\\nEOF\\n",
        "x=world\\ncat <<EOF | tr a-z A-Z\\nhello $x\\nEOF\\n",
        "cat <<-EOF\\n\\ttabbed\\n\\tEOF\\n",
        "cat <<A; cat <<B\\none\\nA\\ntwo\\nB\\n",
        "f() {\\n  if [ $1 = a ]; then\\n    echo is-a\\n  else\\n    echo not-a\\n  fi\\n}\\nf a\\nf b\\n",
        "for w in x y; do\\n  cat <<EOF\\nword $w\\nEOF\\ndone\\n",
    ]
    for shname in ("hush", "sh"):
      for script in heredocs:
        real = script.replace("\\n", "\n").replace("\\t", "\t")
        want = sp.run(["/bin/sh", "-c", real], capture_output=True, text=True, env={"PATH": "/usr/bin:/bin", "HOME": "/home"}).stdout.splitlines()
        send = f'busybox {shname} -c "' + script + '"\n'
        step_re(send.encode(), [b"$ " + send.strip().encode()] + [re.compile(re.escape(w.encode())) for w in want], f"{shname}: here-document script " + script[:30])
    # a program a subshell starts inherits the subshell's redirected output (an open file in the vfork child's table)
    step(b"busybox hush -c '{ busybox echo a; echo b; } > /tmp/g; busybox cat /tmp/g'\n", [b"$ busybox hush -c '{ busybox echo a; echo b; } > /tmp/g; busybox cat /tmp/g'", b"a", b"b"], "hush: a started program inherits a redirected file")
    # (globbing reads the working directory: the fixtures are hello.txt, lines.txt and sub/inner.txt)
    step(b"busybox hush -c 'echo *.txt; echo sub/*; echo nomatch*'\n", [b"$ busybox hush -c 'echo *.txt; echo sub/*; echo nomatch*'", b"hello.txt lines.txt", b"sub/inner.txt", b"nomatch*"], "hush: globs match what is there and stay as written when nothing is")

    # no depth limit of the shell's own (QDEF1): a chain of eight programs, each started by the one before, runs (what bounds it is the file servers'
    # accounts, sixteen deep, OD414)
    step(b"busybox env busybox env busybox env busybox env busybox env busybox env busybox env busybox env busybox echo eight\n",
         [b"$ busybox env busybox env busybox env busybox env busybox env busybox env busybox env busybox env busybox echo eight", b"eight"],
         "programs may start programs eight deep")
    # many live descendants of one program do not slow the shell: the shell watches each object once and is told which has news (a poll of every
    # descendant on every wakeup was quadratic for `xargs -P` or `make -j`). `ctest spawnmany` starts up to a hundred `busybox sleep 3600` and waits for them.
    def ps_rows():
        s.prompt()
        s.p.stdin.write(b"ps\n")
        s.p.stdin.flush()
        rows, header, deadline = [], False, time.time() + base.TIMEOUT
        while time.time() < deadline:
            if not s.lines.empty():
                l = s.next_line("ps")
                if l.startswith(b"PID"):
                    header = True
                elif header:
                    rows.append(l)
            elif header and s.partial == b"$ ":
                return rows
            else:
                time.sleep(0.002)
        fail(s, "ps did not finish")

    def meminfo():
        s.prompt()
        s.p.stdin.write(b"cat /proc/meminfo\n")
        s.p.stdin.flush()
        kv, header, deadline = {}, False, time.time() + base.TIMEOUT
        while time.time() < deadline:
            if not s.lines.empty():
                l = s.next_line("meminfo")
                m = re.fullmatch(rb"(\w+): +(\d+) kB", l)
                if m:
                    kv[m.group(1).decode()] = int(m.group(2))
                header = header or l.startswith(b"MemTotal")
            elif header and s.partial == b"$ ":
                return kv
            else:
                time.sleep(0.002)
        fail(s, "cat /proc/meminfo did not finish")

    free_before = meminfo()
    # (it asks for a hundred, and all of them start: a program's account on each file server has no limit of its own (QDEF2, OD409), so the connections of
    # its children are not what stops it.)
    step(b'many = spawn { "out": "discard" } ctest spawnmany 100 3600\n', [b'$ many = spawn { "out": "discard" } ctest spawnmany 100 3600'], "a program with many live descendants")
    # (the children sleep for an hour and live until the program is ended below: they used to sleep 30 s, and on a runner that starts 4 programs a second the first ones
    # were gone before the hundredth began, so that "steady" was reached at 5. The wait is for progress: it fails when no more have started for the harness's usual
    # time without one, not at a time counted from the start)
    deadline = time.time() + base.TIMEOUT
    live, same = 0, 0
    while same < 3:
        n = len([r for r in ps_rows() if r.endswith(b"busybox sleep 3600")])
        same = same + 1 if n == live and n >= 100 else 0
        if n > live:
            deadline = time.time() + base.TIMEOUT
        live = n
        if time.time() > deadline:
            fail(s, f"the descendants did not start: {live} live `busybox sleep 3600` (want 100, steady)")
        time.sleep(0.2)
    print(f"spawnmany: {live} live descendants of one program", flush=True)
    # (what a live `busybox sleep` costs the machine, all in: its own copy of the image's pages, its stack and first heap chunk, and what the shell, the file servers and the kernel keep for it; QDEF1 follow-up)
    free_after = meminfo()
    if "MemFree" not in free_before or "MemFree" not in free_after:
        fail(s, "cat /proc/meminfo gave no MemFree")
    spent = free_before["MemFree"] - free_after["MemFree"]
    print(f"spawnmany: MemFree {free_before['MemFree']} kB before, {free_after['MemFree']} kB after: {spent / max(live, 1):.0f} kB per live descendant "
          f"(Committed_AS {free_before.get('Committed_AS')} -> {free_after.get('Committed_AS')} kB)", flush=True)
    slowest = 0.0
    for _ in range(10):
        s.prompt()
        t0 = time.time()
        step(b"busybox true\n", [b"$ busybox true"], "a program started beside the hundred")
        s.prompt()
        slowest = max(slowest, time.time() - t0)
    print(f"{live} live descendants: slowest start of a program {slowest:.2f} s", flush=True)
    # (a second on a machine that starts programs at the rate of a laptop; on a slower one, five times what one start took in the spawn-rate step above)
    bound = max(1.0, 5 * secs / 100)
    if slowest >= bound:
        fail(s, f"with {live} live descendants the slowest `busybox true` took {slowest:.2f} s (bound {bound:.2f} s)")
    step(b"kill $many\n", [b"$ kill $many"], "end the program that started them")
    # (the chain ends with its root: the wait is for progress, as above, and fails when the number left has not fallen for the harness's usual time)
    left, deadline = live, time.time() + base.TIMEOUT
    while True:
        n = len([r for r in ps_rows() if r.endswith(b"busybox sleep 3600")])
        if n == 0:
            break
        if n < left:
            left, deadline = n, time.time() + base.TIMEOUT
        if time.time() > deadline:
            fail(s, f"what the program started is still running ({n} left) with none ended for {base.TIMEOUT:.0f} s after its end (the chain ends with its root)")
    step(b"set rmany = wait $many\n", [b"$ set rmany = wait $many"], "wait for it")


def sec_libc_signals_mmap(s):
    step = s.step
    step_re = lambda send, want, what: expect_re(s, send, want, what)
    # signals (S11, OD119): the same C program the host runs; its output (the host's) is the expected transcript
    expected = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "libc", "tests", "c", "signals.expected"), "rb").read().splitlines()
    step(b"ctest signals\n", [b"$ ctest signals"] + expected, "signals: the C library's subset, interrupted waits, signals between programs")
    # mmap of files (S11-MMAP): the same C program the host runs, its transcript (the host's, `mmap.expected`) the expected lines; then the Open POSIX Test
    # Suite's `mmap` and `munmap` conformance tests (fetched, pinned by sha256), whose host transcript is built by `posix_tests.py`
    mm = [l.encode() for l in expect("mmap")]
    step(b"ctest mmap\n", [b"$ ctest mmap"] + mm, "mmap: files private and shared, mprotect, msync, MAP_FIXED over a mapping, two processes")
    step(b"ctest mmap resize\n", [b"$ ctest mmap resize", b"grow under a shared mapping: ok", b"grow under a private mapping: ok", b"shrink under a private mapping: ok",
          b"errors: a directory EISDIR, an offset that overflows EOVERFLOW",
          b"exec: mmap ENOTSUP, mprotect of a private mapping EACCES, of a read-only private one EACCES", b"grow after it is unmapped: ok", b"shrink after it is unmapped: ok"],
         "mmap: neither kind of mapping stops its file from growing; nor does either stop it from shrinking (STR24: a cut is the content size's, ABI 36.0)")
    # a file on the disk volume (T316): fsd's page cache is a pager VMO per file; read-only and private mappings, coherent with read and write
    disk_exp = open(os.path.join(HERE_C, "mmap_disk.expected"), "rb").read().splitlines()
    step(b"ctest mmap disk /mnt/store\n", [b"$ ctest mmap disk /mnt/store"] + disk_exp, "mmap of a disk file: read-only and private mappings follow read, write and truncate (fsd's page cache, T316)")
    if posix_tests.fetched():
        pts = [l.encode() for l in expect("pts")]
        step(b"ctest pts\n", [b"$ ctest pts"] + pts, "the Open POSIX Test Suite's mmap and munmap tests: the verdict of each as on a Linux host")
    else:
        print("the Open POSIX Test Suite is not fetched (make fetch-third-party): its step is skipped", flush=True)
    # SGN12: the two signal and timer cases that `exec` another program, which the suite has none to give them (their verdicts alone)
    if posix_tests.fetched():
        step(b"ctest pts programs\n", [b"$ ctest pts programs", b"Test PASSED", b"sigaltstack/9-1: exit 0", b"timer_create/9-1: exit 0", b"pts: 2 of 2 passed"],
             "the Open POSIX cases that exec: an alternate stack is gone and a timer deleted in the new program")


def sec_pshared(s):
    step = s.step
    step_re = lambda send, want, what: expect_re(s, send, want, what)
    # process-shared synchronisation (OF5): a shared mutex, condition variable, barrier, read-write lock and semaphore between a process and its forked child, a named
    # semaphore, robust mutexes (EOWNERDEAD and the rest) and broadcasts by requeue: the same C program as the host's, whose transcript (a Linux host's, `pshared.expected`) the
    # expected lines are. The shell test boots at OS_SMP harts (CI: the smp-2 and smp-4 runs of it).
    ps = [l.encode() for l in expect("pshared_c")]
    step(b"ctest pshared\n", [b"$ ctest pshared"] + ps, "pshared: a shared mutex, condition variable, barrier, read-write lock and semaphore between two processes, a named semaphore, robust mutexes")
    # the Open POSIX tests of the same interfaces, once the group has been run against the fetched suite (its transcript is then committed: `posix_tests.py --pshared-write`)
    if posix_tests.fetched():
        pg = expect("pshared")
        if pg is not None:
            step(b"ctest pts pshared\n", [b"$ ctest pts pshared"] + [l.encode() for l in pg], "the Open POSIX Test Suite's process-shared tests: the verdict of each as on a Linux host")
        else:
            print("the Open POSIX process-shared group has no committed transcript (pts.pshared.expected): its step is skipped", flush=True)


def sec_threads(s):
    step = s.step
    step_re = lambda send, want, what: expect_re(s, send, want, what)
    # the allocator under threads (LSC1): eight threads allocate, free and pass blocks to each other, then eight more; the host's transcript (`malloc.expected`)
    mc = [l.encode() for l in expect("malloc")]
    step(b"ctest malloc\n", [b"$ ctest malloc"] + mc, "malloc under threads: mixed sizes, aligned blocks, realloc and frees across threads")
    # the descriptor table under threads (LSC2): a thread inside a read blocks nothing of another's, descriptors share a description, the table grows; the host's transcript
    ft = [l.encode() for l in expect("fdthreads")]
    step(b"ctest fdthreads\n", [b"$ ctest fdthreads"] + ft, "the fd table under threads: open, stat, dup and close while another thread is inside a read; 2000 descriptors; writers on one description")


def sec_limits(s):
    step = s.step
    step_re = lambda send, want, what: expect_re(s, send, want, what)
    # the C library's tables have no count (LLIM2, OD406): 2000 streams, 1000 atexit handlers, thousands of thread keys, select past 1023, 200 popens; a Linux host's transcript (`limits.expected`)
    lm = [l.encode() for l in expect("limits")]
    step(b"ctest limits\n", [b"$ ctest limits"] + lm, "the C library's tables have no count: streams, atexit handlers, thread keys, select past 1023, popen streams")


def sec_files_paths(s):
    step = s.step
    step_re = lambda send, want, what: expect_re(s, send, want, what)
    # a file's data as two processes see it (SIO4): on the disk volume a read and a write inside the size are calls on the file's pages (no message); in
    # /tmp they are the protocol's. The host's transcript (`files.expected`) both times.
    fl = [l.encode() for l in expect("files")]
    for where in ("/mnt/store", "/tmp"):
        step(f"ctest files {where}\n".encode(), [f"$ ctest files {where}".encode()] + fl, f"two processes and one file in {where}: writes seen at once, appends whole, truncation, mtime, open modes")
    # paths are Linux's (IOL1, OD410): 100 nested directories of 39-byte names, a 4095-byte link target, an expansion of 6000 bytes, ENAMETOOLONG, pathconf;
    # in memfsd's /tmp and on the disk volume (doofs); a Linux host's transcript (`paths.expected`)
    pa = [l.encode() for l in expect("paths")]
    for where in ("/tmp", "/mnt/store"):
        step(f"ctest paths {where}\n".encode(), [f"$ ctest paths {where}".encode()] + pa, f"paths in {where}: PATH_MAX 4096, no count of components, links of 4095 bytes, ENAMETOOLONG, pathconf")


def sec_rwlock_chain(s):
    step = s.step
    step_re = lambda send, want, what: expect_re(s, send, want, what)
    # who has a read-write lock next (LSC3): writers are preferred unless the attribute says readers; a Linux host's transcript (`rwlock.expected`)
    rw = [l.encode() for l in expect("rwlock")]
    step(b"ctest rwlock\n", [b"$ ctest rwlock"] + rw, "read-write locks: writer preference, reader preference, the wakes of an unlock and of a writer that gives up")
    step(b"ctest signals killparent\n", [b"$ ctest signals killparent", b"[exit -1]"], "a program ends the one that started it (SIGKILL through the shell, while the shell waits for it)")


def sec_env_proc(s):
    step = s.step
    step_re = lambda send, want, what: expect_re(s, send, want, what)
    step(b"r = 0\n", [b"$ r = 0"], "a binding for the results of the jobs waited for below (`set` changes only a binding that exists)")
    # a child holds no more than the program that started it: `ls` is trusted (a root and the volume) when the shell starts it,
    # but not when `busybox`, which holds neither, starts it
    step(b"busybox env /bin/ls /\n", [b"$ busybox env /bin/ls /", b"/bin/ls: /: not found", b"[exit 1]"], "a trusted program started by an untrusted one gets no root")
    step(b"busybox env /bin/ls /mnt/store\n", [b"$ busybox env /bin/ls /mnt/store", b"/bin/ls: /mnt/store: not found", b"[exit 1]"], "... and no volume")
    step(b"busybox env /bin/probe\n", [b"$ busybox env /bin/probe", b"open /etc/trusted: -108", b"open ../x: -108", b"write ./f: -3",
                      b"clone: ok", b"clone all: -3", b"root: absent", b"dev null: 0", b"dev zero: 0", b"tmp: 0", b"spawn: 0"],
         "a child started by a program sees what a program started by the shell sees")
    # Ctrl-C ends the whole chain, not only the program the shell started
    step(b"busybox env busybox sleep 100\n", [b"$ busybox env busybox sleep 100"], "a program that has started a program")
    s.wait_for_prompt = False
    time.sleep(0.5)
    step(b"\x03", [b"^C", b"[exit -2002]"], "Ctrl-C ends it")
    s.wait_for_prompt = True
    step_re(b"ps\n", [b"$ ps", b"PID STATE COMMAND", re.compile(rb"\d+ R sh"), re.compile(rb"\d+ R ps")], "nothing it started is left running")
    # a background job asks for a program while the shell sits at its prompt: it is served, and the job ends
    # (the job's PID ends as the program `env` became: since SGN9 an `exec` is true, and `ps` shows the new program's arguments, as on Linux)
    step(b'bg = spawn { "out": "discard" } busybox env busybox echo hi\n', [b'$ bg = spawn { "out": "discard" } busybox env busybox echo hi'], "a background job that starts a program")
    time.sleep(1.0)
    step_re(b"ps\n", [b"$ ps", b"PID STATE COMMAND", re.compile(rb"\d+ R sh"), re.compile(rb"\d+ Z busybox echo hi"), re.compile(rb"\d+ R ps")], "it was served while the shell was idle")
    step(b"set r = wait $bg\n", [b"$ set r = wait $bg"], "wait for it")
    # a program may signal what its scope holds, or a scope nested in it (OD441 (1), INVARIANTS SV2; since SGN7 signals go by scope and not by chain). The shell's
    # own programs are one scope; what `confine` runs is in a new one, and from there the job is not there
    step(b'j2 = spawn { "out": "discard" } spin\n', [b'$ j2 = spawn { "out": "discard" } spin'], "another background job")
    time.sleep(0.5)
    rows = step_re(b"ps\n", [b"$ ps", b"PID STATE COMMAND", re.compile(rb"\d+ R sh"), re.compile(rb"\d+ R spin"), re.compile(rb"\d+ R ps")], "its pid")
    spid = rows[3].split()[0]
    confined = b'confine { "/home": "r" } do busybox kill -TERM ' + spid + b" end"
    step_re(confined + b"\n", [b"$ " + confined, re.compile(rb"kill: can't kill pid \d+: No such process"), b"[exit 1]"], "a program cannot signal one outside its scope")
    step(b"busybox kill -TERM " + spid + b"\n", [b"$ busybox kill -TERM " + spid], "a program of the same scope ends it")
    step(b"set r = wait $j2\n", [b"$ set r = wait $j2"], "wait for it")
    # a pipeline that fails to start inside a foreground pipeline shares its group: only the stages of its own that started are ended
    outer = b"busybox hush -c 'echo a; sleep 2; echo b' | each @ l do try do busybox sleep 1 | nosuch end catch e do print $l end end"
    step(outer + b"\n", [b"$ " + outer, b"a", b"b"], "the outer pipeline lives through an inner one that could not start")

    # /proc (UV6): each file read by a real program (`ps`, `free`, `nproc`, `cat`); only this session's programs are listed
    cpus = os.environ.get("OS_SMP", "1").encode()

    step(b"nproc\n", [b"$ nproc", cpus], "nproc counts /proc/cpuinfo")
    step_re(b"cat /proc/cpuinfo\n", [b"$ cat /proc/cpuinfo"] + [x for i in range(int(cpus)) for x in (f"processor\t: {i}".encode(), b"")], "cpuinfo has a stanza per hart")
    # (QDEF1: the limit in force, which here is the machine's commit limit: the session job and its `apps` job have none of their own)
    got = step_re(b"free\n", [b"$ free", b"total used free", re.compile(rb"\d+ \d+ \d+"), b"limit committed cache swap-total swap-free", re.compile(rb"\d+ \d+ \d+ 0 0")], "free reads /proc/meminfo")
    total, used, free = (int(x) for x in got[2].split())
    if used + free != total or used == 0:
        fail(s, f"free: {got[2]!r} does not add up")
    got = step_re(b"cat /proc/meminfo\n", [b"$ cat /proc/meminfo", re.compile(rb"MemTotal: +\d+ kB"), re.compile(rb"MemFree: +\d+ kB"), re.compile(rb"MemAvailable: +\d+ kB"), re.compile(rb"CommitLimit: +\d+ kB"), re.compile(rb"Committed_AS: +\d+ kB"), re.compile(rb"Cached: +\d+ kB"), re.compile(rb"SwapTotal: +0 kB"), re.compile(rb"SwapFree: +0 kB")], "meminfo")
    mem_total, commit_limit = (int(got[i].split()[1]) for i in (1, 4))
    if mem_total != commit_limit or not 131072 <= mem_total <= 524288 or total != mem_total:
        fail(s, f"meminfo: MemTotal {mem_total} kB, CommitLimit {commit_limit} kB and free's {total}: wanted all three equal, between 131072 and 524288 kB on the 512 MiB machine")
    step_re(b"cat /proc/uptime\n", [b"$ cat /proc/uptime", re.compile(rb"\d+\.\d\d 0\.00")], "uptime")
    step_re(b"cat /proc/loadavg\n", [b"$ cat /proc/loadavg", re.compile(rb"0\.00 0\.00 0\.00 2/\d+ \d+")], "loadavg: the shell and cat are running")
    # a program sees itself and nothing else: not the services, not other sessions
    step_re(b"ps\n", [b"$ ps", b"PID STATE COMMAND", re.compile(rb"\d+ R sh"), re.compile(rb"\d+ R ps")], "ps lists itself and nothing outside the session")
    step(b'j = spawn { "out": "discard" } spin\n', [b'$ j = spawn { "out": "discard" } spin'], "a background program")
    time.sleep(0.5)
    rows = step_re(b"ps\n", [b"$ ps", b"PID STATE COMMAND", re.compile(rb"\d+ R sh"), re.compile(rb"\d+ R spin"), re.compile(rb"\d+ R ps")], "ps lists a background job, in pid order")
    pid = rows[3].split()[0]
    if not int(rows[2].split()[0]) < int(pid) < int(rows[4].split()[0]):
        fail(s, "ps rows are not in pid order")
    step_re(b"cat /proc/" + pid + b"/status\n", [b"$ cat /proc/" + pid + b"/status", b"Name:\tspin", b"State:\tR", b"Pid:\t" + pid, re.compile(rb"PPid:\t\d+")], "a program's status")
    step(b"cat /proc/" + pid + b"/stat\n", [b"$ cat /proc/" + pid + b"/stat", pid + b" (spin) R"], "a program's stat")
    step(b"ls /proc/" + pid + b"\n", [b"$ ls /proc/" + pid, b"cmdline", b"environ", b"stat", b"status"], "a program's directory")
    step(b"kill $j\n", [b"$ kill $j"], "end the background program")
    step(b"set r = wait $j\n", [b"$ set r = wait $j"], "wait for it")
    step(b"cat /proc/" + pid + b"/status\n", [b"$ cat /proc/" + pid + b"/status", b"cat: /proc/" + pid + b"/status: not found", b"[exit 1]"], "a waited-for program is gone from /proc")
    step_re(b"ps\n", [b"$ ps", b"PID STATE COMMAND", re.compile(rb"\d+ R sh"), re.compile(rb"\d+ R ps")], "ps after the job is gone")
    # an ended program that has not been waited for is shown as Z, with its exit code, until it is
    step(b'e = spawn { "out": "discard" } echo hi\n', [b'$ e = spawn { "out": "discard" } echo hi'], "a program that ends at once")
    time.sleep(0.5)
    rows = step_re(b"ps\n", [b"$ ps", b"PID STATE COMMAND", re.compile(rb"\d+ R sh"), re.compile(rb"\d+ Z echo hi"), re.compile(rb"\d+ R ps")], "ps shows an ended program as Z")
    zpid = rows[3].split()[0]
    step_re(b"cat /proc/" + zpid + b"/status\n", [b"$ cat /proc/" + zpid + b"/status", b"Name:\techo", b"State:\tZ", b"Pid:\t" + zpid, re.compile(rb"PPid:\t\d+"), b"ExitCode:\t0"], "a Z program's status")
    step(b"set r = wait $e\n", [b"$ set r = wait $e"], "wait for it")
    step_re(b"ps\n", [b"$ ps", b"PID STATE COMMAND", re.compile(rb"\d+ R sh"), re.compile(rb"\d+ R ps")], "ps once it is waited for")

    # a program's arguments and environment at Linux's size (LLIM3, OD408): the startup message and the spawn request carry strings in a VMO. ish sets 40 variables (its `$env`
    # binding: they end with this session) and a program started by it is given all of them; and `busybox sh -c` makes one command line of 131,072 words (262,143 bytes: the strings
    # of a request are over the 32 KiB that go inline, and each is far under Linux's 131,072) for a program started through libc's `posix_spawn`, the shell's spawn service and the launcher.
    # (The ticket's `/bin/echo "$x"` of 200,000 bytes is ONE argument: Linux refuses it with E2BIG over MAX_ARG_STRLEN, and so does this system; the words are many.)
    for i in range(40):
        step(f"set env.V{i} = '{i}'\n".encode(), [f"$ set env.V{i} = '{i}'".encode()], f"set env.V{i}")
    step_re(b"busybox env | busybox wc -l\n", [b"$ busybox env | busybox wc -l", re.compile(rb"([4-9][0-9]|[1-9][0-9][0-9]+)")], "a program is given 40 environment variables and the shell's own (the startup message held 16)")
    doubling = b"for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17; do x=\"$x $x\"; done"
    cmd = b"busybox sh -c 'x=a; " + doubling + b"; /bin/echo $x' | busybox wc -c"
    step(cmd + b"\n", [b"$ " + cmd, b"262144"], "a program is started with 131,072 arguments of 262,143 bytes (their strings in a VMO) and prints them all")


def sec_cwd(s):
    """T18 (OD495): a program may write where it can see. Its working directory is writable unless the place is read-only or its starter's is,
    inside `confine` as outside; `ish`'s own `>` follows the same rule. (Self-contained: it works in `/tmp/t18` and removes it.)"""
    step = s.step

    def run(line, *want, what):
        step(line.encode() + b"\n", [b"$ " + line.encode()] + [w.encode() for w in want], what)

    def rights(dot):
        entries = [("/", "r"), (".", dot), ("/dev", "rw"), ("/tmp", "rw"), ("/run", "rw"), ("/proc", "r"), ("/svc", "r")]
        return "[" + ",".join(f'{{"path":"{p}","rights":"{r}"}}' for p, r in entries) + "]"

    # (what is made is a directory: `touch` cannot make a file here, the C library having no `utimensat`)
    refused = lambda name: (f"mkdir: can't create directory '{name}': Permission denied", "[exit 1]")

    run("cd /tmp", what="cd to the shell's /tmp")
    run("busybox mkdir t18 t18/sub", what="a program makes directories in its working directory")
    run("cd t18", what="cd into the new directory")
    run("ns", rights("rw"), what="ns: the working directory is writable where it may be written")
    # a BusyBox script: its own `>`, programs it starts, a `fork` child and an `exec`ed program, before and after `cd`
    run("busybox sh -c 'echo a > f1; cp f1 f2; cd sub; echo b > f3; cp f3 f4'", what="a BusyBox script writes, and so do its programs, after cd too")
    run("cat f2 sub/f4", "a", "b", what="what they wrote is there")
    run("busybox sh -c '(echo c > forked); cp forked forked2; exec cp forked execd'", what="a fork child and an exec'ed program write")
    run("cat forked2 execd", "c", "c", what="and what they wrote is there")
    # an ish script: its own `>` and `>>`, and a program it starts, before and after `cd`
    run("echo hi > g1", what="ish's own > in the working directory")
    run("busybox mkdir g2", what="a program ish starts writes there")
    run("if true do cd sub; echo ho > g3; echo hum >> g3; busybox mkdir g4; cd .. end", what="and in a subdirectory, after cd")
    run("cat g1 sub/g3", "hi", "ho", "hum", what="what ish wrote is there")
    run("busybox ls -1d g2 sub/g4", "g2", "sub/g4", what="and what its programs made")
    step(b"probe\n", [b"$ probe", b"open /etc/trusted: -108", b"open ../x: -108", b"write ./f: 0", b"clone: ok", b"clone all: -3",
                      b"root: absent", b"dev null: 0", b"dev zero: 0", b"tmp: 0", b"spawn: 0"], "a native program writes in its working directory")
    # inside `confine` the working directory is as writable as outside it; a grant that names it (as `.` or in full) is the program's `.` too,
    # with the rights it names, and what an outer block names stays
    run('confine { "/home": "r" } do busybox mkdir c1 end', what="inside confine the working directory is writable")
    run('confine { ".": "rw" } do busybox mkdir c2 end', what="a grant of `.` with rw")
    run('confine { "/tmp/t18": "rw" } do busybox mkdir c3 end', what="a grant of the working directory by its full path, rw")
    run('confine { ".": "r" } do busybox cat f1 end', "a", what="a grant of `.` read-only: the program starts and reads")
    run('confine { ".": "r" } do busybox mkdir n1 end', *refused("n1"), what="... and may not write")
    run('confine { "/tmp/t18": "r" } do busybox cat f1 /tmp/t18/f1 end', "a", "a", what="a grant by full path: the program has it under both names")
    run('confine { "/tmp/t18": "r" } do busybox mkdir n2 end', *refused("n2"), what="... and neither may be written: `.`")
    run('confine { "/tmp/t18": "r" } do busybox mkdir /tmp/t18/n3 end', *refused("/tmp/t18/n3"), what="... nor by its path")
    # no more than the starter has: the directory itself can be written, the program's starter may not
    run('confine { ".": "r" } do busybox env busybox env busybox mkdir n4 end', *refused("n4"), what="a program's program gets no more than its starter")
    run('confine { ".": "r" } do busybox sh -c "cd sub; sh -c \'mkdir n5\'" end', *refused("n5"), what="... after cd either")
    run('confine { ".": "r" } do confine { "/tmp/t18/sub": "r" } do busybox mkdir n6 end end', *refused("n6"), what="an inner block does not lift it")
    run('confine { ".": "r" } do confine { ".": "rw" } do ls end end', "sh: confine: permission denied", what="nor may an inner block widen it")
    run('confine { ".": "r" } do confine { "/tmp/t18": "rw" } do ls end end', "sh: confine: permission denied", what="... nor by its full path")
    run('confine { ".": "r" } do confine { "/tmp/t18/sub": "rw" } do ls end end', "sh: confine: permission denied", what="... nor a directory below it")
    run('confine { ".": "r" } do busybox sh -c "(echo x > n7a); exec mkdir n8a" end', "sh: can't create n7a: Permission denied",
        *refused("n8a"), what="nor a fork child, nor an exec'ed program")
    run('confine { ".": "r" } do cd sub; busybox mkdir n9 end', *refused("n9"), what="`.` is the working directory the program starts in")
    run("cd /tmp/t18", what="back from sub")
    run("cd /tmp", what="cd to /tmp")
    run('confine { "/tmp": "rw" } do cd t18; busybox mkdir n10 end', what="a grant naming /tmp as the working directory still holds after cd")
    run("cd /tmp/t18", what="back from /tmp")
    run('confine { "sub": "r" } do ls end', "sh: confine: sub: a grant is an absolute path or `.`", what="another relative grant is refused, and says why")
    # what is made is charged to the program's account: one at its limit is refused (the programs of the session share 6 MiB)
    run("busybox sh -c 'dd if=/dev/zero of=big bs=512k count=16 2>&1 | grep -c writing'", "1", what="a program at its account's limit cannot make more")
    run("busybox sh -c 'n=$(wc -c < big); rm big; test $n -ge 1048576 -a $n -le 6291456 && echo held'", "held", what="... and what it made is no more than the limit")
    # the shell's own actions obey the block as the programs do (T426): not reached reads as not found, read-only refuses a write
    # (by relative names: a program's own `/tmp` is private)
    run("cd /tmp; busybox mkdir t18o t18o/sub; cd t18", what="a place no block here is entered in")
    run("busybox ln -s sub l18", what="and a link: the shell follows none, in a block or out")
    run('confine { ".": "r" } do echo x > f9 end', "sh: f9: permission denied", what="ish's own > obeys the block")
    run('confine { ".": "r" } do echo x >> f1 end', "sh: f1: permission denied", what="and >>")
    run('confine { ".": "r" } do write-file f9 x end', "sh: f9: permission denied", what="and write-file")
    run('confine { ".": "r" } do echo (trim (read-file f1)) end', "a", what="it reads what the block reaches")
    run('confine { ".": "r" } do echo (read-file /etc/trusted) end', "sh: /etc/trusted: not found", what="and nothing else")
    run('confine { ".": "r" } do cat < /etc/trusted end', "sh: /etc/trusted: not found", what="nor by <")
    run('confine { ".": "r" } do import /etc/trusted end', "sh: import /etc/trusted: not found", what="nor by import")
    run('confine { ".": "r" } do echo /etc/* end', "sh: no match for /etc/*", what="nor by a glob")
    run('confine { ".": "r" } do cd /etc; cd ..; cd l18; echo (pwd) end', "cd: /etc: not found", "cd: ..: not found", "cd: l18: not found", "/tmp/t18", what="cd goes only where the block reaches, `..` and links included")
    run('confine { "/tmp/t18o": "r" } do cd /tmp/t18o/sub; busybox mkdir n end', *refused("n"), what="below a read-only grant a program's `.` is read-only too")
    run('confine { "/home": "r" } do cd /home; echo x > f end; echo (pwd)', "sh: f: permission denied", what="after cd the grant's rights hold")
    run("echo (pwd)", "/tmp/t18", what="and the cd ends with the block")
    run('confine { "/home": "r" } do busybox echo kept > kept; cd /home end; cat kept', "kept", what="a redirection is where it was made, not where the block left")
    run('confine { ".": "r" } do echo narrowed end > out18; cat out18', "narrowed", what="what was opened before the block stays usable")
    run('confine { "/tmp/t18o": "r" } do cd /tmp/t18o; busybox echo x end > out18; echo (trim (read-file out18))', "x", what="a redirection opened before the block is not moved by a cd inside it")
    run("echo /tmp/t18o/out*", "sh: no match for /tmp/t18o/out*", what="... so nothing was written where the block may only read")
    run('confine { ".": "r" } do defer do echo x > f9 end end', "sh: f9: permission denied", what="a defer runs within the block")
    run('confine { ".": "r" } do spawn write-file f9 x end', "sh: f9: permission denied", what="so does a job's shell command")
    run('f = confine { ".": "r" } do ok (@ do echo x > f9 end) end; call $f', "sh: a function was made in a `confine` block that has ended", what="a function does not leave its block")
    run("write-file /tmp/t18o/lib.ish 'x = 1'; a = import /tmp/t18o/lib.ish; confine { \".\": \"r\" } do import /tmp/t18o/lib.ish end", "sh: import /tmp/t18o/lib.ish: not found", what="nor is a file imported outside to be had inside")
    run("busybox ls f9", "ls: f9: No such file or directory", "[exit 1]", what="none of them wrote")
    run("cd /home", what="away from /tmp")
    run('confine { "/home": "r" } do echo x > /tmp/t18/f9 end', "sh: /tmp/t18/f9: not found", what="the session's /tmp is not a block's unless it names it")
    run('confine { "/home": "r" } do confine { "/tmp/t18": "r" } do ls end end', "sh: confine: permission denied", what="and an inner block cannot name it through the programs' own /tmp")
    run("cd /tmp/t18", what="back")
    run("busybox rm -r l18 kept out18; cd /tmp; busybox rm -r t18o; cd t18", what="removed")
    # the root is read-only and `/tmp` below it is not
    run("cd /", what="cd to the root")
    run("busybox mkdir n0", *refused("n0"), what="nothing is made at the root")
    run("busybox mkdir tmp/t18-root", what="and what lies under it in /tmp is written")
    run("busybox rm -r tmp/t18-root", what="and removed")
    run('confine { "/mnt/store": "r" } do confine { "/mnt/store": "rw" } do ls end end', "sh: confine: permission denied", what="nor a volume an outer block granted read-only")
    run('confine { "/mnt": "r" } do confine { "/mnt/store": "r" } do ls end end', "sh: confine: permission denied", what="nor a volume through `/mnt`, which holds none")
    run('confine { "/": "r" } do confine { "/mnt/store": "r" } do ls end end', "sh: confine: permission denied", what="... nor through `/`")
    run('confine { "/mnt/store": "rw" } do confine { "/mnt/store": "r" } do echo narrowed end end', "narrowed", what="and a volume may still be narrowed")
    # `/home` is part of the boot image: refused to all
    run("cd /home", what="cd to /home")
    run("ns", rights("r"), what="ns: a read-only place is mounted read-only")
    run("busybox mkdir n7", *refused("n7"), what="a program may not write in /home")
    run("busybox sh -c 'echo x > n8'", "sh: can't create n8: Permission denied", "[exit 1]", what="nor a BusyBox script")
    run("echo x > n9", "sh: n9: permission denied", what="nor ish's own >")
    run('confine { ".": "rw" } do ls end', "sh: confine: permission denied", what="confine cannot grant what may not be written")
    # `/run` is writable too, and `ish`'s own `>` follows the rule there
    run("echo run > /run/t18", what="ish's own > under /run")
    run("cat /run/t18", "run", what="... wrote it")
    run("cd /run", what="cd to /run")
    run("busybox rm t18", what="a program removes it from its working directory")
    run("cd /tmp", what="back to /tmp")
    run("busybox rm -r t18", what="the directory is removed")
    run("cd /home", what="back home")


def sec_one_table(s):
    """OT3 (OD498; S4-SPEC amendment 2026-12-30 (seventh)): the shell writes a bundle for what it starts, so that `isatty` is right for each of
    0, 1 and 2, `>[2=1]` is one description, and the working directory travels with it. (Self-contained: it works in `/tmp/ot3`.)"""
    step = s.step

    def run(line, *want, what):
        step(line.encode() + b"\n", [b"$ " + line.encode()] + [w.encode() for w in want], what)

    run("busybox sh -c '[ -t 2 ] && echo tty >&2' | cat", "tty", what="output a pipe, error the terminal")
    run("cd /tmp; busybox mkdir ot3; cd ot3", what="a directory to work in")
    run("busybox sh -c '[ -t 2 ] || echo no' >[2] e", "no", what="error a file, output the terminal")
    run("busybox sh -c '[ -t 0 ] && [ -t 1 ] && [ -t 2 ] && echo all'", "all", what="all three are the terminal at the prompt")
    run("echo x | busybox sh -c '[ -t 0 ] || a=in; [ -t 1 ] || b=out; [ -t 2 ] && c=err; echo $a $b $c' | cat", "in out err",
        what="in the middle of a pipeline input and output are not the terminal, error is")
    run("busybox sh -c 'echo a; echo b >&2' >[2=1] | cat", "a", "b", what=">[2=1] into a pipe keeps the order")
    run("busybox sh -c 'echo a; echo b >&2; echo c' > o >[2=1]", what=">[2=1] into a file")
    run("cat o", "a", "b", "c", what="is one description: nothing of one stream overwrites the other")
    run("busybox pwd", "/tmp/ot3", what="a program started after cd is in that directory")
    run("cd /tmp; busybox rm -r ot3; cd /home", what="removed, and back home")


def sec_streams(s):
    """OT2: native commands run on the C library's start. A native program a C program starts has its starter's descriptors (0 to 2 and higher) and its
    starter's directory, after any `chdir` (T18, OD495). (Self-contained: it works in `/tmp/o2` and removes it.)"""
    step = s.step

    def run(line, *want, what):
        step(line.encode() + b"\n", [b"$ " + line.encode()] + [w.encode() for w in want], what)

    def probe(write):
        return ["open /etc/trusted: -108", "open ../x: -108", f"write ./f: {write}", "clone: ok", "clone all: -3", "root: absent",
                "dev null: 0", "dev zero: 0", "tmp: 0", "spawn: 0"]

    def probe_confined(line, times, what):
        """`probe` under a read-only grant: it may not write where it was started; what else it is given is the grant's business, not this test's."""
        names = [b"open /etc/trusted", b"open ../x", b"write ./f", b"clone", b"clone all", b"root", b"dev null", b"dev zero", b"tmp", b"spawn"]
        want = [b"$ " + line.encode()] + [b"write ./f: -3" if n == b"write ./f" else re.compile(re.escape(n) + rb": .*") for n in names] * times
        expect_re(s, line.encode() + b"\n", want, what)

    run("cd /tmp", what="cd to /tmp")
    run("busybox mkdir o2 o2/sub o2/sub/deep", what="directories for the programs to work in")
    run("cd o2", what="cd into it")
    # a C program's redirections reach a native program
    run("busybox sh -c '/bin/ls > out; echo $?; cat out'", "0", "out", "sub/", what="a native program's output goes to its starter's file")
    run("busybox sh -c 'echo hello > h; /bin/cat < h'", "hello", what="a native program reads its starter's file")
    run("busybox sh -c '/bin/echo x > /dev/null; echo $?; /bin/cat < /dev/null; echo $?'", "0", "0", what="and /dev/null")
    run("busybox sh -c 'cd /tmp; echo z > zz; /bin/ls'", "zz", what="after cd a native program is where its starter is")
    run("busybox sh -c '/bin/echo x | /bin/cat; /bin/ls >> app; /bin/ls >> app; cat app'", "x", *(["app", "h", "out", "sub/"] * 2),
        what="a pipe, and appends: the file holds both listings")
    run("busybox sh -c '/bin/probe fd 3 3> f3; cat f3'", "written to 3", what="a descriptor above 2")
    run("ctest inherit nativefd /tmp", "ok: a native program writes to descriptor 3 (posix_spawn, adddup2)", what="and posix_spawn's adddup2")
    run("busybox sh -c 'seq 100000 > big; (/bin/cat big; echo $? > st) | head -n 1; cat st; rm big st'", "1", "141",
        what="a native program whose reader has gone ends as a C program does")
    run("busybox sh -c 'seq 100000 > big'", what="a long file")
    run("cat big | busybox head -n 1", "1", what="and in the shell's own pipeline it is no failure")
    run("busybox rm big", what="removed")
    # T18: the starter's directory as it is now, not the one the starter was started in
    run("busybox sh -c 'cd sub; echo in > in; /bin/probe; /bin/cat in'", *probe(0), "in", what="after cd: a native program makes and reads files there")
    run("busybox ls -1 sub", "deep", "f", "in", what="what it made is in the subdirectory")
    run("busybox sh -c '(cd sub/deep; /bin/probe > /dev/null; true); ls sub/deep; rm sub/deep/f'", "f", what="a fork child's program, after the child's cd")
    run("busybox sh -c 'cd sub/deep; exec /bin/probe > /dev/null'", what="a program exec'ed after cd")
    run("busybox ls -1 sub/deep", "f", what="... made its file there")
    # OT7: the working directory by one route, the bundle's record: after a `cd` (the shell's or a C program's `chdir`) a native command and a C program each
    # open a relative path there and say its path; `PWD` is a variable and carries nothing
    run("cd sub; echo mark > mk; probe pwd mk; busybox pwd; busybox cat mk; cd ..", "/tmp/o2/sub", "mark", "/tmp/o2/sub", "mark",
        what="the shell's starts: a native command and a C program are where the shell is")
    run("busybox sh -c 'cd sub; /bin/probe pwd mk; /bin/busybox pwd; /bin/busybox cat mk'", "/tmp/o2/sub", "mark", "/tmp/o2/sub", "mark",
        what="a C program's starts: a native command and a C program are where it is")
    run("busybox env PWD=/nowhere /bin/probe pwd sub/mk", "/tmp/o2", "mark", what="PWD says nothing about where a program is")
    run("busybox rm sub/mk", what="removed")
    # ... and no more than the starter's: read-only stays read-only, and the start directory (writable) is not what the program holds
    probe_confined('confine { "/home": "r" } do busybox sh -c "cd /home; /bin/probe" end', 1, "after cd to a read-only place it may not write")
    run('confine { "/home": "r" } do busybox sh -c "cd /home; /bin/ls" end', "hello.txt", "lines.txt", "sub/", what="... and what it holds is that place")
    probe_confined('confine { ".": "r" } do busybox sh -c "/bin/probe; cd sub/deep; /bin/probe" end', 2, "under a read-only grant it may not write")
    run("busybox ls -1", "app", "f3", "h", "out", "sub", what="nothing was made in the start directory")
    run("cd /tmp", what="back")
    run("busybox rm -r o2", what="removed")
    run("cd /home", what="back home")


def sec_redirections(s):
    """OT4 (OD498; S4-SPEC amendment 2026-12-30 (seventh), SHELL-SPEC amendment 2026-12-30 (second)): a redirection gives a program the open
    file itself, for a native command, a C program and a shell callee alike. (Self-contained: it works in `/tmp/ot4`.)"""
    step = s.step

    def run(line, *want, what):
        step(line.encode() + b"\n", [b"$ " + line.encode()] + [w.encode() if isinstance(w, str) else w for w in want], what)

    run("cd /tmp; busybox mkdir ot4; cd ot4", what="a directory to work in")
    run("busybox sh -c 'echo a; cat f >&2' > f", "a", what="the file holds what a program has written while it still runs")
    run("ctest redir 1 > f", "descriptor 1: regular 1, offset 0", what="a program under > has a file: fstat and lseek")
    run("busybox printf 0123456789 > n", what="a file to read")
    run("ctest redir 0 < n", "descriptor 0: regular 1, offset 0", "sought to 4, read 456789", what="and under < can seek")
    # two appenders at once: each write lands at the end, so no line is lost
    loop = "i=0; while [ $i -lt 200 ]; do echo {}$i; i=$((i+1)); done"
    run(f"busybox sh -c '{loop.format('a')}' >> ap | busybox sh -c '{loop.format('b')}' >> ap", what="two programs append at once")
    run("busybox wc -l < ap", "400", what=">> lost no line")
    # what the server refuses is the program's own error: the programs' account (6 MiB) fills, and the shell keeps its room
    expect_re(s, b"busybox yes > big\n", [b"$ busybox yes > big", re.compile(rb"yes: .*(No space left on device|Disk quota exceeded|Out of memory)"), b"[exit 1]"],
              "a refused write is the program's error, and the shell says nothing of the file")
    run("busybox rm big", what="the room back")
    # a native command, a C program, a shell callee and a stream stage each write, and read
    run("echo native > w1; busybox echo c > w2; print callee > w3", what="three kinds of writer")
    run("busybox seq 2 | each @ l do print $l end > w4", what="and a stream stage")
    run("cat w1 w2 w3 w4", "native", "c", "callee", "1", "2", what="each file has what was written")
    run("cat < w1", "native", what="a native command reads <")
    run("busybox cat < w2", "c", what="a C program reads <")
    run("x = take 1 < w3; print $x", '["callee"]', what="a shell callee reads <")
    run("echo a > /dev/null; busybox echo b > /dev/null; print c > /dev/null", what="> /dev/null for all three")
    run("cat < /dev/null; busybox cat < /dev/null; y = take 1 < /dev/null; print (len $y)", "0", what="< /dev/null for all three")
    run("busybox sh -c 'echo a; echo b >&2; echo c' > g >[2=1]; cat g", "a", "b", "c", what=">[2=1] into a file is one open file")
    run("print more >> w3; busybox echo more >> w2; print x >> /dev/null; busybox echo x >> /dev/null; cat w3 w2", "callee", "more", "c", "more",
        what=">> adds, for a shell callee and a program")
    # one open file shared by shell code and a program: each write goes on where the last one ended
    run("fn three do print one; busybox echo two; print three end; three > sh; cat sh", "one", "two", "three", what="a function's redirection is one open file")
    # a file that cannot be opened: the command is not started, and the shell says why
    run("busybox mkdir made < nofile", "sh: nofile: not found", what="a missing input")
    run("busybox mkdir made > nodir/f", "sh: nodir/f: not found", what="a directory that is not there")
    run("busybox test -e made || echo unstarted", "unstarted", what="neither command was started")
    run("cd /tmp; busybox rm -r ot4; cd /home", what="removed, and back home")


def sec_session(s):
    step = s.step
    step_re = lambda send, want, what: expect_re(s, send, want, what)
    # end of input and exit: the shell ends and a fresh session starts
    step(b"\x04", [b"$ sessiond: autologin: user", BANNER], "Ctrl-D ends the shell; init starts a new one")
    step(b"pwd\n", [b"$ pwd", b"/home"], "a fresh session starts in /home")
    step(b"exit\n", [b"$ exit"], "exit")
    line = s.next_line("the autologin log after exit")
    if line != b"sessiond: autologin: user":
        fail(s, f"after exit: expected the autologin log line, got {line!r}")
    line = s.next_line("the banner after exit")
    if line != BANNER:  # (the echoed `exit` ended the prompt's line)
        fail(s, f"after exit: expected a new banner, got {line!r}")
    step(b"echo fresh\n", [b"$ echo fresh", b"fresh"], "the new session works")
    # AVR5 (OD416) (in the new session, so that the job numbers the tests above count are not disturbed): the shell reads the strings of a program's request with read requests charged to that program, and has no thread for any of them: sixteen programs
    # whose requests wait for their own pagers at once (`hello shellpager many` starts them and says when each has been asked), the job stopped with Ctrl-Z so that the
    # shell is the shell's again, the session's thread count (`/proc/threads`) is exactly the seventeen programs' (with a thread for each request it would be 33 more than
    # before), a further command runs, and the job goes on: every request is answered and every program is given every argument. No step waits for a time.
    def session_threads():
        s.prompt()
        s.p.stdin.write(b"cat /proc/threads\n")
        s.p.stdin.flush()
        what = "the session's live threads"
        echoed = s.next_line(what)
        if echoed != b"$ cat /proc/threads":
            fail(s, f"{what}: expected the command's echo, got {echoed!r}")
        n = s.next_line(what)
        if not n.isdigit():
            fail(s, f"{what}: expected a number, got {n!r}")
        return int(n)
    threads_before = session_threads()
    step(b"hello shellpager many\n", [b"$ hello shellpager many", b"held: sixteen programs wait for their pagers"],
         "sixteen programs have a spawn request pending in the shell, each on its own pager")
    s.wait_for_prompt = False
    step(b"\x1a", [b"^Z", b"[1]+  Stopped  hello shellpager many"], "the job is stopped with its sixteen requests pending")
    s.wait_for_prompt = True
    threads_during = session_threads()
    if threads_during != threads_before + 17:
        fail(s, f"the session has {threads_during} threads with sixteen requests pending, {threads_before} before: the seventeen programs add 17, the shell none")
    step(b"echo a seventeenth command runs while sixteen requests wait\n",
         [b"$ echo a seventeenth command runs while sixteen requests wait", b"a seventeenth command runs while sixteen requests wait"],
         "the shell serves a command while sixteen requests wait for their programs' pagers")
    step(b"fg\n", [b"$ fg", b"hello shellpager many"], "the job goes on")
    s.wait_for_prompt = False
    step(b"go\n", [b"go", b"released: sixteen requests were answered, each program was given every argument"], "every request is answered when its pager supplies the pages")
    s.wait_for_prompt = True


def expect_re(s, send, want, what):
    """Like `step`, but an expected line may be a compiled regex (matched in full)."""
    s.prompt()
    s.p.stdin.write(send)
    s.p.stdin.flush()
    out = []
    for w in want:
        got = s.next_line(what)
        ok = w.fullmatch(got) if hasattr(w, "fullmatch") else got == w
        if not ok:
            fail(s, f"{what}: expected {getattr(w, 'pattern', w)!r}, got {got!r}")
        out.append(got)
    return out


def expect_unordered_re(s, send, echo, want, what):
    """Like `expect_re`, but the lines after the echo of the command may come in any order (each is matched, in full, by a different expected line);
    the result is in the order of `want`."""
    s.prompt()
    s.p.stdin.write(send)
    s.p.stdin.flush()
    got = s.next_line(what)
    if got != echo:
        fail(s, f"{what}: expected {echo!r}, got {got!r}")
    left = list(range(len(want)))
    out = [None] * len(want)
    for _ in want:
        got = s.next_line(what)
        for i in left:
            w = want[i]
            if (w.fullmatch(got) if hasattr(w, "fullmatch") else got == w):
                out[i] = got
                left.remove(i)
                break
        else:
            fail(s, f"{what}: got {got!r}, which none of {[getattr(want[i], 'pattern', want[i]) for i in left]!r} matches")
    return out


def volume_up(s):
    """The volume comes up a moment after the prompt (the first part waits a fixed time inside its own steps, after a long run of
    others): wait until `ls /mnt/store` lists the new, empty volume, which is what a part that starts with the boot needs."""
    deadline = time.time() + base.TIMEOUT
    last = None
    while time.time() < deadline:
        s.prompt()
        s.p.stdin.write(b"ls /mnt/store\n")
        s.p.stdin.flush()
        echo = s.next_line("the volume")
        if echo != b"$ ls /mnt/store":
            fail(s, f"the volume: expected the echo of `ls /mnt/store`, got {echo!r}")
        last = None
        while time.time() < deadline:
            if not s.lines.empty():
                last = s.next_line("the volume")  # (an error: the volume is not up yet; its `[exit 1]` follows)
                if b"not found" in last:
                    s.next_line("the volume")
                break
            if s.partial == b"$ ":
                return
            time.sleep(0.01)
        time.sleep(1)
    fail(s, f"the new volume did not come up (or is not empty): `ls /mnt/store` said {last!r}")


def finish(s, here, img):
    step = s.step
    # halt: init ends the session and the kernel checks for leaks
    step(b"halt\n", [b"$ halt"], "halt")
    for want in [b"##TEST interactive_init_exits_cleanly PASS",
                 b"##TEST interactive_no_input_was_dropped PASS",
                 b"##TEST interactive_nothing_survives_init PASS",
                 b"##TEST interactive_no_kernel_thread_survives PASS"]:
        got = s.next_line("the verdict lines")
        if got != want:
            fail(s, f"verdict: expected {want!r}, got {got!r}")
    done = s.next_line("##DONE")
    if not done.startswith(b"##DONE ") or not done.endswith(b" fail=0"):
        fail(s, f"no clean ##DONE line: {done!r}")
    try:
        rc = s.p.wait(timeout=30)
    except Exception:
        fail(s, "QEMU did not exit")
    if rc != 0:
        fail(s, f"QEMU exit status {rc}")
    import subprocess
    r = subprocess.run([os.path.join(here, "target", "debug", "fsck-doofs"), img], capture_output=True, text=True)
    if r.returncode != 0:
        fail(s, f"the host fsck rejects the volume: {r.stdout}{r.stderr}")
    os.unlink(img)


NEEDS.update({
    sec_libc_signals_mmap: ["mmap", "pts"],
    sec_pshared: ["pshared_c", "pshared"],
    sec_threads: ["malloc", "fdthreads"],
    sec_limits: ["limits"],
    sec_files_paths: ["files", "paths"],
    sec_rwlock_chain: ["rwlock"],
})

# The shell test is four parts, each a boot of its own with its own disk volume, run by three CI jobs (`kernel (shell test)`, `(shell
# test, part 2)`, `(shell test, part 3)`, which runs part 4 too, at two and at four harts: TESTING.md, "Budgets"): one session took 19 minutes of a runner's 20. A part is a list of sections;
# a section needs nothing another leaves behind (a variable of the shell, a file in /tmp or on the volume), so they can be moved between parts.
# Balance by `S4_TRACE=1` (the time each step began and took).
PARTS = [
    [sec_basics, sec_libc_signals_mmap, sec_threads, sec_limits],
    [sec_busybox, sec_rwlock_chain, sec_env_proc, sec_session],
    [sec_files_paths, sec_pshared, sec_cwd, sec_one_table, sec_streams, sec_redirections],
    [sec_job_pipeline],
]


def run_part(n, kernel):
    here, img = make_volume()
    # (a PCI function behind the IOMMU, at the slot `devmgr`'s first block device has in the boot harness: since IOMMU12 the kernel
    # admits no virtio-mmio device, and `devmgr` serves disks only on PCI since IOMMU10)
    Session.EXTRA_ARGS = ["-drive", f"file={img},if=none,format=raw,id=pd0",
                          "-device", "virtio-blk-pci,iommu_platform=on,disable-legacy=on,addr=0x5,drive=pd0,num-queues=1"]
    Session.RAM = "512M"  # (a hundred live `busybox sleep` programs are about 150 MiB, QDEF1; the 256 MiB machine holds 95)
    s = Session(kernel)
    s.skip_to(BANNER, "the banner")
    if n != 1:  # (part 1 waits for it in its own steps)
        volume_up(s)
    # (the Open POSIX transcripts are read only when the suite is fetched)
    start_expected([x for section in PARTS[n - 1] for x in NEEDS.get(section, []) if posix_tests.fetched() or x not in ("pts", "pshared")])
    for section in PARTS[n - 1]:
        section(s)
    finish(s, here, img)
    print(f"s4e shell test part {n} of {len(PARTS)} passed after {time.time() - s.began:.0f} s", flush=True)


def main():
    kernel = sys.argv[1]
    which = os.environ.get("S4_PART")  # (or `--part N`: one part; the default is all of them, one after the other)
    if "--part" in sys.argv:
        which = sys.argv[sys.argv.index("--part") + 1]
    if which not in (None, "") and not which.isdigit():
        print(f"s4e shell test: --part takes a number from 1 to {len(PARTS)}, not {which!r}")
        sys.exit(2)
    parts = range(1, len(PARTS) + 1) if which in (None, "") else [int(which)]
    if not all(1 <= n <= len(PARTS) for n in parts):
        print(f"s4e shell test: there are {len(PARTS)} parts, not {which}")
        sys.exit(2)
    for n in parts:
        run_part(n, kernel)
    if len(parts) == len(PARTS):
        print("s4e shell test passed")


if __name__ == "__main__":
    if "--break-expectation" in sys.argv:
        orig = base.Session.step

        def step(self, send, want, what):
            if what == "pwd after cd":
                want = [want[0], b"/home/sob"]
            return orig(self, send, want, what)

        base.Session.step = step
    main()
