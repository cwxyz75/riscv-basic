//! T335 slice F: a job's index of its processes (`Jobs::members`, `next_member`) against a plain list that asks `is_within` of every process, as `job_kill` and
//! a job's exception channel did before it. Random trees of jobs, processes added (to any job, ids ascending) and removed, a cursor walked by `next_member`.
//! Mutation check (by hand): an `add_member` that stops at the job itself (leaves out the ancestors) fails every run that kills or covers from a job above.

use kcore::job::{JobId, Jobs, Limits};

struct Lcg(u64);
impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

#[test]
fn the_index_agrees_with_a_scan_of_every_process() {
    for seed in 1..=60u64 {
        let mut r = Lcg(seed);
        let mut jobs = Jobs::new();
        let mut ids = vec![JobId::ROOT];
        for _ in 0..r.next(8) + 1 {
            let parent = ids[r.next(ids.len() as u64) as usize];
            ids.push(jobs.create(parent, Limits::UNLIMITED).unwrap());
        }
        // (pid, job) of the processes in the table
        let mut procs: Vec<(u64, JobId)> = Vec::new();
        let mut next_pid = 1u64;
        for _ in 0..300 {
            if procs.is_empty() || r.next(3) != 0 {
                let job = ids[r.next(ids.len() as u64) as usize];
                jobs.reserve_member(job).unwrap();
                jobs.add_member(job, next_pid);
                procs.push((next_pid, job));
                next_pid += 1 + r.next(3);
            } else {
                let (pid, job) = procs.remove(r.next(procs.len() as u64) as usize);
                jobs.remove_member(job, pid);
            }
            let probe = ids[r.next(ids.len() as u64) as usize];
            let want: Vec<u64> = procs
                .iter()
                .filter(|&&(_, j)| jobs.is_within(j, probe))
                .map(|&(p, _)| p)
                .collect();
            let mut want_sorted = want.clone();
            want_sorted.sort_unstable();
            assert_eq!(
                jobs.members(probe).collect::<Vec<_>>(),
                want_sorted,
                "seed {seed}"
            );
            assert_eq!(jobs.member_count(probe), want.len());
            // the cursor, from every starting point
            let mut after = 0;
            let mut seen = Vec::new();
            while let Some(p) = jobs.next_member(probe, after) {
                assert!(p > after);
                seen.push(p);
                after = p;
            }
            assert_eq!(seen, want_sorted, "a walk by next_member, seed {seed}");
        }
    }
}
