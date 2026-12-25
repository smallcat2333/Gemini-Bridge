use std::path::Path;

#[test]
fn build_and_verify_current_worktree_binary() {
    let bin = env!("CARGO_BIN_EXE_gemini-bridge");
    assert!(Path::new(bin).exists(), "compiled binary must exist: {bin}");
    let bytes = std::fs::read(bin).expect("read compiled binary");
    // Verify embedded console.html from Feat_261225_3 is present in this binary
    let needle = b"pg-attach-btn";
    assert!(
        bytes.windows(needle.len()).any(|w| w == needle),
        "compiled binary {bin} does not contain Feat_261225_3 markers"
    );
}
