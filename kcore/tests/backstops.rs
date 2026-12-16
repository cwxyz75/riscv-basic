//! PL8: the backstops follow the memory of the machine, as KERNEL-V1-SPEC 2.5's table says, and a small machine is no worse off than the old constants.

use kcore::limits::Backstops;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

#[test]
fn a_large_machine_has_the_figures_of_the_table() {
    let b = Backstops::for_ram(
        4 * GIB,
        kcore::kwindow::slots_for_ram(4 * GIB, true) as usize,
    );
    assert_eq!(b.objects, (4 * GIB / 4096) as usize);
    assert_eq!(b.ipc_bytes, (4 * GIB / 32) as usize);
    assert_eq!(
        b.processes, 4096,
        "RAM / 1 MiB (T335: no call locks every space)"
    );
    assert_eq!(
        b.user_threads, 65536,
        "RAM / 64 KiB (OD293: the stack window is sized to hold them, there is no second cap)"
    );
    assert_eq!(b.dma_total_pages, 4 * GIB / 16 / 4096);
}

#[test]
fn processes_follow_the_ram_to_two_to_the_twenty_second_with_the_old_constant_as_the_floor() {
    assert_eq!(Backstops::for_ram(256 * MIB, 32768).processes, 256);
    assert_eq!(Backstops::for_ram(16 * MIB, 32768).processes, 64);
    assert_eq!(Backstops::for_ram(GIB << 20, usize::MAX).processes, 1 << 22);
    assert_eq!(
        Backstops::for_ram(4096 * GIB, usize::MAX).processes,
        1 << 22,
        "RAM / 1 MiB is 4 Mi, exactly 2^22 (Linux's PID_MAX_LIMIT)"
    );
    // KLIM3: 8 TiB is 8 Mi processes by RAM, and 2^22 is the most
    assert_eq!(
        Backstops::for_ram(8192 * GIB, usize::MAX).processes,
        1 << 22
    );
    assert_eq!(
        Backstops::for_ram(2048 * GIB, usize::MAX).processes,
        2 << 20,
        "below the bound the figure is RAM / 1 MiB: 2 Mi at 2 TiB"
    );
}

#[test]
fn a_small_machine_keeps_the_old_figures_and_a_bigger_one_differs() {
    let small = Backstops::for_ram(16 * MIB, 32768);
    assert_eq!(small, Backstops::DEFAULT);
    let mid = Backstops::for_ram(128 * MIB, 32768);
    let big = Backstops::for_ram(4 * GIB, 32768);
    assert!(mid.objects < big.objects && mid.ipc_bytes < big.ipc_bytes);
    assert!(mid.dma_total_pages < big.dma_total_pages);
}

#[test]
fn threads_never_exceed_the_stack_window() {
    assert!(Backstops::for_ram(64 * GIB, 1000).user_threads <= 1000);
}

/// T255 (OD216), T271 PR B (OD223): the kernel's reserve below the commit limit is what the kernel takes outside every account, derived from the
/// harts and the user-thread backstop (itself from RAM): the harts' caches, the window tables of every stack slot, a few kernel threads, the class-N
/// reserve (the leaf's floor: a base and a share a thread), a margin. On the test machine (256 MiB, four harts) it is a few MiB where the old eighth
/// of RAM was 32.
#[test]
fn the_kernels_reserve_is_its_tables_and_caches() {
    use kcore::fcache::CACHE_MAX;
    use kcore::limits::{
        class_n_reserve_frames, kernel_reserve_frames, CLASS_N_BASE_FRAMES, RESERVE_KERNEL_THREADS,
        RESERVE_MARGIN_FRAMES,
    };
    let b = Backstops::for_ram(256 * MIB, 32768);
    let r = kernel_reserve_frames(4, b.user_threads);
    let class_n = class_n_reserve_frames(b.user_threads);
    assert_eq!(
        class_n,
        CLASS_N_BASE_FRAMES + b.user_threads as u64 * 256 / 4096
    );
    let want = 4 * CACHE_MAX as u64
        + 1
        + (b.user_threads as u64 + RESERVE_KERNEL_THREADS).div_ceil(64)
        + RESERVE_KERNEL_THREADS * kcore::job::STACK_FRAMES
        + class_n
        + RESERVE_MARGIN_FRAMES;
    assert_eq!(r, want);
    assert!(r * 4096 < 5 * MIB, "{r} frames");
    // more harts and more RAM (more threads) need more; a tiny machine still keeps its margin and the class-N base
    assert!(kernel_reserve_frames(8, b.user_threads) > r);
    let big = Backstops::for_ram(4 * GIB, 32768);
    assert!(kernel_reserve_frames(4, big.user_threads) > r);
    assert!(kernel_reserve_frames(1, 768) >= RESERVE_MARGIN_FRAMES + CLASS_N_BASE_FRAMES);
}
