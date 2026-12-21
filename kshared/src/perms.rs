//! The permissions of a mapping (what an ELF segment asks for and a page table holds). `kcore::pagetable` re-exports [`Perms`] and adds what only a page table
//! decides (the W^X and reserved-combination checks, `PermsCheck`).

/// Permissions of a mapping. `user` is the U bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Perms {
    pub read: bool,
    pub write: bool,
    pub exec: bool,
    pub user: bool,
}

impl Perms {
    pub const R: Perms = Perms {
        read: true,
        write: false,
        exec: false,
        user: false,
    };
    pub const RW: Perms = Perms {
        read: true,
        write: true,
        exec: false,
        user: false,
    };
    pub const RX: Perms = Perms {
        read: true,
        write: false,
        exec: true,
        user: false,
    };
    pub const X: Perms = Perms {
        read: false,
        write: false,
        exec: true,
        user: false,
    };

    /// No access at all (T306, NT's `PAGE_NOACCESS`): a region may have it (a guard page), a page-table entry never does (an entry with R, W and X
    /// clear and V set is a pointer to the next level on RISC-V, so a page of such a region has no valid entry). A user region's, as every region's
    /// permissions are, so that it compares equal to what `process_map` makes of no permission bits.
    pub const NONE: Perms = Perms {
        read: false,
        write: false,
        exec: false,
        user: true,
    };

    pub const fn user(self) -> Perms {
        Perms { user: true, ..self }
    }

    /// Does this allow no access at all (read, write and execute all clear)?
    pub const fn is_none(self) -> bool {
        !self.read && !self.write && !self.exec
    }
}
