use std::path::Path;

#[test]
fn each_state_dir_is_new_empty_and_under_the_base() {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let a = dbento_testkit::fresh_state_dir(base);
    let b = dbento_testkit::fresh_state_dir(base);
    assert_ne!(a, b);
    for d in [&a, &b] {
        assert!(d.starts_with(base), "{}", d.display());
        assert!(d.is_dir(), "{}", d.display());
        assert_eq!(std::fs::read_dir(d).unwrap().count(), 0);
    }
}
