//! OQ7 (OD465, OD467; audit findings 1 and 2): the commit and repair order of `unixd`'s record, as a model checked over every interleaving of a few committers, each killed at
//! every step it can be killed at.
//!
//! The model is the protocol of `proto::unixrec`: the server **parks** a commit's message at the back of `R`'s queue, raises its version and flips the change bit as one act (it
//! never reads the queue); a claimant, once granted at the server's version `V`, **trims** (takes messages off the front one at a time, with the rule `trim_takes`), then commits; a holder
//! killed before a step does not make it, and the claim passes to the next. A reader peeks the queue and takes the **last** message, which is a whole state (`ver`, body and handle of one
//! commit).
//!
//! Checked after every step: the queue's versions rise and its last is the server's version (the newest state is never taken out and never hidden), a reader gets that state whole (its
//! body and its handle are the version's own), the queue never holds more than two messages when a claim is granted, and the change bit has flipped exactly as often as the server
//! committed (a killed committer cannot lose a flip: it is the server's). Negative controls: a trim that takes the claim's own version, a reader that takes the front message, and a
//! reader that pairs the server's version with the front message's handle each fail somewhere.
use proto::unixrec::trim_takes;

/// One parked message: the state of a commit, whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Msg {
    ver: u64,
    body: u64,
    handle: u64,
}

#[derive(Clone, Debug)]
struct World {
    ver: u64,
    queue: Vec<Msg>,
    /// Commits the server accepted, and bit flips it made.
    commits: u64,
    flips: u64,
}

#[derive(Clone, Copy)]
struct Rules {
    /// The trim rule: whether the front message (its version) is taken at a claim granted at the second.
    trim: fn(u64, u64) -> bool,
}

fn wrong_trim(front: u64, claim: u64) -> bool {
    front <= claim
}

impl World {
    fn new() -> World {
        let m = Msg {
            ver: 1,
            body: 1,
            handle: 1,
        };
        World {
            ver: 1,
            queue: vec![m],
            commits: 0,
            flips: 0,
        }
    }

    /// The server's commit: park, raise, flip: one act.
    fn commit(&mut self) {
        self.ver += 1;
        self.queue.push(Msg {
            ver: self.ver,
            body: self.ver,
            handle: self.ver,
        });
        self.commits += 1;
        self.flips += 1;
    }
}

/// What a reader makes of the queue: the last message.
fn read_last(w: &World) -> Msg {
    *w.queue.last().unwrap()
}

/// A reader that takes the front message (the older state, after a committer died with the old one still queued).
fn read_front(w: &World) -> Msg {
    w.queue[0]
}

/// A reader that asks the server for the version and takes the handle from the front message (the two places OD467 (a) closed): body of one version, handle of another.
fn read_two_places(w: &World) -> Msg {
    Msg {
        ver: w.ver,
        body: w.ver,
        handle: w.queue[0].handle,
    }
}

/// The invariants that hold at every instant. `Err` names the one that does not.
fn check(w: &World, reader: fn(&World) -> Msg) -> Result<(), String> {
    if !w.queue.windows(2).all(|p| p[0].ver < p[1].ver) {
        return Err(format!("versions do not rise: {:?}", w.queue));
    }
    if w.queue.last().map(|m| m.ver) != Some(w.ver) {
        return Err(format!(
            "the newest state is not last (server at {}): {:?}",
            w.ver, w.queue
        ));
    }
    let m = reader(w);
    if m.ver != w.ver || m.body != m.ver || m.handle != m.ver {
        return Err(format!(
            "a reader got {m:?}, not the whole state of version {}",
            w.ver
        ));
    }
    if w.flips != w.commits {
        return Err(format!("{} flips for {} commits", w.flips, w.commits));
    }
    Ok(())
}

/// Run `actors` claimants in turn, the i-th killed before its step `kills[i]` (a step is one take of the trim, then the commit; `usize::MAX`: never killed), checking after every
/// step. `Err` is the first violation.
fn run(rules: Rules, reader: fn(&World) -> Msg, kills: &[usize]) -> Result<(), String> {
    let mut w = World::new();
    check(&w, reader)?;
    for (i, &kill) in kills.iter().enumerate() {
        let granted_at = w.ver;
        let mut step = 0;
        // the trim
        while !w.queue.is_empty() && (rules.trim)(w.queue[0].ver, granted_at) {
            if step == kill {
                break;
            }
            w.queue.remove(0);
            step += 1;
            check(&w, reader).map_err(|e| format!("actor {i} after trim step {step}: {e}"))?;
        }
        if step == kill {
            continue; // killed in the trim
        }
        if w.queue.len() > 2 {
            return Err(format!("actor {i}: a trim left {} messages", w.queue.len()));
        }
        // the commit (the last step)
        w.commit();
        check(&w, reader).map_err(|e| format!("actor {i} after its commit: {e}"))?;
    }
    Ok(())
}

/// Every choice of kill points for `n` actors, from 0 (killed before its first step) to `max` steps and one that is never killed.
fn all_kills(n: usize, max: usize) -> Vec<Vec<usize>> {
    let mut out = vec![vec![]];
    for _ in 0..n {
        let mut next = Vec::new();
        for k in &out {
            for at in (0..=max).chain([usize::MAX]) {
                let mut v = k.clone();
                v.push(at);
                next.push(v);
            }
        }
        out = next;
    }
    out
}

const RULES: Rules = Rules { trim: trim_takes };

#[test]
fn the_newest_state_is_always_last_and_whole_whoever_is_killed_when() {
    let mut runs = 0;
    for kills in all_kills(5, 3) {
        run(RULES, read_last, &kills).unwrap_or_else(|e| panic!("{kills:?}: {e}"));
        runs += 1;
    }
    assert_eq!(runs, 5usize.pow(5));
}

/// A committer killed after `Commit` (its next step would have been nothing) leaves old and new queued; the next claim's trim takes the old out and the queue is the newest alone.
#[test]
fn a_dead_committers_leftover_is_taken_out_by_the_next_claim() {
    let mut w = World::new();
    w.commit(); // (killed after: nothing else of its)
    assert_eq!(w.queue.len(), 2);
    assert_eq!(read_last(&w).ver, 2);
    let granted_at = w.ver;
    while (RULES.trim)(w.queue[0].ver, granted_at) {
        w.queue.remove(0);
    }
    assert_eq!(w.queue, vec![read_last(&w)]);
    assert_eq!(w.queue[0].ver, 2);
}

/// Negative control: a trim that takes the claim's own version (`<=`) empties the queue of the newest state: some interleaving fails.
#[test]
fn control_a_trim_that_takes_the_claims_own_version_loses_the_state() {
    let bad = Rules { trim: wrong_trim };
    let failed = all_kills(3, 3)
        .iter()
        .any(|k| run(bad, read_last, k).is_err());
    assert!(
        failed,
        "the check must see a trim that takes the newest state"
    );
}

/// Negative control: a reader that takes the front message reads the older state when a committer died after its commit (the stale read of the audit's finding 2).
#[test]
fn control_a_reader_of_the_front_message_sees_the_older_state() {
    let failed = all_kills(3, 3)
        .iter()
        .any(|k| run(RULES, read_front, k).is_err());
    assert!(
        failed,
        "the check must see a front reader read an older state"
    );
}

/// Negative control: a reader that pairs the server's version with the front message's handle (two places, OD467 (a)) tears.
#[test]
fn control_a_reader_of_two_places_pairs_a_body_with_another_versions_handle() {
    let failed = all_kills(3, 3)
        .iter()
        .any(|k| run(RULES, read_two_places, k).is_err());
    assert!(failed, "the check must see a torn read");
}

/// Negative control: a flip that is the holder's step (made after the commit, lost when it is killed) is a flip fewer than commits.
#[test]
fn control_a_flip_that_is_the_holders_is_lost_with_it() {
    let mut w = World::new();
    w.ver += 1;
    w.queue.push(Msg {
        ver: 2,
        body: 2,
        handle: 2,
    });
    w.commits += 1; // the commit, and the holder is killed before its flip
    assert!(check(&w, read_last).is_err());
}
