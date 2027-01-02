# The alloc allow-list (FA2, OD422)

**Reference document, changed in place with the code.** The owner's rule (OD422, `work/FA0.md`) is that **a daemon refuses with NO_MEMORY and keeps running**.
Rust's ordinary collections (`Vec::push`, `String`, `format!`, `Box::new`, `BTreeMap::insert`, `collect`) cannot report a refused allocation, so the rule is
kept by structure: **only the `falloc` crate declares `extern crate alloc`**, and a daemon or a daemon's library that uses `falloc`'s types has no `Vec` or
`format!` in scope to misuse. `scripts/alloc_check.py` reads this file; nothing else here is parsed except the two sections below, by their headings.

## What is checked

`scripts/alloc_check.py` (no network and no build: it reads every workspace `Cargo.toml` and `Cargo.lock`) computes the closure of the `daemons` package
(`daemons/`: the 21 daemons, FA2) and of `sysinit` (`init`, a package of its own since DL8 8E; "a daemon" below is a binary of either) over normal dependencies with their features resolved, for the user target (dev-dependencies, build-dependencies and
`cfg(loom)` or `cfg(shuttle)` dependencies are not part of it), and fails when:

- **a workspace crate in the closure links alloc**: any file of its `src/` contains `extern crate alloc`, `#[macro_use] extern crate alloc`, `::alloc::` or
  `alloc::` as the first segment of a path (comments and string literals are not read; `core::alloc::Layout` and `falloc::` are not matches), and the crate
  is not `falloc`;
- **a crate in the loader's closure (`dynload`) or in the system surface's (`rtcore`, DL8: what every dynamic daemon runs in `libos.so`) links alloc**, or
  `rtcore` depends on the C library;
- **a daemon links alloc** (its file in `daemons/src/bin/` or `sysinit/src/bin/`, or a module it includes with `#[path]`);
- **a whitelist line does not say "no alloc"**, or a third-party crate's source (in cargo's registry checkout, when it is there) declares `extern crate
  alloc` under no `cfg` that the features the closure enables turn off (with no source, the report says which crates were not verified; with `--strict`, the feature gate's form, that is a failure);
- **a third-party crate is in the closure and not whitelisted**, or is at another version than its whitelist line says (a version bump is read, then written);
- **a daemon or an alloc-free crate calls `into_box`, `from_box` or `try_to_vec`** (see "The calls that hand out `alloc` types");
- **a daemon's `or_abort` count differs from its row of the table** below (it is printed for each daemon; a rise needs the table raised in the same change, so each
  site is found and reviewed; a fall needs it lowered).

It runs in the commit hook (`scripts/hooks/pre-commit`, beside format, the docs check and clippy), in the feature gate (`make feature`: the `alloc-check` target, which CI runs as a step of its `docs` job, so that it never skips; and
`alloc-check-strict`, `cargo fetch --locked` then `--strict`, which CI runs as a step of its `host` job on every pull request that changes code: the `docs` job has no
cargo registry, so only the `host` step verifies every third-party crate from its source; a third-party name with no `source` in `Cargo.lock`, as a `[patch]` to a local path leaves it, fails either form) and
by hand (`python3 scripts/alloc_check.py [--report]`; `--self-test` plants each fault in a temporary tree and checks that each one fails, and runs in `make docs-check`).
There is no list of crates still to convert: FA13 emptied it and removed it, so any crate that links alloc in the closure fails. A path dependency that is not a workspace member, or a target table that names loom or shuttle in a form other than `cfg(loom)`, `cfg(shuttle)` or `cfg(any(...))` of them, is refused. Every file under `daemons/src` and `sysinit/src` must be a daemon or be included by one with `#[path]`; neither package has a lib target, and a `[[bin]]` table only to say what a file of `src/bin` requires (`name`, `required-features`). Their `rust-toolchain.toml` files must equal `init/`'s.

## The calls that hand out `alloc` types

`falloc` itself links alloc, and a few of its calls return a type of the `alloc` crate: `ChunkVec::try_to_vec` (a `Vec`), `FBox::into_box` and `FBox::from_box` (a
`Box<[T; 1]>`; the kernel's swap store keeps one by its pointer). Naming the returned value needs no `alloc` import, so the import check cannot see a use. A daemon (and a
crate in the closure) may not call them: a `Vec` or a `Box` that came out of them is a value whose growth, clone or drop-and-rebuild
allocates infallibly later. The check finds the three names as words in a file. A conversion that truly needs one (none does today) gets a line here and an exemption in the script.

## The third-party whitelist

One line per crate: name, version (the line is stale when `Cargo.lock` moves), and why a daemon may link it. Every crate here is alloc-free: its line says "no alloc", and the check verifies it from the source.
A crate a workspace manifest in the closure asks for directly carries `[direct: default-features=on|off features=a,b|none]`, the request its reason was written for (a manifest that asks for more fails the check). `Cargo.lock` lists a crate's dependencies for every target, so a crate that only another target needs (here `libc`, through `cpufeatures`) is listed too.

- `pbkdf2 0.12.2` — [direct: default-features=off features=hmac] no alloc: PBKDF2-HMAC writes into the caller's slice (`auth::romix`, FA8)
- `hmac 0.12.1` — no alloc; under pbkdf2
- `sha2 0.10.9` — [direct: default-features=off features=none] no alloc; the password hash (`auth::romix`)
- `salsa20 0.10.2` — [direct: default-features=off features=none] no alloc; the Salsa20/8 core of `auth::romix`
- `cipher 0.4.4` — no alloc (default features off); under the hashes
- `digest 0.10.7` — no alloc (default features off); under the hashes
- `crypto-common 0.1.7` — no alloc; under the hashes
- `generic-array 0.14.7` — no alloc (arrays on the stack); under the hashes
- `typenum 1.20.1` — no alloc (types only); under the hashes
- `block-buffer 0.10.4` — no alloc; under the hashes
- `inout 0.1.4` — no alloc; under the hashes
- `subtle 2.6.1` — no alloc; under the hashes
- `cfg-if 1.0.5` — no alloc (a macro); under the hashes
- `cpufeatures 0.2.17` — no alloc; under the hashes. It reads CPU features on x86 and AArch64 only: nothing on the RISC-V user target
- `libc 0.2.191` — no alloc: not linked on the user target, `cpufeatures` asks for it on other targets, and `Cargo.lock` lists it
- `version_check 0.9.5` — no alloc in any program: a build script's crate of `generic-array` and `typenum`: nothing of it is in a program

## or_abort sites

`or_abort` is the one named helper for code that runs before a daemon has served anyone and aborts on a refused allocation (FA0): every such site can be found. Each row is a daemon's count of
the word `or_abort` in its files (comments and strings left out). A daemon's count may not rise without this table in step.

| Daemon | Sites |
|---|---|
| authd | 5 |
| blkd | 2 |
| clockd | 0 |
| consoled | 4 |
| devd | 1 |
| devmgr | 8 |
| dhcpc | 0 |
| fsd | 3 |
| init | 2 |
| launcher | 0 |
| memd | 0 |
| memfsd | 4 |
| netd | 5 |
| netdrv | 2 |
| netsup | 6 |
| pidd | 1 |
| procd | 1 |
| registryd | 2 |
| rngd | 1 |
| sessiond | 6 |
| unixd | 0 |
| volmgr | 16 |

The network daemons' sites (FA13): `netd` (5): the buffers built at start-up (the piece buffer, the reply buffer, the datagram buffer, the ARP rows), and the one site of the negative control `fault-netd-abort-on-refusal`, which no shipped build compiles (`reservation`). `netdrv` (2): the free descriptors and the queues of slots that wait, made once at start-up.

`pidd` (1): the process table (its root scope and init's entry), made before the first request is read.

`rngd` (1): the buffer a read's reply is built in, made before the name is published.

The supervisors' sites (FA9), and why each may abort (all before the daemon serves or waits for anyone):

- `init` (2): the startup messages of `memd` and of `sessiond`; without either there is no system.
- `sessiond` (6, with `session.rs`): the boot image read whole and its table; a profile's text, its parse and the list of profiles; `authd`'s startup message. All before the first login is asked for. A login (`start_stack` and the prompts) has no site: it is refused.
- `netsup` (6, with `refusal.rs`): the driver's argument, the `FAULT` entry (two) and the restart record, all built once for every later restart; the rig mode's claim message (test-only, one start); `refusal.rs`'s `at_startup`, which the first claim, driver and stack go through. A restart has no site: it is refused.
- `volmgr` (16, with `refusal.rs`): discovery (the request for a device, the block channels, the labels, the list of volumes found and its copy, the plan), the mount table and the clock's view, each volume's record and the list of volumes, the first start of a volume's server, the status reply's room, and `refusal.rs`'s `at_startup` (counted with the file; `volmgr` does not call it). A restart has no site: it is refused.
