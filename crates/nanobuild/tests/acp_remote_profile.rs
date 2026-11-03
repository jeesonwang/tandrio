//! Remote authority must come from configuration, not ACP session fields.
use nanobuild::load_acp_config;

fn profile(body: &str) -> String {
    format!("[acp]\nactive_profile = 'remote'\n[[acp.workspace_profiles]]\nname = 'remote'\nnamespace = 'container'\n{body}\n")
}

#[test]
fn remote_profile_requires_service_and_explicit_absolute_trusted_roots() {
    let state = tempfile::tempdir().unwrap();
    let valid = profile("service = '/usr/bin/env'\nservice_args = ['private-workspace']\ntrusted_roots = ['/remote/work']\nwritable_roots = ['/remote/work/project']");
    let result = load_acp_config(Some(&valid), state.path(), Some(state.path()));
    assert!(
        result.is_ok(),
        "explicitly trusted remote profile must load: {result:?}"
    );
    for body in [
        "trusted_roots = ['/remote/work']",
        "service = '/usr/bin/env'",
        "service = '/usr/bin/env'\ntrusted_roots = ['relative']",
        "service = '/usr/bin/env'\ntrusted_roots = ['/remote/work']\nwritable_roots = ['/outside']",
        "service = '/usr/bin/env'\ntrusted_roots = ['/remote/work']\nwritable_roots = ['/remote/work2']",
        "service = '/usr/bin/env'\ntrusted_roots = ['/remote/work']\nwritable_roots = ['/remote/work/../../outside']",
    ] {
        assert!(load_acp_config(Some(&profile(body)), state.path(), Some(state.path())).is_err(),
            "remote profile must fail closed: {body}");
    }
}

#[cfg(unix)]
#[test]
fn remote_profile_ignores_conflicting_host_symlink() {
    use std::os::unix::fs::symlink;
    let state = tempfile::tempdir().unwrap();
    let remote = state.path().join("remote");
    let host_outside = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(&remote).unwrap();
    symlink(host_outside.path(), remote.join("project")).unwrap();
    let body = format!(
        "service = '/usr/bin/env'\ntrusted_roots = [{}]\nwritable_roots = [{}]",
        serde_json::json!(remote),
        serde_json::json!(remote.join("project"))
    );
    let result = load_acp_config(Some(&profile(&body)), state.path(), Some(state.path()));
    assert!(
        result.is_ok(),
        "host symlink is not remote workspace authority: {result:?}"
    );
}
