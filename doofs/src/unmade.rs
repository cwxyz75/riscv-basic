//! Files an open made and then refused, whose unlink was refused too (for memory): they are still to be taken back. The server has the room to list
//! one before it makes the file.

use crate::{Error, Fs, FsError, NodeId};
use falloc::{FVec, NoMemory};
use fsfmt::Device;

/// The files still to be taken back, each as the directory, the name and the node it was made as.
#[derive(Default)]
pub struct Unmade {
    list: FVec<(NodeId, FVec<u8>, NodeId)>,
    /// The copy of the name of the file being made.
    name: FVec<u8>,
}

impl Unmade {
    pub fn new() -> Unmade {
        Unmade::default()
    }

    /// Before a file is made as `name`: what listing it would take.
    pub fn prepare(&mut self, name: &[u8]) -> Result<(), NoMemory> {
        self.list.try_reserve(1)?;
        self.name = FVec::try_from_slice(name)?;
        Ok(())
    }

    /// The file [`Unmade::prepare`] was made for, `node` in `dir`, could not be unlinked: list it. Allocates nothing.
    pub fn keep(&mut self, dir: NodeId, node: NodeId) {
        let name = core::mem::take(&mut self.name);
        let listed = self.list.try_push((dir, name, node));
        debug_assert!(listed.is_ok(), "the room was made before the file was");
    }

    /// Before a request is handed the node `name` of `dir` names: one listed is unlinked first, and while that is refused so is the request. A node no
    /// request was handed holds nothing anyone wrote, so taking it back later loses nothing.
    pub fn admit<D: Device>(
        &mut self,
        fs: &mut Fs<D>,
        dir: NodeId,
        name: &[u8],
    ) -> Result<(), FsError> {
        match self
            .list
            .iter()
            .position(|(d, n, _)| *d == dir && &n[..] == name)
        {
            Some(at) => take_back(&mut self.list, fs, at),
            None => Ok(()),
        }
    }

    /// Before `from_name` of `from` is renamed to `to_name` of `to`.
    pub fn admit_rename<D: Device>(
        &mut self,
        fs: &mut Fs<D>,
        from: (NodeId, &[u8]),
        to: (NodeId, &[u8]),
    ) -> Result<(), FsError> {
        // (a file renamed away from the name it is listed under could be written and renamed back)
        self.admit(fs, from.0, from.1)?;
        self.admit(fs, to.0, to.1)
    }

    /// How many are still listed (one that left the list changed the volume, or had been by someone else).
    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Try again, each at most once and no more after a refusal for memory. `true`: the volume changed.
    pub fn retry<D: Device>(&mut self, fs: &mut Fs<D>) -> bool {
        let mut changed = false;
        while !self.list.is_empty() {
            let last = self.list.len() - 1;
            if take_back(&mut self.list, fs, last).is_err() {
                break;
            }
            changed = true;
        }
        changed
    }
}

/// Unlink entry `at`, if its name is still the file the open made, and forget it. `Err`: that could not be found out or done (no memory, a block not
/// there yet, the device), and it stays listed.
fn take_back<D: Device>(
    list: &mut FVec<(NodeId, FVec<u8>, NodeId)>,
    fs: &mut Fs<D>,
    at: usize,
) -> Result<(), FsError> {
    let (dir, name, node) = &list[at];
    match fs.lookup(*dir, name) {
        Ok(id) if id == *node => fs.unlink(*dir, name)?,
        // (the name is another's, or nobody's: there is nothing to take back)
        Ok(_) | Err(FsError::Fs(Error::NotFound)) => {}
        Err(e) => return Err(e),
    }
    list.swap_remove(at);
    Ok(())
}
