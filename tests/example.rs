//! The example in `examples/` passes validation with the schemas built into the binary.

use std::process::Command;

#[test]
fn example_repository_is_valid() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/examples");
    let output = Command::new(env!("CARGO_BIN_EXE_datalensctl"))
        .args(["--root", root, "validate"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "Validated 2 objects\n");
}
