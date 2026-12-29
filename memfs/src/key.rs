//! The keys of the index sets: `(key bytes, node)` in that order, and a way to look one up by borrowed bytes (so that taking an entry out, which
//! happens on release paths, allocates nothing).

use crate::NodeId;
use core::borrow::Borrow;
use core::cmp::Ordering;
use core::ops::Deref;

/// The index key of an attribute value ([`crate::AttrType::key`]): the value itself (`Bytes`, `Text`) or its eight order-preserving bytes.
#[derive(Debug, Clone, Copy)]
pub enum IndexKey<'a> {
    Bytes(&'a [u8]),
    Num([u8; 8]),
}

impl Deref for IndexKey<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            IndexKey::Bytes(b) => b,
            IndexKey::Num(n) => n,
        }
    }
}

/// One entry of an index: the node's key and its id.
pub(crate) struct Entry<K> {
    key: K,
    id: NodeId,
}

impl<K: AsRef<[u8]>> Entry<K> {
    pub(crate) fn new(key: K, id: NodeId) -> Entry<K> {
        Entry { key, id }
    }
    pub(crate) fn key(&self) -> &[u8] {
        self.key.as_ref()
    }
    pub(crate) fn id(&self) -> NodeId {
        self.id
    }
}

/// What an entry is compared by: an `Entry`, or a borrowed `(key, id)`.
pub(crate) trait Probe {
    fn parts(&self) -> (&[u8], NodeId);
}

impl<K: AsRef<[u8]>> Probe for Entry<K> {
    fn parts(&self) -> (&[u8], NodeId) {
        (self.key.as_ref(), self.id)
    }
}

impl Probe for (&[u8], NodeId) {
    fn parts(&self) -> (&[u8], NodeId) {
        *self
    }
}

impl PartialEq for dyn Probe + '_ {
    fn eq(&self, o: &Self) -> bool {
        self.parts() == o.parts()
    }
}
impl Eq for dyn Probe + '_ {}
impl PartialOrd for dyn Probe + '_ {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for dyn Probe + '_ {
    fn cmp(&self, o: &Self) -> Ordering {
        self.parts().cmp(&o.parts())
    }
}

impl<K: AsRef<[u8]>> PartialEq for Entry<K> {
    fn eq(&self, o: &Self) -> bool {
        self.parts() == o.parts()
    }
}
impl<K: AsRef<[u8]>> Eq for Entry<K> {}
impl<K: AsRef<[u8]>> PartialOrd for Entry<K> {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl<K: AsRef<[u8]>> Ord for Entry<K> {
    fn cmp(&self, o: &Self) -> Ordering {
        self.parts().cmp(&o.parts())
    }
}

impl<'a, K: AsRef<[u8]> + 'a> Borrow<dyn Probe + 'a> for Entry<K> {
    fn borrow(&self) -> &(dyn Probe + 'a) {
        self
    }
}
