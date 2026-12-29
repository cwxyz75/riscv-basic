//! The attributes of one node: a vector sorted by name. A node has few of them, so it takes no more memory than they need (an `FMap`
//! keeps a spare chunk of 16 entries on every node that has any room reserved), and an insert shifts only those few.

use crate::charge::price;
use crate::AttrType;
use falloc::{FVec, NoMemory, Reserved};

type Value = (AttrType, FVec<u8>);

#[derive(Default)]
pub struct Attrs(FVec<(FVec<u8>, Value)>);

impl Attrs {
    pub fn new() -> Self {
        Attrs(FVec::new())
    }

    fn find(&self, name: &[u8]) -> Result<usize, usize> {
        self.0.binary_search_by(|(n, _)| n[..].cmp(name))
    }

    pub fn get(&self, name: &[u8]) -> Option<&Value> {
        self.find(name).ok().map(|i| &self.0[i].1)
    }

    /// Room for one more attribute: the next `insert_reserved` cannot fail.
    pub fn reserve(&mut self) -> Result<(), NoMemory> {
        self.0.try_reserve(1)
    }

    /// Put `value` under `name`, replacing what is there (in place), or in the room `reserve` made.
    pub fn insert_reserved(&mut self, name: FVec<u8>, value: Value) {
        match self.find(&name) {
            Ok(i) => self.0[i].1 = value,
            Err(i) => self.0.try_insert(i, (name, value)).reserved(),
        }
    }

    pub fn replace(&mut self, name: &[u8], value: Value) {
        if let Ok(i) = self.find(name) {
            self.0[i].1 = value;
        }
    }

    pub fn remove(&mut self, name: &[u8]) {
        if let Ok(i) = self.find(name) {
            self.0.remove(i);
        }
    }

    /// What it holds of the heap: the vector and every name and value.
    pub fn held(&self) -> usize {
        let block = price(self.0.capacity() * core::mem::size_of::<(FVec<u8>, Value)>());
        self.0
            .iter()
            .map(|(n, (_, v))| price(n.capacity()) + price(v.capacity()))
            .sum::<usize>()
            + block
    }

    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &Value)> {
        self.0.iter().map(|(n, v)| (&n[..], v))
    }
}
