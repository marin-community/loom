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

/// Set env vars for one test and restore the previous values on drop: an
/// integration-test binary shares its process with the whole suite, so a
/// leaked override would tilt every later test.
///
/// Each test binary compiles `mod common` whole, and not every helper is
/// used by every binary, so an unused helper is expected rather than dead.
#[allow(dead_code)]
pub struct EnvRestore {
    previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvRestore {
    /// Apply `overrides` and remember what each variable held before.
    #[allow(dead_code)]
    pub fn set(overrides: &[(&'static str, &str)]) -> Self {
        let mut previous = Vec::new();
        for (name, value) in overrides {
            previous.push((*name, std::env::var_os(name)));
            std::env::set_var(name, value);
        }
        Self { previous }
    }
}

impl Drop for EnvRestore {
    fn drop(&mut self) {
        for (name, value) in self.previous.drain(..) {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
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
