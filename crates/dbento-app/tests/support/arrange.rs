//! Lands the jobs that place a store's arriving rows, on the test's own thread.
use dbento_app::results::{Arrange, ResultStore};

/// Lands `job`, then every job the rows that arrived meanwhile need; says how many ran.
pub fn land(s: &mut ResultStore, job: Option<Arrange>) -> usize {
    let mut job = job;
    let mut ran = 0;
    while let Some(next) = job {
        s.land(next.run().expect("nothing stopped it"));
        job = s.arrange();
        ran += 1;
    }
    ran
}
/// Places and searches every row that waits; says how many jobs ran.
pub fn catch_up(s: &mut ResultStore) -> usize {
    let job = s.arrange();
    land(s, job)
}
