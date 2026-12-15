---
id: IOL4
kind: slice
title: "Devices without counts of ours: volmgr walks every disk, queues the device's size when smaller, claims bounded by the per-message handle limit, interrupt roles to MSI-X"
area: drivers
horizon: long
complexity: M
change_risk: M
epic: io-limits
blocked_by: []
refs: [IOL0, OD406, OD410, S6-SPEC, NET-SPEC, IOMMU-SPEC, T118, T280, X-BUS, T276, KLIM6]
---

## Today

- `init/src/bin/volmgr.rs:44-45` `MAX_DEVICES` 16: discovery asks devmgr for block devices 0 to 15 (`:394`) and stops early only at
  `End`; a 17th disk is never seen. devmgr's `OpenBlock` index is a `u16` counting bus 0's block functions (`proto/src/devmgr.rs:4-9`).
- Queue sizes: `init/src/bin/blkd.rs:62` `QUEUE_SIZE` 8, and `:601` exits 23 if the device's maximum is smaller; `init/src/bin/rngd.rs:45,177`
  4, the same refusal; `init/src/bin/netdrv.rs:72,505` `QSIZE` 128 (equal to `netring::SLOTS`, `netring/src/lib.rs:16`), exits
  `EXIT_QUEUE` if the device offers fewer. A device whose (legal) queue is smaller is refused instead of driven.
- Claim lists: `proto/src/devmgr.rs:270-272` `MAX_CLAIM_DMA` 8 and `MAX_CLAIM_IRQS` 16 (encode and decode refuse more, `:343-347,384-391`);
  fixed buffers sized from them at `init/src/bin/netsup.rs:156` and `init/src/bin/rngd.rs:413`. The real bound is the kernel's handles
  per message (`abi::limits::MAX_MSG_HANDLES`, `abi/src/lib.rs:1139`; KLIM6 sets it to 253): a claim reply carries 2 + DMA + IRQ handles.
- Interrupt roles: `proto/src/startup.rs:111-165` `DeviceIrqQueue0..7` and `MAX_DEVICE_IRQ_QUEUES` 8: a queue past 7 has no role.
- Pinned by `proto/tests/wire.rs:52-64` (roles) and `:1393-1398` (claim caps).

## Solution

1. **volmgr.** Delete `MAX_DEVICES`. Move the discovery loop (`volmgr.rs:390-408`) into a pure function in the `mounts` crate,
   `mounts::discover_all(probe: impl FnMut(u16) -> Probe) -> Vec<(u16, Found)>`, where `Probe` is `Volume(..)`, `Ignored`, `End` or
   `Lost`: it calls `probe(index)` for `index` from 0 upwards until `End` or `Lost`, or until `index` would pass `u16::MAX` (the wire's
   field; bus 0 never gets there). volmgr passes a closure over `discover`.
2. **Queue sizes.** Add `virtio::queue_size(wanted: u16, device_max: u16, least: u16) -> Option<u16>`: the largest power of two no larger
   than both `wanted` and `device_max`, `None` below `least`. blkd uses `(8, queue_max(0), 4)` (one request takes three descriptors;
   4 is the smallest power of two above three), rngd `(4, queue_max(0), 1)`, netdrv `(128, queue_max(q), 1)` per queue. The negotiated
   size replaces the constant in `SplitQueue::new`, `setup_queue` and netdrv's ring arithmetic (`% QSIZE` at `netdrv.rs:211,231,277,331`:
   a field `qsize` instead); netdrv's pool stays 128 slots (a slot that is not on the device's ring waits in the pool, as a full ring
   does today). The wanted sizes do not rise (queue depth is T280's).
3. **Claim lists.** Delete `MAX_CLAIM_DMA` and `MAX_CLAIM_IRQS`. `encode_claim_pci_reply` refuses (`None`) a claim whose `handles()` is
   over `abi::limits::MAX_MSG_HANDLES`; `decode_claim_pci_reply` refuses counts whose handles would be over it or whose bytes do not
   match (as today). Refer to the constant by name, never its value. `netsup` and `rngd` size their handle buffers
   `[0u64; abi::limits::MAX_MSG_HANDLES]` (or a `Vec` of that length).
4. **Interrupt roles.** Replace `DeviceIrqQueue0..7` by a role range: `Role::DeviceIrqQueue(n)` encoded as `0x1000 + n` for `n` below
   2047 (MSI-X's 2048 entries less the configuration entry: hardware), with `device_irq` and `device_irq_what` over the range and the
   decoder refusing a number at or past `0x1000 + 2047`. `MAX_DEVICE_IRQ_QUEUES` becomes 2047 with that comment. The users (blkd,
   netdrv, rngd, devmgr's start of blkd, netsup) change only by name. (A driver with more interrupts than a startup message's handles
   takes them from its claim reply, as rngd does: T280.)
5. **X-BUS** already has the dated note on the `ListPci` cursor (written with this epic's plan); nothing else.

## Acceptance check (written first)

- Host (run once): `mounts/tests` a fake device list of 40 (some `Ignored`, the 40th answering `End` after it): `discover_all` probes
  every index 0 to 40 and returns the volumes. Fails today: the loop is not separable and stops at 16 (write the test against the
  current loop's behaviour first by porting it unchanged into the function with `MAX_DEVICES`, watch it fail, then remove the cap).
- Host: `virtio` tests of `queue_size`: (8, 256, 4) is 8, (8, 4, 4) is 4, (8, 2, 4) is `None`, (128, 64, 1) is 64, (8, 6, 4) is 4.
- Host: `proto/tests/wire.rs`: a claim of 2 + 20 + (MAX_MSG_HANDLES - 22) handles encodes and decodes, one more is refused;
  `Role::device_irq(2046)` is `DeviceIrqQueue(2046)` and 2047 is `None`, and that role survives `Startup::encode` and `decode`. Fail today.
- QEMU: the second test disk is given `,queue-size=4` (`scripts/os_boot_test.py:163`, the `PCI_DEVICES` row of slot 6; QEMU's
  `virtio-blk-pci` takes a power of two above 2). Every suite test on that disk (`DiskRig`, which opens device 1) then runs blkd on a
  4-entry queue. Fails today: blkd exits 23 and every `DiskRig` test fails.

## Tests and docs in the same PR

`proto/tests/wire.rs:52-64,1393-1398`; the comment above `PCI_DEVICES` in `scripts/os_boot_test.py` (why slot 6 has a small queue);
`docs/reference/TEST-TOOLS.md` the `mounts` and `virtio` rows. No SYSCALLS change. S6-SPEC 4 and NET-SPEC 5.1 are amended by OD410.

## Review and gates

Default review. No kernel change: no lock census. 250-400 lines.
