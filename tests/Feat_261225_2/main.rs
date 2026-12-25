use serde_json::Value;
use std::fs;
use std::path::PathBuf;

#[test]
fn ac1_pi_config_has_no_box_leak() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src = fs::read_to_string(repo_root.join("src/web/pi_config.rs")).expect("read pi_config.rs");
    assert!(
        !src.contains("Box::leak"),
        "AC1 violation: src/web/pi_config.rs must not contain Box::leak"
    );
}

#[test]
fn ac3_and_ac6_tauri_high_dpi_min_height() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let raw = fs::read_to_string(repo_root.join("harness/src-tauri/tauri.conf.json"))
        .expect("read tauri.conf.json");
    let conf: Value = serde_json::from_str(&raw).expect("parse tauri.conf.json");
    let min_height = conf["app"]["windows"][0]["minHeight"]
        .as_u64()
        .expect("window minHeight");
    assert!(
        min_height <= 480,
        "High-DPI guard: tauri.conf.json minHeight should be <= 480, got {min_height}"
    );
}

#[test]
fn ac2_ac4_ac5_ui_required_controls_present() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let html = fs::read_to_string(repo_root.join("harness/ui/index.html"))
        .expect("read harness/ui/index.html");
    let required_testids = [
        "auth-pill",
        "gw-api-key-input",
        "toggle-api-key-btn",
        "tray-toggle-btn",
        "nav-clients-btn",
        "tab-clients",
        "client-ping-btn",
        "hub-pi-install-btn",
        "hub-claude-install-btn",
        "copy-claude-btn",
        "copy-cursor-guide-btn",
        "copy-sdk-btn",
        "trace-filter-proto",
        "trace-filter-status",
        "trace-filter-model",
        "trace-filter-query",
        "trace-filter-reset",
        "trace-filter-stats",
        "trace-replay-btn",
        "trace-to-pg-btn",
        "trace-replay-result",
    ];
    for tid in required_testids {
        let needle = format!(r#"data-testid="{tid}""#);
        assert!(
            html.contains(&needle),
            "Missing required §2.2 UI control: {needle}"
        );
    }
}

#[test]
fn ac6_gateway_binary_built_from_current_head() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_gemini-bridge"));
    assert!(bin.exists(), "gemini-bridge binary should exist at {bin:?}");
    let snapshot = std::env::temp_dir().join("gemini-bridge-tt133.exe");
    fs::copy(&bin, &snapshot).expect("snapshot freshly built gemini-bridge binary");
}
