//! The attributes of one node: a vector sorted by name. A node has few of them, so it takes no more memory than they need (an `FMap`
//! keeps a spare chunk of 16 entries on every node that has any room reserved), and an insert shifts only those few.

use crate::charge::price;
use crate::AttrType;
use falloc::{FVec, NoMemory, Reserved};

type Value = (AttrType, FVec<u8>);

#[derive(Default)]
pub struct Attrs(
    FVec<(FVec<u8>, Value)>,
    /// The heap the names and values hold (`price`), kept as they change: a node's count is read with no walk of them.
    usize,
);

/// What the name and value of one attribute hold.
fn owned(name: &FVec<u8>, value: &Value) -> usize {
    price(name.capacity()) + price(value.1.capacity())
}

impl Attrs {
    pub fn new() -> Self {
        Attrs(FVec::new(), 0)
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
            Ok(i) => self.set_at(i, value),
            Err(i) => {
                self.1 += owned(&name, &value);
                self.0.try_insert(i, (name, value)).reserved()
            }
        }
    }

    pub fn replace(&mut self, name: &[u8], value: Value) {
        if let Ok(i) = self.find(name) {
            self.set_at(i, value);
        }
    }

    fn set_at(&mut self, i: usize, value: Value) {
        let (name, old) = &mut self.0[i];
        self.1 = self.1 - owned(name, old) + owned(name, &value);
        *old = value;
    }

    /// The bytes the vector grows by when one more attribute is put in (0 while it has room).
    pub fn growth(&self) -> usize {
        let cap = self.0.capacity();
        if self.0.len() < cap {
            return 0;
        }
        let one = core::mem::size_of::<(FVec<u8>, Value)>();
        price((2 * cap).max(4) * one) - price(cap * one)
    }

    pub fn remove(&mut self, name: &[u8]) {
        if let Ok(i) = self.find(name) {
            if let Some((name, value)) = self.0.remove(i) {
                self.1 -= owned(&name, &value);
            }
        }
    }

    /// What it holds of the heap: the vector and every name and value.
    pub fn held(&self) -> usize {
        self.1 + price(self.0.capacity() * core::mem::size_of::<(FVec<u8>, Value)>())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&[u8], &Value)> {
        self.0.iter().map(|(n, v)| (&n[..], v))
    }
}
