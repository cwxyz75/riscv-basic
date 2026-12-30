//! The clock page under loom: a reader never mixes two generations. `RUSTFLAGS="--cfg loom" cargo test -p clockmodel --release --test page_loom`.
#![cfg(loom)]

use clockmodel::page::{Page, Params};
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
                // (two writes: the second goes into the copy the reader may be in)
                page.write(params(2));
                page.write(params(3));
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
        assert_eq!(page.try_read(), Some(params(3)));
    });
}
