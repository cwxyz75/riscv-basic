//! The platform IOMMU as the device tree describes it (IOMMU5; IOMMU-SPEC 2.2, 2.5, 2.6, 3.3). The discovery, which user space runs too (the device manager
//! enumerates PCI with it), is `kshared::iommutree` (FA3), re-exported here: its readers take any [`Tree`](crate::fdt::Tree), and the entry points below take
//! the kernel's parsed nodes. What stays here is what only the kernel asks of the tree: whether a PCI host is wholly behind the IOMMU, the windows that opens,
//! and the highest address the tree names.

use crate::devwin::{disabled, physical};
use crate::fdt::{Node, Nodes};
use alloc::vec::Vec;
use kshared::fdt::{phandle, TreeNode};
pub use kshared::iommutree::{
    map_entries, pci_memory_windows, Absent, Cause, Iommu, MapEntry, PciHost, PciWindows, RawEntry,
    Source, COMPATIBLE, PCI_HOST,
};

/// Find the one platform IOMMU, its sources and the PCI hosts whose `iommu-map` names it (`kshared::iommutree::discover` over the parsed nodes).
pub fn discover(nodes: &[Node]) -> Result<Iommu, Absent> {
    kshared::iommutree::discover(&Nodes(nodes))
}

/// Is every function of PCI host `host` behind the one platform IOMMU? Its `iommu-map` must name only that IOMMU, have no
/// `iommu-map-mask` that folds requester ids together (one that keeps all 16 bits is the identity), map each requester id to
/// the same device id (IOMMU-SPEC 2.2: device id = requester id; any other map can make two functions one device id, which one
/// domain per function cannot express), and cover every requester id the host can issue (0 to 0xffff: bus, device and
/// function). A host with no map, a partial map or a map naming anything else is not behind it (IOMMU-SPEC 2.6: fail closed; a
/// function outside the map would reach memory untranslated).
pub fn fully_behind_the_iommu(host: &Node, nodes: &[Node]) -> bool {
    let mut iommus = nodes
        .iter()
        .filter(|n| n.is_compatible(COMPATIBLE) && !disabled(n));
    let (Some(me), None) = (iommus.next().and_then(phandle), iommus.next()) else {
        return false;
    };
    // the mask is applied to a requester id before the lookup: one that keeps all 16 bits folds nothing, and any other makes
    // several functions one device id, which one domain per function cannot express
    if host.prop("iommu-map-mask").is_some() {
        match host.cells("iommu-map-mask").as_slice() {
            [m] if m & 0xffff == 0xffff => {}
            _ => return false,
        }
    }
    let Some(map) = map_entries(host).map(|m| m.collect::<Vec<_>>()) else {
        return false;
    };
    if map.is_empty()
        || map
            .iter()
            .any(|e| e.iommu != me || e.did_base != e.rid_base)
    {
        return false;
    }
    let mut spans: Vec<(u64, u64)> = map
        .iter()
        .map(|e| {
            (
                u64::from(e.rid_base),
                u64::from(e.rid_base).saturating_add(u64::from(e.len)),
            )
        })
        .collect();
    spans.sort_unstable();
    let mut covered = 0u64;
    for (start, end) in spans {
        if start > covered {
            return false; // a hole
        }
        covered = covered.max(end);
    }
    covered >= 0x1_0000
}

/// The PCI hosts fully behind the IOMMU (`fully_behind_the_iommu`), not disabled, on a bus that passes addresses through: their
/// ECAM and memory windows are device windows (IOMMU-SPEC 2.6; `kcore::devwin`). Any other host gets none.
pub fn pci_windows(nodes: &[Node]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for host in nodes.iter().filter(|n| {
        n.is_compatible(PCI_HOST)
            && fully_behind_the_iommu(n, nodes)
            && !disabled(n)
            && physical(n, nodes)
    }) {
        let (Some(ecam), Some(mem)) = (host.regs().first().copied(), pci_memory_windows(host))
        else {
            continue;
        };
        out.push(ecam);
        out.extend(mem);
    }
    out
}

/// One past the highest physical address the tree names: RAM, reserved memory, the `reg` of every node on a bus that passes
/// addresses through, and the parent side of every PCI host's `ranges` (IOMMU-SPEC 3.3: a tree that names anything at or above
/// `IO_BASE` is a boot refusal). `None` if some range overflows 64 bits.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (read once at boot)
pub fn highest_address(nodes: &[Node]) -> Option<u64> {
    let mut top = 0u64;
    let mut see = |(a, s): (u64, u64)| -> Option<()> {
        top = top.max(a.checked_add(s)?);
        Some(())
    };
    for r in crate::fdt::memory_ranges(nodes) {
        see(r)?;
    }
    for r in crate::fdt::reserved_ranges(nodes) {
        see(r)?;
    }
    for n in nodes {
        if n.path.starts_with("/memory") || n.path.starts_with("/reserved-memory") {
            continue; // (counted above)
        }
        if physical(n, nodes) && n.path != "/" {
            for r in n.regs() {
                see(r)?;
            }
        }
        if n.is_compatible(PCI_HOST) {
            for r in pci_memory_windows(n).into_iter().flatten() {
                see(r)?;
            }
        }
    }
    Some(top)
}
