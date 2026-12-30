//! The clock page under loom: a reader never mixes two generations. `RUSTFLAGS="--cfg loom" cargo test -p clockmodel --release --test page_loom`.
#![cfg(loom)]

use clockmodel::page::{Last, Page, Params};
use loom::sync::Arc;
use loom::thread;

fn params(g: u64) -> Params {
    Params {
        generation: g,
        offset: 1000 * g as i64,
        ppb: g as i64,
    }
}

#[test]
fn a_reader_never_mixes_two_generations() {
    // (three preemptions: enough for a reader to start between any two of a writer's stores, and the run takes seconds)
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(3);
    model.check(|| {
        let page = Arc::new(Page::new());
        page.write(params(1));
        let writer = {
            let page = page.clone();
            thread::spawn(move || {
                page.write(params(2));
            })
        };
        let mut last = 0;
        for _ in 0..2 {
            if let Some(p) = page.try_read() {
                assert_eq!(p, params(p.generation), "fields of two generations");
                assert!(
                    p.generation >= last,
                    "an older generation after a newer one"
                );
                last = p.generation;
            }
        }
        writer.join().unwrap();
        assert_eq!(page.try_read(), Some(params(2)));
    });
}

#[test]
fn the_kept_reading_never_goes_back() {
    let mut model = loom::model::Builder::new();
    model.preemption_bound = Some(3);
    model.check(|| {
        let last = Arc::new(Last::new());
        last.keep(2, params(1));
        // two threads that read the page at different times keep what they read, in either order
        let keepers: Vec<_> = [(4, params(2)), (6, params(3))]
            .into_iter()
            .map(|(seq, p)| {
                let last = last.clone();
                thread::spawn(move || last.keep(seq, p))
            })
            .collect();
        let seen = last.get();
        assert_eq!(seen, params(seen.generation), "fields of two generations");
        let next = last.get();
        assert!(
            next.generation >= seen.generation,
            "an older reading: {seen:?} {next:?}"
        );
        for k in keepers {
            k.join().unwrap();
        }
    });
}
