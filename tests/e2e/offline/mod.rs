//! The real agent programs, but with an imitation of their models. No account
//! and no network is needed, and neither your settings nor your sign-in are
//! used. So this shows that we and the programs understand each other, and not
//! how well a model does its work.
//!
//!     cargo build --example fake_agent
//!     cargo test --test e2e offline -- --ignored
//!
//! It needs `codex` and `opencode` 2, and says so if one is missing.

mod codex;
mod job;
mod model;
mod opencode;

use std::path::Path;

/// The environment for a program whose home is new and empty, and that reaches
/// nothing but this computer.
fn new_home(home: &Path) -> toml::Table {
    std::fs::create_dir_all(home).unwrap();
    let home = home.to_str().unwrap();
    let mut env = toml::Table::new();
    for name in ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CACHE_HOME"] {
        env.insert(name.into(), home.into());
    }
    for name in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"] {
        env.insert(name.into(), "http://127.0.0.1:9".into());
    }
    env.insert("NO_PROXY".into(), "127.0.0.1,localhost".into());
    env
}

fn new_root() -> tempfile::TempDir {
    // Short, because of the limit for socket names.
    tempfile::Builder::new().prefix("cm").tempdir_in("/tmp").unwrap()
}
