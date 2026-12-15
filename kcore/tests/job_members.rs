//! T335 slice F, LGS3: each job's index of its **own** processes and the walk of a subtree (`Jobs::walk`, `walk_next`: a cursor of the job and the process
//! id, the jobs in pre-order, by id within each) against a plain list that asks `is_within` of every process, as `job_kill` and a job's exception
//! channel did before the index. Random trees of jobs, processes added (to any job, ids ascending) and removed, walks from every job, some with the
//! table changing between their steps.
//! Mutation checks (by hand): a walk that does not climb to a job's next sibling (stops at the end of the first subtree) fails every run with two
//! children; an `add_member` that also records the process in the parent's set visits it twice.

use kcore::job::{JobId, Jobs, Limits};
use kcore::jobhead::JobHeads;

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

/// The walk's order, from the tree: `job`'s own processes by id, then each child's subtree, children by index.
fn preorder(jobs: &Jobs, ids: &[JobId], procs: &[(u64, JobId)], job: JobId, out: &mut Vec<u64>) {
    let mut own: Vec<u64> = procs.iter().filter(|p| p.1 == job).map(|p| p.0).collect();
    own.sort_unstable();
    out.extend(own);
    let mut kids: Vec<JobId> = ids
        .iter()
        .copied()
        .filter(|&c| c != job && jobs.parent(c) == Some(job))
        .collect();
    kids.sort_by_key(|c| c.index());
    for c in kids {
        preorder(jobs, ids, procs, c, out);
    }
}

#[test]
fn the_walk_agrees_with_a_scan_of_every_process() {
    for seed in 1..=60u64 {
        let mut r = Lcg(seed);
        let jobs = Jobs::new();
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
            let mut want: Vec<u64> = procs
                .iter()
                .filter(|&&(_, j)| jobs.is_within(j, probe))
                .map(|&(p, _)| p)
                .collect();
            let mut order = Vec::new();
            preorder(&jobs, &ids, &procs, probe, &mut order);
            assert_eq!(jobs.members(probe), order, "the walk's order, seed {seed}");
            want.sort_unstable();
            order.sort_unstable();
            assert_eq!(
                order, want,
                "the walk visits the subtree's processes, seed {seed}"
            );
            let own = procs.iter().filter(|p| p.1 == probe).count();
            assert_eq!(
                jobs.member_count(probe),
                own,
                "a job's own processes only (LGS3)"
            );
            assert_eq!(jobs.own_members(probe).len(), own);
        }
        // every walk gave its use back: each job is freed when its creator's use goes
        for &id in ids.iter().skip(1).rev() {
            for &(pid, j) in &procs {
                if j == id {
                    jobs.remove_member(j, pid);
                }
            }
            procs.retain(|p| p.1 != id);
            jobs.release(id);
            jobs.unlink_pending(usize::MAX); // (the collector's step: a dead child's hold on its parent goes)
            assert!(!jobs.exists(id), "seed {seed}: a walk kept a use of {id:?}");
        }
        assert_eq!(jobs.live(), 1);
    }
}

/// A walk whose table changes between its steps (a `job_kill` whose victims leave, processes made meanwhile, a job made below): each process there for
/// the whole walk is visited once, none twice, and the walk ends.
#[test]
fn a_walk_survives_changes_between_its_steps() {
    for seed in 1..=60u64 {
        let mut r = Lcg(seed);
        let jobs = Jobs::new();
        let mut ids = vec![JobId::ROOT];
        for _ in 0..r.next(6) + 2 {
            let parent = ids[r.next(ids.len() as u64) as usize];
            ids.push(jobs.create(parent, Limits::UNLIMITED).unwrap());
        }
        let mut procs: Vec<(u64, JobId)> = Vec::new();
        let mut next_pid = 1u64;
        for _ in 0..40 {
            let job = ids[r.next(ids.len() as u64) as usize];
            jobs.reserve_member(job).unwrap();
            jobs.add_member(job, next_pid);
            procs.push((next_pid, job));
            next_pid += 1;
        }
        let target = ids[r.next(ids.len() as u64) as usize];
        let stays: Vec<u64> = procs
            .iter()
            .filter(|&&(_, j)| jobs.is_within(j, target))
            .map(|p| p.0)
            .collect();
        let mut gone = Vec::new();
        let mut w = jobs.walk(target);
        let mut seen = Vec::new();
        let mut steps = 0;
        while let Some(pid) = jobs.walk_next(&mut w) {
            assert!(!seen.contains(&pid), "seed {seed}: {pid} visited twice");
            seen.push(pid);
            steps += 1;
            assert!(steps < 1000);
            // (the victim leaves, as a killed process does; sometimes a new process and a new job appear below the target)
            if r.next(2) == 0 {
                if let Some(i) = procs.iter().position(|p| p.0 == pid) {
                    let (p, j) = procs.remove(i);
                    jobs.remove_member(j, p);
                    gone.push(p);
                }
            }
            if r.next(4) == 0 {
                let j = jobs.create(target, Limits::UNLIMITED).unwrap();
                ids.push(j);
                jobs.reserve_member(j).unwrap();
                jobs.add_member(j, next_pid);
                procs.push((next_pid, j));
                next_pid += 1;
            }
        }
        assert!(w.ended());
        for p in stays {
            assert!(
                seen.contains(&p),
                "seed {seed}: {p} was there for the whole walk and not visited"
            );
        }
    }
}

/// OLF1: the mark `job_kill` leaves for a creation that overlapped it: seen by the job and everything below it, by no other job, and not by a creation
/// that looked after the kill.
#[test]
fn a_kill_marks_the_jobs_below_it_for_the_creations_that_overlapped() {
    let jobs = Jobs::new();
    let a = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let below = jobs.create(a, Limits::UNLIMITED).unwrap();
    let other = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let heads: &JobHeads = jobs.heads();
    let before = heads.kills();
    assert_eq!(heads.killed_since(below, before), None);
    heads.note_kill(a, -7);
    assert_eq!(heads.killed_since(a, before), Some(-7));
    assert_eq!(heads.killed_since(below, before), Some(-7));
    assert_eq!(heads.killed_since(other, before), None);
    assert_eq!(heads.killed_since(JobId::ROOT, before), None);
    assert_eq!(heads.killed_since(a, heads.kills()), None);
}
