use super::*;
use crate::{
    provider::Provider,
    support::{Loopback, Reply},
};
use std::time::Duration;

fn remote(server: &Loopback) -> Arc<Remote> {
    let dir = tempfile::tempdir().unwrap();
    server.configure(dir.path());
    let provider = Provider::load(dir.path(), false).unwrap();
    provider.bound(provider.route()).unwrap().clone()
}

#[tokio::test]
async fn progress_uses_the_open_response_before_it_finishes() {
    let server = Loopback::start([Reply::Partial("A private summary that is still streaming.")]);
    let mut stream = remote(&server).start_compaction(None, vec!["one".into()]);
    tokio::time::timeout(Duration::from_secs(5), async {
        // A wait alone cannot reach 4% in this time.
        loop {
            match stream.recv().await {
                CompactOutput::Progress {
                    percent: 4..=98,
                    completed: 0,
                    total: 1,
                } => break,
                CompactOutput::Progress { percent: 0..=3, .. } => (),
                _ => panic!("expected a sample from the open response"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn metered_compaction_reserves_a_reply_before_every_part() {
    let server = Loopback::start([
        Reply::Complete("First summary"),
        Reply::Complete("Second summary"),
    ]);
    let meter = Meter::new(Some(2));
    let mut stream = remote(&server).start_metered_compaction(
        None,
        vec!["one".into(), "two".into()],
        Some(meter.clone()),
    );
    let mut finished_parts = 0;
    loop {
        match stream.recv().await {
            CompactOutput::Progress { completed, .. } => finished_parts = completed,
            CompactOutput::Finished(result) => {
                assert!(result.unwrap_err().contains("no model request"));
                break;
            }
        }
    }
    assert_eq!(finished_parts, 1);
    assert_eq!(server.request_count(), 1);
    assert_eq!(meter.final_stats().requests, 1);
    assert_eq!(meter.remaining(), Some(1));
}
