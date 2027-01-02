//! What a loader hands over: the mapped bytes of a module, and its program headers.

use crate::{word, xword, Error};
use kshared::tls;

/// The bytes of one loaded segment at its link address. A loader gives the module's **read-only** segments: the linker puts every table this crate
/// reads there (the dynamic section, which is in RELRO, is handed over by itself, and only read while the module is parsed).
#[derive(Debug, Clone, Copy)]
pub struct Segment<'a> {
    pub vaddr: u64,
    pub bytes: &'a [u8],
}

/// The bytes from link address `vaddr` to the end of the segment that holds it.
pub(crate) fn rest<'a>(image: &[Segment<'a>], vaddr: u64) -> Option<&'a [u8]> {
    image.iter().find_map(|s| {
        let at = usize::try_from(vaddr.checked_sub(s.vaddr)?).ok()?;
        s.bytes.get(at..).filter(|b| !b.is_empty())
    })
}

/// The program headers a loader needs besides the segments it maps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Headers {
    /// `PT_DYNAMIC`: its link address and length.
    pub dynamic: Option<(u64, u64)>,
    /// `PT_TLS`: the module's block, and the link address of its initial image.
    pub tls: Option<(tls::Module, u64)>,
}

const PT_DYNAMIC: u32 = 2;
const PT_TLS: u32 = 7;

/// Read a program header table (ELF64: 56 bytes an entry). Two of either kind is refused.
pub fn headers(phdrs: &[u8]) -> Result<Headers, Error<'static>> {
    const BAD: Error<'static> = Error::Malformed("program headers");
    if !phdrs.len().is_multiple_of(tls::PHDR) {
        return Err(BAD);
    }
    let mut out = Headers {
        dynamic: None,
        tls: None,
    };
    for p in phdrs.as_chunks::<{ tls::PHDR }>().0 {
        let field = |at| xword(p, at).ok_or(BAD);
        match word(p, 0).ok_or(BAD)? {
            PT_DYNAMIC => {
                if out.dynamic.replace((field(16)?, field(32)?)).is_some() {
                    return Err(BAD);
                }
            }
            PT_TLS => {
                let vaddr = field(16)?;
                let m = tls::Module::new(vaddr, field(32)?, field(40)?, field(48)?).ok_or(BAD)?;
                if out.tls.replace((m, vaddr)).is_some() {
                    return Err(BAD);
                }
            }
            _ => {}
        }
    }
    Ok(out)
}
