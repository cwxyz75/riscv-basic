//! A handler's record, written over in part by what runs on top of it, is not believed; and one that is there is believed at every
//! moment at which a handler could look.

use waitcore::record::*;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// The words a record might hold: many are zero, or small, or the same as one another.
    fn word(&mut self) -> u64 {
        match self.next() % 5 {
            0 => 0,
            1 => self.next() % 4,
            2 => 0x0000_0040_0010_0000,
            _ => self.next(),
        }
    }

    fn record(&mut self, at: u64, id: u64, fault: Fault) -> [u64; WORDS] {
        let mut r = [0; WORDS];
        for w in &mut r {
            *w = self.word();
        }
        (r[MAGIC], r[ID]) = (RECORD, id);
        r[CHECK] = check(at, &r, fault);
        r
    }
}

/// Write over any of a record's words, as the frames on top of it do: with zeros, one value over and over, what an older record
/// said, or anything. A run of hits that change nothing apart, what is left is not believed.
fn partial_overwrites(fault: Fault) -> Result<(), String> {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    for round in 0..400_000 {
        let (at, id) = (0x1000 + 8 * (random.next() % 64), 7 << 35 | 1);
        let record = random.record(at, id, fault);
        let older_at = if round % 2 == 0 { at } else { at + 192 };
        let older = random.record(older_at, id, fault);
        let repeated = random.word();
        let source = random.next() % 4;
        let hits = match random.next() % 3 {
            0 => 1,
            1 => 1 + random.next() % 4,
            _ => 1 + random.next() % WORDS as u64,
        };
        let mut memory = record;
        for _ in 0..hits {
            let i = (random.next() % WORDS as u64) as usize;
            memory[i] = match source {
                0 => 0,
                1 => repeated,
                2 => older[i],
                _ => random.word(),
            };
        }
        if memory != record && believed(at, id, &memory, fault) {
            return Err(format!("round {round}: a record written over is believed"));
        }
        // (the same words somewhere else are no record there)
        if believed(at + 8, id, &record, fault) {
            return Err(format!(
                "round {round}: a record is believed where it does not lie"
            ));
        }
    }
    Ok(())
}

/// Change a record that is there, and look at it at every moment at which a handler could.
fn changes(fault: Fault) -> Result<(), String> {
    let mut random = Random(0x2545_f491_4f6c_dd1d);
    for round in 0..50_000 {
        let (at, id) = (0x1000 + 8 * (random.next() % 64), 3 << 35 | 2);
        let old = random.record(at, id, fault);
        let mut new = old;
        for _ in 0..1 + random.next() % 12 {
            new[2 + (random.next() % (CHECK as u64 - 2)) as usize] = random.word();
        }
        let mut memory = old;
        let mut excluded = false;
        let mut seen = Ok(());
        update(at, &old, &new, fault, |step| {
            match step {
                Step::Off => excluded = true,
                Step::On => excluded = false,
                Step::Store(i, w) => memory[i] = w,
            }
            if !excluded && !believed(at, id, &memory, fault) {
                seen = Err(format!(
                    "round {round}: a record that is there is not believed"
                ));
            }
        });
        seen?;
        if !believed(at, id, &memory, fault) || memory[..CHECK] != new[..CHECK] {
            return Err(format!("round {round}: changed wrong"));
        }
    }
    Ok(())
}

#[test]
fn a_record_is_believed_whole_or_not_at_all() {
    partial_overwrites(Fault::None).unwrap();
    changes(Fault::None).unwrap();
}

#[test]
fn each_planted_fault_is_caught() {
    for fault in [Fault::TwoWords, Fault::NoAddress, Fault::SkipsAWord] {
        match partial_overwrites(fault) {
            Err(e) => println!("{fault:?}: {e}"),
            Ok(()) => panic!("{fault:?}: not caught"),
        }
    }
    let e = changes(Fault::Unexcluded).expect_err("Unexcluded: not caught");
    println!("Unexcluded: {e}");
}
