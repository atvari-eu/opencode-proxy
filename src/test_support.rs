use crate::config::Config;
use std::path::PathBuf;

/// A config whose paths are stable across tests. Tests that need a different
/// value override individual fields with struct update syntax.
pub(crate) fn config() -> Config {
    Config {
        host: "127.0.0.1".into(),
        port: 49374,
        opencode: "opencode".into(),
        sandbox: vec![],
        sandbox_init: vec![],
        default_dir: PathBuf::from("/etc/nixos"),
        allowed: vec![PathBuf::from("/etc/nixos")],
        password: "pw".into(),
        version: "2.4.6".into(),
        url: "http://127.0.0.1:49374".into(),
        database: PathBuf::from("/tmp/opencode/test.db"),
        registration: PathBuf::from("/tmp/opencode/service.json"),
        service_id: "test".into(),
    }
}
