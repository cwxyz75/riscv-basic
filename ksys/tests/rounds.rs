//! The rounds of a `thread_spawn` with a large stack (`ksys::spawn_rounds`, T372), driven with a scripted machine: stale rounds without end are not refused,
//! the same stack keeps its tables, another is given back, and no RETRY is made up.
use ksys::{SpawnOps, TablePlan};

fn plan(start: u64, pages: u64) -> TablePlan {
    TablePlan {
        tpid: 2,
        job: kcore::job::JobId::ROOT,
        start,
        pages,
        done: pages,
        placed: None,
        gen: 0,
        geo: None,
        redo: 0,
        redo_at: 0,
    }
}

#[derive(Default)]
struct Script {
    stale_rounds: u32,
    /// What `fresh` answers, per call (the last one repeats).
    fresh: Vec<Option<(u64, u64)>>,
    onces: u32,
    plains: u32,
    undone: u32,
    once_at: Vec<u64>,
    undone_at: Vec<u64>,
    windows: u32,
    freshes: usize,
}

impl SpawnOps<&'static str> for Script {
    fn once(&mut self, p: &mut TablePlan) -> Result<&'static str, ksys::Stale> {
        self.onces += 1;
        self.once_at.push(p.start);
        if self.stale_rounds > 0 {
            self.stale_rounds -= 1;
            return Err(ksys::Stale);
        }
        Ok("spawned")
    }
    fn plain(&mut self) -> Result<&'static str, ksys::Stale> {
        self.plains += 1;
        if self.stale_rounds > 0 {
            self.stale_rounds -= 1;
            return Err(ksys::Stale);
        }
        Ok("spawned plain")
    }
    fn fresh(&mut self) -> Option<TablePlan> {
        let i = self.freshes.min(self.fresh.len() - 1);
        self.freshes += 1;
        self.fresh[i].map(|(s, p)| plan(s, p))
    }
    fn undo(&mut self, p: &mut TablePlan) {
        self.undone += 1;
        self.undone_at.push(p.start);
    }
    fn window(&mut self) {
        self.windows += 1;
    }
}

#[test]
fn a_spawn_stale_twenty_times_running_is_made_in_the_end_and_keeps_its_tables() {
    let mut s = Script {
        stale_rounds: 20,
        fresh: vec![Some((0x1000, 40_000))],
        ..Script::default()
    };
    let r = ksys::spawn_rounds(Some(plan(0x1000, 40_000)), &mut s);
    assert_eq!(r, "spawned");
    assert_eq!(
        (s.onces, s.windows, s.undone),
        (21, 20, 0),
        "the same stack: nothing given back"
    );
}

#[test]
fn another_stack_has_the_old_tables_given_back_and_a_record_without_one_is_spawned_plainly() {
    let mut s = Script {
        stale_rounds: 1,
        fresh: vec![Some((0x9000, 40_000))],
        ..Script::default()
    };
    assert_eq!(
        ksys::spawn_rounds(Some(plan(0x1000, 40_000)), &mut s),
        "spawned"
    );
    assert_eq!(
        (s.onces, s.undone),
        (2, 1),
        "the old stack's slices went back, the new one was spawned"
    );
    let mut s = Script {
        stale_rounds: 1,
        fresh: vec![None],
        ..Script::default()
    };
    assert_eq!(
        ksys::spawn_rounds(Some(plan(0x1000, 40_000)), &mut s),
        "spawned plain"
    );
    assert_eq!((s.onces, s.plains, s.undone), (1, 1, 1));
    // a plain spawn that finds the stack large is planned, then spawned
    let mut s = Script {
        stale_rounds: 1,
        fresh: vec![Some((0x1000, 40_000))],
        ..Script::default()
    };
    assert_eq!(ksys::spawn_rounds(None, &mut s), "spawned");
    assert_eq!((s.plains, s.onces, s.undone), (1, 1, 0));
}
