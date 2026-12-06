use super::*;

#[test]
fn logging_initializes_without_a_file() {
    assert!(init_logging(None).is_ok());
}
