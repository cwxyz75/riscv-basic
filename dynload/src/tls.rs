//! Static TLS: the modules of the load, placed from `tp` in load order, the program first (`kshared::tls`, which `rt::tls` lays a thread out by).

use crate::Error;
use falloc::FVec;
use kshared::tls;

/// A module's place in the static TLS: what its TLS relocations are made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TlsSlot {
    /// The `TLS_DTPMOD64` value: 1 up, over the modules that have a `PT_TLS`, in load order.
    pub id: u64,
    /// The block's offset from `tp`; `None` for a module added while the program runs (`dlopen`), whose block each thread has through its DTV
    /// only: a `TLS_TPREL64` of it is refused.
    pub offset: Option<u64>,
}

#[derive(Debug)]
pub struct StaticTls {
    /// For each module given, in its order.
    pub slots: FVec<Option<TlsSlot>>,
}

/// Place the TLS of `modules` (`None`: the module has none), given in load order.
pub fn static_tls<'a>(
    modules: impl Iterator<Item = Option<tls::Module>>,
) -> Result<StaticTls, Error<'a>> {
    const BIG: Error<'static> = Error::Malformed("the TLS blocks do not fit");
    let mut slots = FVec::new();
    let (mut id, mut end) = (0u64, 0usize);
    for m in modules {
        let slot = match m {
            Some(m) => {
                let offset = m.place(end).ok_or(BIG)?;
                end = offset.checked_add(m.memsz).ok_or(BIG)?;
                id = id.checked_add(1).ok_or(BIG)?;
                Some(TlsSlot {
                    id,
                    offset: Some(offset as u64),
                })
            }
            None => None,
        };
        slots.try_push(slot)?;
    }
    Ok(StaticTls { slots })
}
