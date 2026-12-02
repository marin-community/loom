//! Helpers shared by the loom-agent integration tests.

/// Locate a built workspace binary in the target directory.
pub fn workspace_bin(name: &str) -> String {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let path = match std::env::var("CARGO_TARGET_DIR") {
        Ok(dir) => std::path::PathBuf::from(dir).join(profile).join(name),
        Err(_) => std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(profile)
            .join(name),
    };
    assert!(
        path.exists(),
        "workspace binary {} not built; run `cargo build --workspace`",
        path.display()
    );
    path.display().to_string()
}

/// Locate a built fixture binary in the workspace target directory.
pub fn fixture_bin(name: &str) -> String {
    let path = workspace_bin(name);
    assert!(
        std::path::Path::new(&path).exists(),
        "fixture binary {path} not built; run `cargo build -p acp-fixtures`"
    );
    path
}
