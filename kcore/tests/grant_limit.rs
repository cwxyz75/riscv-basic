//! STR2: a file VMO whose growth a pager allows has a **limit** (`FileRec::limit`, `Vmos::attach_grants`, `grant_raise`, `grant_revoke`), and a stream write that ends past it does not
//! happen: the section answers `NeedGrant` with the range to ask for, before anything is charged or grown (`file_write_step`). The checks, against a reference of `(content, limit)`:
//!
//! * a write inside the limit is made; one that ends past it answers `NeedGrant` and names `[limit, end of the whole write)` rounded up to a page, changing nothing (the content, the bytes and the size are as they were);
//! * after the pager refused (`FileAt::deny_grant`) the write takes the bytes the limit holds and is short, and answers `NeedGrant` again only if not one byte fits;
//! * `grant_raise` takes `offset <= limit` (an offset above it is refused: a grant never covers a gap) and raises the limit to cover `offset + length`; `grant_revoke` lowers it to the offset,
//!   never below the content size rounded up to a page, and never raises it; `vmo_set_content_size` raises it with the size (the server asks nobody);
//! * the invariant ST4 after every operation of 300 seeded random ones: `content <= limit`, the limit a whole number of pages.
//!
//! Mutation check (run by hand, result in the PR): let `write_prepare` ignore the limit: the model's first write past it fails the test.
mod common;
use common::{FakeMem, Rng, SEEDS};
use kcore::aspace::{FileAt, Put, VmoError, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::object::ObjId;
use kcore::Mm;

const PAGE: u64 = 4096;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    id: VmoRef,
}

impl W {
    /// A resizable file VMO of `pages` pages with content size `content`, whose growth pager 1 allows.
    fn new(pages: u64, content: u64) -> W {
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut vmos = Vmos::new();
        vmos.reserve_one().unwrap();
        let id = vmos
            .create_in(&mut jobs, pages, job, vmos.host_uids(1))
            .unwrap();
        vmos.set_resizable(id.id);
        let mut w = W {
            mm: Mm {
                db: FrameDb::new(4000, 60_000),
                mem: FakeMem::default(),
            },
            vmos,
            jobs,
            id,
        };
        w.set_size(content).unwrap();
        w.vmos
            .attach_grants(w.id.id, (1, ObjId::NONE), (77, &mut 1))
            .unwrap();
        w
    }
    fn set_size(&mut self, bytes: u64) -> Result<(), VmoError> {
        let mut at = FileAt::NEW;
        loop {
            if self.vmos.set_content_size_step(
                &mut self.mm,
                &mut self.jobs,
                self.id.id,
                bytes,
                7,
                &mut at,
            )? {
                return Ok(());
            }
        }
    }
    /// One write, with what the section says: `Ok((n, at))`, or `Err(NeedGrant)` and the range it asks for.
    fn write(
        &mut self,
        off: Option<u64>,
        data: &[u8],
        more: u64,
        at: &mut FileAt,
    ) -> Result<(usize, u64), VmoError> {
        loop {
            if let Some(x) = self.vmos.file_write_step(
                &mut self.mm,
                &mut self.jobs,
                self.id.id,
                Put {
                    off,
                    data,
                    now: 9,
                    more,
                },
                at,
            )? {
                return Ok(x);
            }
        }
    }
    fn content(&self) -> u64 {
        self.vmos.file_content(self.id.id).unwrap().0
    }
    fn limit(&self) -> u64 {
        self.vmos.file_limit(self.id.id).unwrap()
    }
    fn pages(&self) -> u64 {
        self.vmos.pages(self.id.id).unwrap()
    }
}

/// A write of a client of the file's server (STR20: a stream made from a File): the grants bind it. `FileAt::NEW` is the server's own side, which asks nobody and raises the limit.
fn client() -> FileAt {
    let mut at = FileAt::NEW;
    at.set_view(true);
    at
}

fn up(n: u64) -> u64 {
    n.div_ceil(PAGE) * PAGE
}

#[test]
fn a_file_with_no_pager_has_no_limit() {
    let mut w = W::new(1, 10);
    // (a second VMO: no pager named, so a write is never asked of anyone)
    w.vmos.reserve_one().unwrap();
    let job = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let other = w
        .vmos
        .create_in(&mut w.jobs, 1, job, w.vmos.host_uids(1))
        .unwrap();
    w.vmos.set_resizable(other.id);
    let mut at = FileAt::NEW;
    while !w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, other.id, 0, 1, &mut at)
        .unwrap()
    {}
    assert_eq!(w.vmos.file_limit(other.id), Some(u64::MAX));
    assert_eq!(w.vmos.granter_of(other.id), None);
    let mut at = FileAt::NEW;
    let r = w
        .vmos
        .file_write_step(
            &mut w.mm,
            &mut w.jobs,
            other.id,
            Put {
                off: None,
                data: &[1; 3000],
                now: 2,
                more: 0,
            },
            &mut at,
        )
        .unwrap();
    assert_eq!(r, Some((3000, 0)));
}

#[test]
fn attaching_gives_the_limit_the_content_rounded_up_to_a_page() {
    let w = W::new(4, 5000);
    assert_eq!(w.limit(), 2 * PAGE);
    assert_eq!(w.vmos.granter_of(w.id.id), Some((1, 77, None)));
    let w = W::new(4, 0);
    assert_eq!(w.limit(), 0);
    let w = W::new(4, PAGE);
    assert_eq!(w.limit(), PAGE);
}

#[test]
fn a_second_attach_is_refused_and_every_vmo_has_a_content_size_to_attach_over() {
    let mut w = W::new(2, 10);
    assert_eq!(
        w.vmos.attach_grants(w.id.id, (2, ObjId::NONE), (1, &mut 1)),
        Err(VmoError::Granted)
    );
    // (STR18: a VMO nobody ever gave a content size has one, its length, and attaches: the file's record is made by the attach)
    w.vmos.reserve_one().unwrap();
    let job = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let bare = w
        .vmos
        .create_in(&mut w.jobs, 1, job, w.vmos.host_uids(1))
        .unwrap();
    w.vmos.set_resizable(bare.id);
    assert!(!w.vmos.has_file(bare.id));
    assert_eq!(
        w.vmos.attach_grants(bare.id, (1, ObjId::NONE), (1, &mut 1)),
        Ok(())
    );
    assert!(w.vmos.has_file(bare.id));
    assert_eq!(w.vmos.file_limit(bare.id), Some(PAGE));
}

#[test]
fn a_write_inside_the_limit_asks_nobody_and_one_past_it_asks_for_the_rest_of_the_whole_write() {
    let mut w = W::new(8, 100);
    assert_eq!(w.limit(), PAGE);
    // (inside: 100 + 900 bytes end at 1000, below the limit)
    let mut at = client();
    assert_eq!(w.write(None, &[5; 900], 0, &mut at), Ok((900, 100)));
    // (past: an append of 5000 bytes of which 3000 come later: the request is for [limit, 1000 + 5000 + 3000))
    let (content, size) = (w.content(), w.pages());
    let mut at = client();
    assert_eq!(
        w.write(None, &[6; 5000], 3000, &mut at),
        Err(VmoError::NeedGrant)
    );
    assert_eq!(at.grant_need(), (PAGE, up(1000 + 5000 + 3000)));
    assert_eq!(
        (w.content(), w.pages(), w.limit()),
        (content, size, PAGE),
        "a refused section changes nothing"
    );
    // (the grant covers it all: the same call goes through)
    assert_eq!(
        w.vmos.grant_raise(w.id.id, 1, PAGE, 3 * PAGE),
        Ok((PAGE, 4 * PAGE))
    );
    assert_eq!(w.write(None, &[6; 5000], 3000, &mut at), Ok((5000, 1000)));
    assert_eq!(w.content(), 6000);
}

/// STR20 (item 8): the server's own side (a stream made from a VMO handle: `FileAt::NEW`) asks nobody and raises the limit with what it writes; the same write from a client's side (a File) asks for the rest.
/// The negative control is the client half: were the limit not raised, or the client let through, one of the two asserts fails.
#[test]
fn the_servers_own_write_asks_nobody_and_raises_the_limit() {
    let mut w = W::new(8, 100);
    assert_eq!(w.limit(), PAGE);
    // the client's append of 6000 bytes is refused at the limit
    let mut at = client();
    assert_eq!(
        w.write(None, &[1; 6000], 0, &mut at),
        Err(VmoError::NeedGrant)
    );
    // the server's own goes through, and the limit follows it up to the page the content ends in
    let mut at = FileAt::NEW;
    assert_eq!(w.write(None, &[2; 6000], 0, &mut at), Ok((6000, 100)));
    assert_eq!(w.content(), 6100);
    assert_eq!(w.limit(), up(6100), "the limit rose with the write");
    // so a client's write inside the new limit asks nobody
    let mut at = client();
    assert_eq!(w.write(None, &[3; 500], 0, &mut at), Ok((500, 6100)));
}

#[test]
fn a_refused_write_takes_what_the_limit_holds_and_asks_no_more() {
    let mut w = W::new(8, 100);
    let mut at = client();
    // (an append of 6000 from 100: the limit is 4096)
    assert_eq!(
        w.write(None, &[9; 6000], 0, &mut at),
        Err(VmoError::NeedGrant)
    );
    at.deny_grant();
    assert_eq!(
        w.write(None, &[9; 6000], 0, &mut at),
        Ok((PAGE as usize - 100, 100))
    );
    assert_eq!(w.content(), PAGE);
    // (the next chunk finds not one byte that fits: the call's status is the pager's)
    let mut at = client();
    at.deny_grant();
    assert_eq!(
        w.write(None, &[9; 10], 0, &mut at),
        Err(VmoError::NeedGrant)
    );
}

#[test]
fn a_grant_never_covers_a_gap_and_a_revoke_never_goes_below_the_content() {
    let mut w = W::new(8, 100);
    assert_eq!(
        w.vmos.grant_raise(w.id.id, 1, 3 * PAGE, PAGE),
        Err(VmoError::NotSuppliable)
    );
    assert_eq!(w.limit(), PAGE);
    assert_eq!(
        w.vmos.grant_raise(w.id.id, 2, PAGE, PAGE),
        Err(VmoError::Granted)
    );
    assert_eq!(
        w.vmos.grant_raise(w.id.id, 1, PAGE, 5 * PAGE),
        Ok((PAGE, 6 * PAGE))
    );
    // (a grant inside the limit changes nothing)
    assert_eq!(
        w.vmos.grant_raise(w.id.id, 1, 0, PAGE),
        Ok((6 * PAGE, 6 * PAGE))
    );
    // (a revoke whose range does not reach the limit would leave a hole: refused, nothing changed)
    assert_eq!(
        w.vmos.grant_revoke(w.id.id, 1, (2 * PAGE, PAGE)),
        Err(VmoError::OutOfRange)
    );
    assert_eq!(w.limit(), 6 * PAGE);
    // (revoke to 2 pages: the unused grant goes back; below the content it cannot go)
    assert_eq!(
        w.vmos.grant_revoke(w.id.id, 1, (2 * PAGE, 4 * PAGE)),
        Ok((6 * PAGE, 2 * PAGE))
    );
    assert_eq!(
        w.vmos.grant_revoke(w.id.id, 1, (0, 2 * PAGE)),
        Ok((2 * PAGE, PAGE))
    );
    assert_eq!(w.limit(), PAGE, "content 100 is in the first page");
    // (a revoke never raises)
    assert_eq!(
        w.vmos.grant_revoke(w.id.id, 1, (5 * PAGE, PAGE)),
        Ok((PAGE, PAGE))
    );
    // (a revoke then a grant leaves no gap: the grant must start at or below what is left)
    assert_eq!(
        w.vmos.grant_raise(w.id.id, 1, PAGE, PAGE),
        Ok((PAGE, 2 * PAGE))
    );
    assert_eq!(
        w.vmos.grant_revoke(w.id.id, 1, (PAGE, PAGE)),
        Ok((2 * PAGE, PAGE))
    );
    assert_eq!(
        w.vmos.grant_raise(w.id.id, 1, 2 * PAGE, PAGE),
        Err(VmoError::NotSuppliable)
    );
}

#[test]
fn the_servers_own_size_raises_the_limit_with_it() {
    let mut w = W::new(8, 100);
    w.set_size(3 * PAGE + 1).unwrap();
    assert_eq!(w.limit(), 4 * PAGE);
    // (a shrink leaves the grant, which the server takes back)
    w.set_size(10).unwrap();
    assert_eq!(w.limit(), 4 * PAGE);
    assert_eq!(
        w.vmos.grant_revoke(w.id.id, 1, (0, 4 * PAGE)),
        Ok((4 * PAGE, PAGE))
    );
}

/// The reference: the content size and the limit.
struct Model {
    content: u64,
    limit: u64,
}

fn run(seed: u64) {
    let mut rng = Rng::new(seed);
    let first = rng.below(3 * PAGE);
    let mut w = W::new(4, first);
    let mut m = Model {
        content: first,
        limit: up(first),
    };
    for step in 0..300 {
        let ctx = format!("seed {seed} step {step}");
        match rng.below(6) {
            0..=2 => {
                // (a write, at an offset or an append, with a rest of the whole write coming after)
                let n = 1 + rng.below(6000) as usize;
                let more = rng.below(9000);
                let off = if rng.below(2) == 0 {
                    None
                } else {
                    Some(rng.below(m.content + 9000))
                };
                let data: Vec<u8> = (0..n).map(|_| 1 + rng.below(255) as u8).collect();
                let start = off.unwrap_or(m.content);
                let end = start + n as u64;
                let mut at = client();
                let r = w.write(off, &data, more, &mut at);
                if end <= m.limit {
                    assert_eq!(r, Ok((n, start)), "{ctx}: a write inside the limit");
                    m.content = m.content.max(end);
                } else {
                    assert_eq!(r, Err(VmoError::NeedGrant), "{ctx}: a write past the limit");
                    assert_eq!(
                        at.grant_need(),
                        (m.limit, up(end + more)),
                        "{ctx}: the range"
                    );
                    assert_eq!(w.content(), m.content, "{ctx}: nothing changed");
                    // (half of them: the pager refuses, and the write takes what fits)
                    if rng.below(2) == 0 {
                        at.deny_grant();
                        let r = w.write(off, &data, more, &mut at);
                        if start < m.limit {
                            let fit = (m.limit - start) as usize;
                            assert_eq!(r, Ok((fit, start)), "{ctx}: the part that fits");
                            m.content = m.content.max(m.limit);
                        } else {
                            assert_eq!(r, Err(VmoError::NeedGrant), "{ctx}: none fits");
                        }
                    }
                }
            }
            3 => {
                let offset = rng.below(m.limit + 2 * PAGE) / PAGE * PAGE;
                let len = (1 + rng.below(5)) * PAGE;
                let r = w.vmos.grant_raise(w.id.id, 1, offset, len);
                if offset > m.limit {
                    assert_eq!(r, Err(VmoError::NotSuppliable), "{ctx}: a gap");
                } else {
                    let old = m.limit;
                    m.limit = m.limit.max(offset + len);
                    assert_eq!(r, Ok((old, m.limit)), "{ctx}: grant");
                }
            }
            4 => {
                let offset = rng.below(m.limit + PAGE) / PAGE * PAGE;
                let len = (1 + rng.below(5)) * PAGE;
                let old = m.limit;
                let r = w.vmos.grant_revoke(w.id.id, 1, (offset, len));
                if offset + len < m.limit {
                    assert_eq!(r, Err(VmoError::OutOfRange), "{ctx}: a hole");
                } else {
                    m.limit = m.limit.min(offset.max(up(m.content)));
                    assert_eq!(r, Ok((old, m.limit)), "{ctx}: revoke");
                }
            }
            _ => {
                let to = rng.below(m.limit + 3 * PAGE);
                w.set_size(to).unwrap();
                m.content = to;
                m.limit = m.limit.max(up(to));
            }
        }
        assert_eq!(w.content(), m.content, "{ctx}: the content size");
        assert_eq!(w.limit(), m.limit, "{ctx}: the limit");
        assert!(w.content() <= w.limit(), "{ctx}: ST4, content <= limit");
        assert_eq!(w.limit() % PAGE, 0, "{ctx}: whole pages");
    }
}

#[test]
fn the_limit_follows_the_reference_and_content_never_passes_it() {
    for seed in 0..SEEDS {
        run(seed);
    }
}

#[test]
fn with_a_granter_a_write_into_a_reserve_vmo_commits_inside_the_grant_and_without_one_it_does_not()
{
    // (STR18, items 2 and 11: a stream made when the file had a granter (`granted`) writes inside the grant and commits the pages it covers, charged to the VMO's creator whose server allowed it; a stream
    // made without COMMIT when there was none, and that attaches no granter of its own, is refused `NotCommitted`; a write past the grant asks the pager)
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let id = vmos
        .create_with(&mut jobs, 8, job, true, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(id.id);
    let mut w = W {
        mm: Mm {
            db: FrameDb::new(4000, 60_000),
            mem: FakeMem::default(),
        },
        vmos,
        jobs,
        id,
    };
    w.set_size(0).unwrap();
    let mut at = client();
    at.set_rights(false, false);
    assert_eq!(
        w.write(Some(0), &[1u8; 100], 0, &mut at),
        Err(VmoError::NotCommitted),
        "no granter, no COMMIT"
    );
    w.vmos
        .attach_grants(w.id.id, (1, ObjId::NONE), (77, &mut 1))
        .unwrap();
    w.vmos.grant_raise(w.id.id, 1, 0, 2 * PAGE).unwrap();
    // (a stream made before the granter existed does not become one that commits)
    let mut at = client();
    at.set_rights(false, false);
    assert_eq!(
        w.write(Some(0), &[1u8; 100], 0, &mut at),
        Err(VmoError::NotCommitted)
    );
    // (one made after: `granted`)
    assert!(w.vmos.file_has_granter(w.id.id));
    let mut at = client();
    at.set_rights(true, false);
    assert_eq!(w.write(Some(0), &[1u8; 100], 0, &mut at), Ok((100, 0)));
    assert_eq!(w.vmos.committed_pages(w.id.id), Some(1));
    // (past the grant it asks, and nothing is committed or grown by the asking)
    let mut at = client();
    at.set_rights(true, false);
    assert_eq!(
        w.write(Some(0), &vec![1u8; 5 * PAGE as usize], 0, &mut at),
        Err(VmoError::NeedGrant)
    );
    assert_eq!(w.vmos.committed_pages(w.id.id), Some(1));
}
