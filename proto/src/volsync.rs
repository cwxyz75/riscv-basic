//! The walk over the registry's listing that makes every volume durable at a session's end (FA9, FA0). It is run at a release, so it **takes no
//! room**: one name is held at a time, on the stack, and the listing is read where the reply landed.

use crate::file::MAX_COMPONENT;

/// What a volume's server is published as.
const PREFIX: &[u8] = b"vol-uuid-";

/// The listing and the sync, as the caller's connection does them.
pub trait Volumes {
    type Error;
    /// One page of the names after `after` (empty: from the start), each given to `name`; a page of none is the end.
    fn page(&mut self, after: &[u8], name: &mut dyn FnMut(&[u8])) -> Result<(), Self::Error>;
    /// Make the volume published as `name` durable (a volume that cannot be is the implementor's to say: the walk goes on).
    fn sync(&mut self, name: &[u8]);
}

/// A listed name, held where it needs no room. (A listing's names are components: the decoder refuses a longer one.)
struct Name {
    bytes: [u8; MAX_COMPONENT],
    len: usize,
}

impl Name {
    const NONE: Name = Name {
        bytes: [0; MAX_COMPONENT],
        len: 0,
    };

    fn set(&mut self, n: &[u8]) {
        self.len = n.len().min(MAX_COMPONENT);
        self.bytes[..self.len].copy_from_slice(&n[..self.len]);
    }

    fn get(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// [`Volumes::sync`] every `vol-uuid-` name listed. The error is the listing's.
pub fn sync_volumes<V: Volumes>(v: &mut V) -> Result<(), V::Error> {
    let mut after = Name::NONE;
    loop {
        // (the page is borrowed while it is read, so the first volume of it is synced after, and the listing is asked again from there)
        let (mut volume, mut last) = (Name::NONE, Name::NONE);
        v.page(after.get(), &mut |n| {
            if volume.len == 0 {
                last.set(n);
                if n.starts_with(PREFIX) {
                    volume.set(n);
                }
            }
        })?;
        if last.len == 0 {
            return Ok(());
        }
        if volume.len != 0 {
            v.sync(volume.get());
        }
        after = last;
    }
}
