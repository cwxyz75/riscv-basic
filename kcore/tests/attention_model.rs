//! The attention words against a reference (KSC2, K6): harts run threads of processes, markers raise attention for a process, and the model checks what
//! each hart and each kick must be: a kick reaches exactly the harts that run the target, a hart's trap is quiet exactly while its process's word has not
//! moved since its activation, and no process's mark moves another's word.
use kcore::attention::{enter, is_quiet, leave, published_pid, raise, Word};
use kcore::sync::{AtomicU64, Ordering};

const HARTS: usize = 16;
const PROCS: usize = 5;

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % n
    }
}

#[test]
fn kicks_reach_exactly_the_harts_running_the_target_and_words_stay_per_process() {
    for seed in 0..50u64 {
        let mut rng = Rng(seed + 1);
        let words: Vec<Word> = (0..PROCS).map(|_| Word::new()).collect();
        let pid: Vec<AtomicU64> = (0..HARTS).map(|_| AtomicU64::new(0)).collect();
        let seen: Vec<AtomicU64> = (0..HARTS).map(|_| AtomicU64::new(0)).collect();
        // the reference: the process each hart runs and the word it saw
        let mut runs = [None::<usize>; HARTS];
        let mut saw = [0u64; HARTS];
        let mut model_words = [1u64; PROCS];
        for _ in 0..400 {
            if rng.next(3) == 0 {
                // a marker raises attention for one process
                let target = rng.next(PROCS);
                let mut kicked = Vec::new();
                raise(
                    &words[target],
                    target as u64 + 1,
                    HARTS,
                    || {},
                    |h| published_pid(&pid[h]),
                    |h| kicked.push(h),
                );
                model_words[target] += 1;
                let want: Vec<usize> = (0..HARTS).filter(|&h| runs[h] == Some(target)).collect();
                assert_eq!(
                    kicked, want,
                    "seed {seed}: the kick reaches the harts that run the target"
                );
            } else if rng.next(4) == 0 {
                // a hart stops running its process (SFU3: the idle thread or a kernel thread runs): no kick reaches it any more
                let h = rng.next(HARTS);
                leave(&pid[h]);
                runs[h] = None;
            } else {
                // a hart activates a thread of some process
                let (h, p) = (rng.next(HARTS), rng.next(PROCS));
                let got = enter(&pid[h], &seen[h], p as u64 + 1, &words[p]);
                runs[h] = Some(p);
                saw[h] = model_words[p];
                assert_eq!(got, saw[h]);
            }
            // every hart's trap is quiet exactly while its process's word is the one it saw
            for h in 0..HARTS {
                if let Some(p) = runs[h] {
                    assert_eq!(
                        is_quiet(&seen[h], &words[p]),
                        saw[h] == model_words[p],
                        "seed {seed}: hart {h} running process {p}"
                    );
                }
            }
            for p in 0..PROCS {
                assert_eq!(words[p].load(), model_words[p], "seed {seed}: word of {p}");
            }
        }
    }
}

/// The cost of a kick does not grow with the processes that are not the target: the same harts are kicked whether 5 or 5000 other processes run.
#[test]
fn a_kick_does_not_depend_on_unrelated_processes() {
    for others in [0usize, 50, 5000] {
        let target = Word::new();
        let pid: Vec<AtomicU64> = (0..8)
            .map(|h| AtomicU64::new(if h == 3 { 1 } else { 100 + h as u64 }))
            .collect();
        let bystanders: Vec<Word> = (0..others).map(|_| Word::new()).collect();
        let mut kicked = Vec::new();
        raise(
            &target,
            1,
            8,
            || {},
            |h| pid[h].load(Ordering::SeqCst),
            |h| kicked.push(h),
        );
        assert_eq!(kicked, [3]);
        assert!(
            bystanders.iter().all(|w| w.load() == 1),
            "no other process's word moved"
        );
    }
}

/// SFU3 (OD304): the scan of a kill or a stop reads each hart's published process once, so its cost is the number of harts, and a hart that is idle (it has left)
/// is read and not kicked. At 4096 harts, the most the kernel manages (OD279): 4096 reads and exactly the kicks of the harts that run the target.
#[test]
fn the_scan_reads_each_hart_once_and_kicks_only_the_harts_that_run_the_target() {
    const BIG: usize = 4096;
    let pid: Vec<AtomicU64> = (0..BIG).map(|_| AtomicU64::new(0)).collect();
    let seen: Vec<AtomicU64> = (0..BIG).map(|_| AtomicU64::new(0)).collect();
    let (target, other) = (Word::new(), Word::new());
    for h in (0..BIG).step_by(7) {
        enter(&pid[h], &seen[h], 7, &target);
    }
    for h in (3..BIG).step_by(11) {
        enter(&pid[h], &seen[h], 9, &other);
    }
    // some of the target's harts have gone idle since
    let idle: Vec<usize> = (0..BIG).step_by(7).filter(|h| h % 5 == 0).collect();
    for &h in &idle {
        leave(&pid[h]);
    }
    let (reads, mut kicked) = (std::cell::Cell::new(0usize), Vec::new());
    raise(
        &target,
        7,
        BIG,
        || {},
        |h| {
            reads.set(reads.get() + 1);
            published_pid(&pid[h])
        },
        |h| kicked.push(h),
    );
    assert_eq!(reads.get(), BIG, "one read for each hart");
    // (a hart of the other process's stride that the first loop also named runs the other process)
    let want: Vec<usize> = (0..BIG)
        .step_by(7)
        .filter(|h| !idle.contains(h) && h % 11 != 3)
        .collect();
    assert_eq!(
        kicked, want,
        "the harts that run the target, and no idle one"
    );
}
