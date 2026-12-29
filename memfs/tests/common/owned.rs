//! The reading calls of the tree with their results copied out: the tree lends its bytes (FA6), and a test keeps them across later changes.
// (each test binary uses some of them)
#![allow(dead_code)]

use memfs::{AttrType, Error, Fs, Kind, NodeId, Store};

pub trait Owned {
    fn read_v(&self, id: NodeId, offset: u64, len: usize) -> Result<Vec<u8>, Error>;
    fn dir_list(
        &self,
        dir: NodeId,
        after: Option<&[u8]>,
        max: usize,
    ) -> Result<Vec<(Vec<u8>, Kind)>, Error>;
    fn get_attr(&self, id: NodeId, name: &[u8]) -> Result<(AttrType, Vec<u8>), Error>;
    fn attrs_of(&self, id: NodeId) -> Result<Vec<Vec<u8>>, Error>;
    fn index_list(&self) -> Vec<(Vec<u8>, AttrType)>;
    fn target_of(&self, id: NodeId) -> Result<Vec<u8>, Error>;
}

impl<S: Store> Owned for Fs<S> {
    fn read_v(&self, id: NodeId, offset: u64, len: usize) -> Result<Vec<u8>, Error> {
        self.read(id, offset, len).map(|b| b.to_vec())
    }
    fn dir_list(
        &self,
        dir: NodeId,
        after: Option<&[u8]>,
        max: usize,
    ) -> Result<Vec<(Vec<u8>, Kind)>, Error> {
        self.read_dir(dir, after, max)
            .map(|es| es.iter().map(|(n, k)| (n.to_vec(), *k)).collect())
    }
    fn get_attr(&self, id: NodeId, name: &[u8]) -> Result<(AttrType, Vec<u8>), Error> {
        self.attr_get(id, name).map(|(t, v)| (t, v.to_vec()))
    }
    fn attrs_of(&self, id: NodeId) -> Result<Vec<Vec<u8>>, Error> {
        self.attr_list(id)
            .map(|names| names.map(<[u8]>::to_vec).collect())
    }
    fn index_list(&self) -> Vec<(Vec<u8>, AttrType)> {
        self.indexes().map(|(n, t)| (n.to_vec(), t)).collect()
    }
    fn target_of(&self, id: NodeId) -> Result<Vec<u8>, Error> {
        self.read_link(id).map(<[u8]>::to_vec)
    }
}

/// A query's term that owns its bytes (`memfs::Term` borrows them).
#[derive(Debug, Clone)]
pub enum OwnedTerm {
    Eq(Vec<u8>),
    Range {
        lo: Option<Vec<u8>>,
        hi: Option<Vec<u8>>,
    },
}

impl OwnedTerm {
    pub fn term(&self) -> memfs::Term<'_> {
        match self {
            OwnedTerm::Eq(v) => memfs::Term::Eq(v),
            OwnedTerm::Range { lo, hi } => memfs::Term::Range {
                lo: lo.as_deref(),
                hi: hi.as_deref(),
            },
        }
    }
}
