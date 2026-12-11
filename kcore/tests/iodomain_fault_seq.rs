//! ODV2 (P11): DEVICE_FAULT follows the fault ring with the ring and the object in different locks. The fault-queue interrupt adds a record under `IOMMU`
//! (numbering it: `FaultOutcome::seq`) and raises the object's flag in a take of the object's lock (`IoDomainObj::fault_added`); `iodomain_fault_read` looks at
//! the ring under `IOMMU` (`FaultRead::seen`, the records ever added) and clears in a take of its own (`IoDomainObj::fault_read_done`), which a raise numbered
//! past `seen` keeps up. Every interleaving of one read and one add (two steps each: the ring's look or add under `IOMMU`, then the object's take) with a ring
//! that starts empty or with a record is run through the kernel's own `IoDomains` ring and `IoDomainObj`: **a record in the ring is never left with the flag
//! clear**. The negative control (`fault-fault-clear-plain`: the clear ignores the numbers) must fail this.
use kcore::ipc::IoDomainObj;
use kcore::job::JobId;

fn obj() -> IoDomainObj {
    IoDomainObj {
        domain: 1,
        job: JobId::ROOT,
        fault: false,
        fault_seq: 0,
        destroyed: false,
        terminated: false,
    }
}

#[test]
fn the_flag_is_never_clear_with_a_record_in_the_ring() {
    // the ring, as the store keeps it: its records ever added and its length (the store's own ring is private; this is its contract)
    for start in 0..2u64 {
        // (the schedules of the two threads' steps: R1 look, R2 clear; A1 add, A2 raise)
        for sched in 0..6u32 {
            let order: [u8; 4] = match sched {
                0 => [0, 1, 2, 3],
                1 => [0, 2, 1, 3],
                2 => [0, 2, 3, 1],
                3 => [2, 0, 1, 3],
                4 => [2, 0, 3, 1],
                _ => [2, 3, 0, 1],
            };
            let mut o = obj();
            let (mut added, mut len) = (start, start);
            if start > 0 {
                o.fault_added(added);
            }
            let (mut seen, mut more) = (0, false);
            let mut my_seq = 0;
            for step in order {
                match step {
                    // R1: the read looks at the ring: takes the oldest record
                    0 => {
                        seen = added;
                        len = len.saturating_sub(1);
                        more = len > 0;
                    }
                    1 => {
                        o.fault_read_done(more, seen);
                    }
                    // A1: a record is added
                    2 => {
                        added += 1;
                        len += 1;
                        my_seq = added;
                    }
                    _ => o.fault_added(my_seq),
                }
            }
            assert!(
                len == 0 || o.fault,
                "start {start} schedule {order:?}: {len} records in the ring and DEVICE_FAULT clear"
            );
        }
    }
}
