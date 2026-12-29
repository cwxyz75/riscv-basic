# The alloc allow-list (FA2, OD422)

**Reference document, changed in place with the code.** The owner's rule (OD422, `work/FA0.md`) is that **a daemon refuses with NO_MEMORY and keeps running**.
Rust's ordinary collections (`Vec::push`, `String`, `format!`, `Box::new`, `BTreeMap::insert`, `collect`) cannot report a refused allocation, so the rule is
kept by structure: **only the `falloc` crate declares `extern crate alloc`**, and a daemon or a daemon's library that uses `falloc`'s types has no `Vec` or
`format!` in scope to misuse. `scripts/alloc_check.py` reads this file; nothing else here is parsed except the three sections below, by their headings.

## What is checked

`scripts/alloc_check.py` (no network and no build: it reads every workspace `Cargo.toml` and `Cargo.lock`) computes the closure of the `daemons` package
(`daemons/`: the 20 daemons, FA2) over normal dependencies with their features resolved, for the user target (dev-dependencies, build-dependencies and
`cfg(loom)` or `cfg(shuttle)` dependencies are not part of it), and fails when:

- **a workspace crate in the closure links alloc**: any file of its `src/` contains `extern crate alloc`, `#[macro_use] extern crate alloc`, `::alloc::` or
  `alloc::` as the first segment of a path (comments and string literals are not read; `core::alloc::Layout` and `falloc::` are not matches), and the crate
  is neither `falloc` nor on the not-yet list;
- **a daemon links alloc** (its file in `daemons/src/bin/`, or a module it includes with `#[path]`), and is not on the not-yet list;
- **a not-yet row is stale**: the crate (or daemon) no longer links alloc, or the crate left the closure. The row comes off in the change that made it so, so
  the list only shrinks (the lock census's rule for a count that went down). A crate that is not in the closure is not on the list, whatever it links;
- **a third-party crate is in the closure and not whitelisted**, or is at another version than its whitelist line says (a version bump is read, then written);
- **a daemon or an alloc-free crate calls `into_box`, `from_box` or `try_to_vec`** (see "The calls that hand out `alloc` types");
- **a daemon's `or_abort` count differs from its row of the table** below (it is printed for each daemon; a rise needs the table raised in the same change, so each
  site is found and reviewed; a fall needs it lowered).

It runs in the commit hook (`scripts/hooks/pre-commit`, beside format, the docs check and clippy), in the feature gate (`make feature`: the `alloc-check` target, which CI runs as a step of its `docs` job, so that it never skips) and
by hand (`python3 scripts/alloc_check.py [--report]`; `--self-test` plants each fault in a temporary tree and checks that each one fails, and runs in `make docs-check`).
The list goes to `main` with `falloc-core` and the `falloc` epic (FA13) empties it; the check then passes strictly. A row names the ticket that converts it, which must be a work item. A path dependency that is not a workspace member, or a target table that names loom or shuttle in a form other than `cfg(loom)`, `cfg(shuttle)` or `cfg(any(...))` of them, is refused. Every file under `daemons/src` must be a daemon or be included by one with `#[path]`; the package has no lib target. `daemons/rust-toolchain.toml` must equal `init/`'s.

## The calls that hand out `alloc` types

`falloc` itself links alloc, and a few of its calls return a type of the `alloc` crate: `ChunkVec::try_to_vec` (a `Vec`), `FBox::into_box` and `FBox::from_box` (a
`Box<[T; 1]>`; the kernel's swap store keeps one by its pointer). Naming the returned value needs no `alloc` import, so the import check cannot see a use. A daemon (and a
crate in the closure that is not on the not-yet list) may not call them: a `Vec` or a `Box` that came out of them is a value whose growth, clone or drop-and-rebuild
allocates infallibly later. The check finds the three names as words in a file. A conversion that truly needs one (none does today) gets a line here and an exemption in the script.

## The third-party whitelist

One line per crate: name, version (the line is stale when `Cargo.lock` moves), and why a daemon may link it: "no alloc", or what it allocates and why that is acceptable.
A crate a workspace manifest in the closure asks for directly carries `[direct: default-features=on|off features=a,b|none]`, the request its reason was written for (a manifest that asks for more fails the check). `Cargo.lock` lists a crate's dependencies for every target, so a crate that only another target needs (here `libc`, through `cpufeatures`) is listed too.

- `scrypt 0.11.0` — [direct: default-features=off features=none] allocates: about 16 MiB, infallibly, on every password check, whatever its features. Not acceptable in the end; it is the password check of the `auth` crate (authd's, and the login's through `session.rs`), and FA8 replaces it with our own ROMix over a buffer authd reserves at startup. FA8 takes it and its tree off this list
- `pbkdf2 0.12.2` — no alloc (default features off); scrypt's tree, leaves with it (FA8)
- `hmac 0.12.1` — no alloc; scrypt's tree (FA8)
- `sha2 0.10.9` — no alloc; scrypt's tree (FA8)
- `salsa20 0.10.2` — no alloc; scrypt's tree (FA8)
- `cipher 0.4.4` — no alloc (default features off); scrypt's tree (FA8)
- `digest 0.10.7` — no alloc (default features off); scrypt's tree (FA8)
- `crypto-common 0.1.7` — no alloc; scrypt's tree (FA8)
- `generic-array 0.14.7` — no alloc (arrays on the stack); scrypt's tree (FA8)
- `typenum 1.20.1` — no alloc (types only); scrypt's tree (FA8)
- `block-buffer 0.10.4` — no alloc; scrypt's tree (FA8)
- `inout 0.1.4` — no alloc; scrypt's tree (FA8)
- `subtle 2.6.1` — no alloc; scrypt's tree (FA8)
- `cfg-if 1.0.5` — no alloc (a macro); scrypt's tree (FA8)
- `cpufeatures 0.2.17` — no alloc; scrypt's tree (FA8). It reads CPU features on x86 and AArch64 only: nothing on the RISC-V user target
- `libc 0.2.191` — not linked on the user target: `cpufeatures` asks for it on other targets, and `Cargo.lock` lists it (FA8)
- `version_check 0.9.5` — a build script's crate of `generic-array` and `typenum`: nothing of it is in a program (FA8)

## Not yet converted

A crate or a daemon that links alloc today, with the ticket that converts it. The list is the state of the tree when FA2 merged (after FA1 and FA3: `kcore` is not here
because it left the closure, FA3; `kshared` is alloc-free). A row comes off in the change that converts its crate.

- crate `proto` — FA8 (`proto::tty`), FA10 (`proto::net`, `netledger`)
- crate `memfs` — FA6
- crate `doofs` — FA7
- crate `fsfmt` — FA7
- crate `auth` — FA8 (with its own ROMix)
- crate `dhcp` — FA10
- crate `nettcp` — FA11
- crate `netcore` — FA12
- daemon `consoled` — FA8
- daemon `launcher` — FA8
- daemon `devmgr` — FA8
- daemon `authd` — FA8
- daemon `registryd` — FA8
- daemon `procd` — FA8
- daemon `memd` — FA8
- daemon `devd` — FA8
- daemon `clockd` — FA8
- daemon `rngd` — FA8
- daemon `blkd` — FA8
- daemon `memfsd` — FA6
- daemon `fsd` — FA7
- daemon `netd` — FA13
- daemon `netdrv` — FA13
- daemon `dhcpc` — FA13

## or_abort sites

`or_abort` is the one named helper for code that runs before a daemon has served anyone and aborts on a refused allocation (FA0): every such site can be found. Each row is a daemon's count of
the word `or_abort` in its files (comments and strings left out). A daemon's count may not rise without this table in step.

| Daemon | Sites |
|---|---|
| authd | 0 |
| blkd | 0 |
| clockd | 0 |
| consoled | 0 |
| devd | 1 |
| devmgr | 0 |
| dhcpc | 0 |
| fsd | 2 |
| init | 2 |
| launcher | 0 |
| memd | 0 |
| memfsd | 0 |
| netd | 0 |
| netdrv | 0 |
| netsup | 6 |
| procd | 1 |
| registryd | 0 |
| rngd | 0 |
| sessiond | 6 |
| unixd | 0 |
| volmgr | 16 |

The supervisors' sites (FA9), and why each may abort (all before the daemon serves or waits for anyone):

- `init` (2): the startup messages of `memd` and of `sessiond`; without either there is no system.
- `sessiond` (6, with `session.rs`): the boot image read whole and its table; a profile's text, its parse and the list of profiles; `authd`'s startup message. All before the first login is asked for. A login (`start_stack` and the prompts) has no site: it is refused.
- `netsup` (6, with `refusal.rs`): the driver's argument, the `FAULT` entry (two) and the restart record, all built once for every later restart; the rig mode's claim message (test-only, one start); `refusal.rs`'s `at_startup`, which the first claim, driver and stack go through. A restart has no site: it is refused.
- `volmgr` (16, with `refusal.rs`): discovery (the request for a device, the block channels, the labels, the list of volumes found and its copy, the plan), the mount table and the clock's view, each volume's record and the list of volumes, the first start of a volume's server, the status reply's room, and `refusal.rs`'s `at_startup` (counted with the file; `volmgr` does not call it). A restart has no site: it is refused.
