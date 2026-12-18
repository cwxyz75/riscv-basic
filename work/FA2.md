---
id: FA2
kind: slice
title: "The daemons move to their own package, daemons/; a dependency check (manifests and Cargo.lock, no network) fails any alloc-linking crate or unlisted third-party crate in their closure, in the commit hook and the feature gate"
area: libc
horizon: long
complexity: M
change_risk: M
epic: falloc-core
blocked_by: [FA1, DL2]
refs: [FA0, FA1, OD422, LOCK-ALLOW]
---

## Today (research of 2026-12-17)

- `init/Cargo.toml` has no lib target. It has 49 auto-detected binaries in `init/src/bin/`, each its own crate root, and shared code
  pulled in with `#[path = "../x.rs"] mod x;`.
- **All 49 share one dependency set and one feature resolution.** For example, `rt`'s `heap` feature is on for all of them. So
  `init`'s closure (43 workspace crates) includes what only tools use: basic, basic-script, cartfs, cfmt, fdtable, http1, ish,
  kfuzz-gen, mapcore, oslibc, pathres, pregex, sockshim, waitcore.
- **The 20 daemons' shared modules:**
  - `session.rs` (used by init and sessiond);
  - `netshm.rs` (netd, netdrv, netsup);
  - `netblob.rs` (netd, dhcpc);
  - `prog.rs` (dhcpc).
  - `net_tests.rs`, `request_ids_tests.rs`, `stream_proto.rs` and `storm_pattern.rs` are suite and crash only, and stay in `init`.
- **Building:** `make lint` runs `cd init && cargo clippy -p rt -p oslibc -p init` (Makefile:45-60). `cd init && cargo build`
  (Makefile:142-143) builds the user programs, which the boot image embeds. The commit hook is `scripts/hooks/pre-commit` (installed by
  `make hooks`).
- **`cargo metadata` needs the network here**; `--offline` fails on `syn`. The check must not.
- **Third-party crates in today's daemon closure:**
  - libm 0.2.16 (oslibc only, so it leaves with the split);
  - scrypt 0.11.0 and its tree, through auth: pbkdf2, hmac, sha2, salsa20, cipher, digest, crypto-common, generic-array, typenum,
    block-buffer, inout, subtle, cfg-if.
  - Only scrypt itself links `alloc` with default features off. scrypt leaves in FA8.

## The change

1. **`daemons/`, a new package** (a workspace member, with its own `.cargo/config.toml` for the user target as `init` has):
   - Move the 20 daemons' binaries and their four shared modules.
   - Its `Cargo.toml` lists only what the daemons use.
   - The Makefile's build step and the boot image's list of programs learn the second package. Keep the image's program names
     unchanged, so nothing that spawns a daemon by name changes.
   - `make lint` and the feature gate's build cover the new package.
   - Do the move as one mechanical commit (`git mv`) before any edit, so history follows the files.
2. **The check, `scripts/alloc_check.py`** (no network, no build):
   - Read every workspace `Cargo.toml` (`tomllib`) and `Cargo.lock`. Compute the closure of `daemons/` over normal dependencies,
     resolved features included, for the user target only: skip dev-deps, build-deps and `cfg(loom)` or `cfg(shuttle)` deps.
   - **Workspace crates in the closure:** fail if any file of the crate, not just its root, contains `extern crate alloc`,
     `#[macro_use] extern crate alloc`, `::alloc::` or `alloc::`, unless the crate is `falloc` or is on the not-yet list.
   - **The daemons' own files** (each binary and the modules it includes by `#[path]`): fail on the same patterns.
   - **Third-party crates in the closure:** fail if a crate is not on the whitelist, or if a whitelisted crate's version changed since
     its line was written. The version is in the line.
   - **The not-yet list:** fail if a listed crate no longer links `alloc` ("take it off the list"), so the list only shrinks. That is
     the lock census's rule for a count that went down.
   - **`or_abort`:** print each daemon's count of `or_abort` sites, and fail if it rose without the table in step 3 being updated.
   - Its own self-test plants each fault in a temporary tree (a new alloc crate, an unlisted third-party crate, an `extern crate alloc`
     in a daemon, a stale not-yet entry) and checks that each fails. This follows `scripts/lock_census.py`'s self-test.
3. **A new reference document, `ALLOC-ALLOW`** (under `docs/reference/`), which the check reads:
   - the third-party whitelist, one line per crate (name, version, why it may be in a daemon: "no alloc", or what it allocates and why
     that is acceptable);
   - the not-yet list (crates and daemons still linking alloc, with the ticket that converts each);
   - the `or_abort` count per daemon.
   - The list goes to `main` with `falloc-core`, and `falloc` empties it (FA0).
   - Start it with every crate that links alloc today on the not-yet list, so the check passes on day one and catches any **new**
     crate.
4. **Run it** in `scripts/hooks/pre-commit`, beside format, the docs check and clippy, and in the feature gate (`make feature`, a
   step of its own, named in the CI ruleset as other jobs are). It should take well under a second.

## Acceptance

- `daemons/` builds, the boot image holds the same programs under the same names, and `init/` still holds every tool, test and port.
  CI's feature gate builds both, and the epic gate's boots run them.
- `scripts/alloc_check.py` passes on the tree with the initial lists, and its self-test refuses each planted fault.
- A commit that adds `extern crate alloc` to a daemon file fails in the hook. Demonstrate this in the PR with the hook's output.
- `docs/README.md` lists `ALLOC-ALLOW`. TEST-TOOLS.md describes the check.
