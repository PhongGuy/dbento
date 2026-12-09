//! `run_cases!` runs many large cases on a debug test thread's 2 MiB stack.
use crate::support::ai_ms::run_cases;

// Each case holds a buffer across an await, so its future is as large as a real case's, and
// enough of them that holding them all in one frame or future overflows the stack.
async fn large_case(_: &()) {
    let buf = std::hint::black_box([7u8; 64 * 1024]);
    tokio::task::yield_now().await;
    assert_eq!(
        std::hint::black_box(&buf)[0],
        7,
        "the buffer survives the await"
    );
}

async fn forty_large_cases() {
    run_cases!(&();
        large_case, large_case, large_case, large_case, large_case,
        large_case, large_case, large_case, large_case, large_case,
        large_case, large_case, large_case, large_case, large_case,
        large_case, large_case, large_case, large_case, large_case,
        large_case, large_case, large_case, large_case, large_case,
        large_case, large_case, large_case, large_case, large_case,
        large_case, large_case, large_case, large_case, large_case,
        large_case, large_case, large_case, large_case, large_case,
    );
}

#[test]
fn many_large_cases_fit_a_two_mib_test_thread() {
    let worker = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a current-thread runtime")
                .block_on(forty_large_cases());
        })
        .expect("a 2 MiB thread");
    assert!(worker.join().is_ok(), "the cases ran to the end");
}
