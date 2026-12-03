//! FORMAT.md says what the measured client does with the proxy environment variables.
#[test]
fn format_md_says_the_environment_proxy_is_never_used() {
    let raw = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../dbento-workspace/FORMAT.md"
    ))
    .unwrap();
    // Hard wrapping moves line breaks anywhere, so words are compared with single spaces.
    let text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        !text.contains("`HTTPS_PROXY` is not applied to a tunnelled connection"),
        "the old sentence is gone"
    );
    assert!(
        text.contains("`HTTPS_PROXY`, `HTTP_PROXY` and `ALL_PROXY` are never used"),
        "the new sentence is there"
    );
}
