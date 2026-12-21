//! A report that lists every live object (`Registry::live_ids`) built its list with infallible pushes, so a machine with no memory left panicked the kernel
//! in the middle of its own stall report (T382). `try_live_ids` is the refused form: `None` when the heap has no room, the list when it has.
//! The allocator below fails every allocation of 1 KiB or more while armed (the list's first block is that size), and the objects are made before it is.
use kcore::ipc::KObj;
use kcore::object::Registry;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, Ordering};

struct Refusing;
static ARMED: AtomicBool = AtomicBool::new(false);

// SAFETY: every method forwards to the system allocator, or returns null (which the contract allows) for a block of 1 KiB or more while armed.
unsafe impl GlobalAlloc for Refusing {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if ARMED.load(Ordering::SeqCst) && l.size() >= 1024 {
            return std::ptr::null_mut();
        }
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if ARMED.load(Ordering::SeqCst) && n >= 1024 {
            return std::ptr::null_mut();
        }
        System.realloc(p, l, n)
    }
}

#[global_allocator]
static A: Refusing = Refusing;

#[test]
fn a_list_of_live_objects_is_refused_not_aborted() {
    let reg: Registry<KObj> = Registry::new();
    for i in 0..600u64 {
        reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: i, uid: i }, 0));
    }
    let want = reg.live_ids().len();
    assert_eq!(want, 600);
    ARMED.store(true, Ordering::SeqCst);
    let refused = reg.try_live_ids();
    ARMED.store(false, Ordering::SeqCst);
    assert!(refused.is_none(), "the list was made with no room for it");
    let ok = reg.try_live_ids().expect("with room the list is made");
    assert_eq!(ok.len(), want);
}
