use skills::{
    discover_with, DiscoveryRoots, DiscoverySource, SkillSourceEntry, SkillSourceError,
    SkillsConfig,
};
use std::{
    future::Future,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    pin::Pin,
    task::{Context, Poll, Waker},
};

struct RemoteSource {
    root: PathBuf,
}
impl DiscoverySource for RemoteSource {
    fn read(
        &self,
        path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, SkillSourceError>> + Send>> {
        let expected = self.root.join(".agents/skills/remote/SKILL.md");
        Box::pin(async move {
            if path == expected {
                Ok(
                    b"---\nname: remote\ndescription: Remote skill\n---\nRemote content.\n"
                        .to_vec(),
                )
            } else {
                Err(SkillSourceError::not_found())
            }
        })
    }
    fn list(
        &self,
        path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SkillSourceEntry>, SkillSourceError>> + Send>> {
        let root = self.root.join(".agents/skills");
        Box::pin(async move {
            if path == root {
                Ok(vec![SkillSourceEntry {
                    path: root.join("remote"),
                    is_dir: true,
                }])
            } else if path == root.join("remote") {
                Ok(vec![SkillSourceEntry {
                    path: path.join("SKILL.md"),
                    is_dir: false,
                }])
            } else {
                Err(SkillSourceError::not_found())
            }
        })
    }
}

fn ready<T>(future: impl Future<Output = T>) -> T {
    let mut future = Box::pin(future);
    let mut cx = Context::from_waker(Waker::noop());
    match future.as_mut().poll(&mut cx) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("source unexpectedly suspended"),
    }
}

#[test]
fn remote_discovery_uses_logical_paths_even_when_local_symlink_collides() {
    let tmp = tempfile::tempdir().unwrap();
    let host_target = tmp.path().join("host-target");
    std::fs::create_dir_all(host_target.join(".agents/skills/remote")).unwrap();
    let remote = tmp.path().join("remote-name");
    symlink(&host_target, &remote).unwrap();
    let source = RemoteSource {
        root: remote.clone(),
    };
    let roots = DiscoveryRoots {
        cwd: remote.clone(),
        ..Default::default()
    };
    let config = SkillsConfig::default();
    let found = ready(discover_with(&source, &roots, &config)).unwrap();
    assert!(
        found.get("remote").is_some(),
        "remote logical path must not be canonicalized on the local host"
    );
    let mut ignored = config;
    ignored
        .ignore
        .push(remote.join(".agents/skills/remote").display().to_string());
    let found = ready(discover_with(&source, &roots, &ignored)).unwrap();
    assert!(
        found.get("remote").is_none(),
        "remote ignore rules must use the same logical authority"
    );
}

struct IoWithMissingWords;
impl DiscoverySource for IoWithMissingWords {
    fn read(
        &self,
        _path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, SkillSourceError>> + Send>> {
        Box::pin(async { Err(SkillSourceError::new("server credential not found")) })
    }
    fn list(
        &self,
        _path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SkillSourceEntry>, SkillSourceError>> + Send>> {
        Box::pin(async { Err(SkillSourceError::new("server credential not found")) })
    }
}

#[test]
fn io_error_containing_not_found_is_not_treated_as_missing_root() {
    let roots = DiscoveryRoots {
        cwd: PathBuf::from("/remote/project"),
        ..Default::default()
    };
    let found = ready(discover_with(
        &IoWithMissingWords,
        &roots,
        &SkillsConfig::default(),
    ))
    .unwrap();
    assert!(
        !found.diagnostics().is_empty(),
        "I/O failure must remain visible in discovery diagnostics"
    );
}

struct CancelledSource {
    stage: u8,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}
impl DiscoverySource for CancelledSource {
    fn read(
        &self,
        path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, SkillSourceError>> + Send>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            if path == Path::new("/remote/project/.tandrio/skills/SKILL.md") {
                Ok(b"---\nname: first\ndescription: First skill\n---\nContent.\n".to_vec())
            } else {
                Err(SkillSourceError::cancelled())
            }
        })
    }
    fn list(
        &self,
        path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SkillSourceEntry>, SkillSourceError>> + Send>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let stage = self.stage;
        Box::pin(async move {
            let first_root = PathBuf::from("/remote/project/.tandrio/skills");
            let second_root = PathBuf::from("/remote/project/.agents/skills");
            if path == first_root || stage == 2 {
                Ok(vec![SkillSourceEntry {
                    path: path.join("SKILL.md"),
                    is_dir: false,
                }])
            } else if stage == 1 && path == second_root {
                Ok(vec![SkillSourceEntry {
                    path: path.join("child"),
                    is_dir: true,
                }])
            } else {
                Err(SkillSourceError::cancelled())
            }
        })
    }
}

#[test]
fn cancelled_listing_or_read_stops_discovery_without_publishing_partial_catalog() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let roots = DiscoveryRoots {
        cwd: PathBuf::from("/remote/project"),
        ..Default::default()
    };
    let config = SkillsConfig {
        paths: vec!["extra".into()],
        ..Default::default()
    };
    let mut wrong = Vec::new();
    // Stage 0: root listing; 1: nested directory listing; 2: SKILL.md read.
    for (stage, expected) in [(0, 3), (1, 4), (2, 4)] {
        let calls = Arc::new(AtomicUsize::new(0));
        let source = CancelledSource {
            stage,
            calls: calls.clone(),
        };
        let result = ready(discover_with(&source, &roots, &config));
        let observed = calls.load(Ordering::SeqCst);
        if !matches!(&result, Err(skills::SkillError::Cancelled)) || observed != expected {
            wrong.push((stage, format!("{result:?}"), observed, expected));
        }
    }
    assert!(
        wrong.is_empty(),
        "cancellation must stop discovery without a catalog: {wrong:?}"
    );
}

struct CancelledLoadSource {
    is_cancel: bool,
    reads: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
}
impl DiscoverySource for CancelledLoadSource {
    fn read(
        &self,
        path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, SkillSourceError>> + Send>> {
        self.reads.lock().unwrap().push(path);
        let is_cancel = self.is_cancel;
        Box::pin(async move {
            if is_cancel {
                Err(SkillSourceError::cancelled())
            } else {
                Err(SkillSourceError::new("cancelled"))
            }
        })
    }
    fn list(
        &self,
        _path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SkillSourceEntry>, SkillSourceError>> + Send>> {
        panic!("loading a prepared skill must not enumerate directories")
    }
}

#[test]
fn cancelled_skill_load_returns_no_body_and_preserves_cancellation_kind() {
    use std::sync::{Arc, Mutex};
    let root = PathBuf::from("/remote/project");
    let roots = DiscoveryRoots {
        cwd: root.clone(),
        ..Default::default()
    };
    let catalog = ready(discover_with(
        &RemoteSource { root: root.clone() },
        &roots,
        &SkillsConfig::default(),
    ))
    .unwrap();
    let prepared = skills::prepare_skill_call(
        Arc::new(catalog),
        "remote",
        "",
        skills::InvocationSource::Model,
    )
    .unwrap();
    let mut wrong = Vec::new();
    for is_cancel in [true, false] {
        let reads = Arc::new(Mutex::new(Vec::new()));
        let source = CancelledLoadSource {
            is_cancel,
            reads: reads.clone(),
        };
        let result = ready(skills::load_prepared_from(&prepared, &source));
        let expected = if is_cancel {
            matches!(&result, Err(skills::SkillError::Cancelled))
        } else {
            matches!(&result, Err(skills::SkillError::Io(message)) if message == "cancelled")
        };
        let paths = reads.lock().unwrap().clone();
        if !expected || paths != [root.join(".agents/skills/remote/SKILL.md")] {
            wrong.push((is_cancel, format!("{result:?}"), paths));
        }
    }
    assert!(
        wrong.is_empty(),
        "skill loading must stop on the original error: {wrong:?}"
    );
}

#[test]
fn remote_discover_with_parent_dir_config_respects_ignore_on_unnormalized_entries() {
    struct ParentDotDotSource;
    impl DiscoverySource for ParentDotDotSource {
        fn read(
            &self,
            path: PathBuf,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, SkillSourceError>> + Send>> {
            Box::pin(async move {
                if path.ends_with("blocked/SKILL.md") {
                    Ok(b"---\nname: blocked\ndescription: ignored skill\nunknown: true\n---\nBody\n".to_vec())
                } else if path.ends_with("kept/SKILL.md") {
                    Ok(
                        b"---\nname: kept\ndescription: kept skill\nextra: value\n---\nBody\n"
                            .to_vec(),
                    )
                } else {
                    Err(SkillSourceError::not_found())
                }
            })
        }
        fn list(
            &self,
            path: PathBuf,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<SkillSourceEntry>, SkillSourceError>> + Send>>
        {
            Box::pin(async move {
                if path == std::path::Path::new("/remote/home/.config/../shared/skills")
                    || path == std::path::Path::new("/remote/shared/skills")
                {
                    Ok(vec![
                        SkillSourceEntry {
                            path: path.join("blocked"),
                            is_dir: true,
                        },
                        SkillSourceEntry {
                            path: path.join("kept"),
                            is_dir: true,
                        },
                    ])
                } else if path.ends_with("blocked") || path.ends_with("kept") {
                    Ok(vec![SkillSourceEntry {
                        path: path.join("SKILL.md"),
                        is_dir: false,
                    }])
                } else {
                    Err(SkillSourceError::not_found())
                }
            })
        }
    }

    let roots = DiscoveryRoots {
        cwd: PathBuf::from("/remote/ws"),
        config_dir: Some(PathBuf::from("/remote/home/.config")),
        ..Default::default()
    };
    let cfg = SkillsConfig {
        paths: vec!["../shared/skills".to_string()],
        ignore: vec!["../shared/skills/blocked".to_string()],
        ..SkillsConfig::default()
    };
    let catalog = ready(discover_with(&ParentDotDotSource, &roots, &cfg)).unwrap();
    assert!(catalog.get("blocked").is_none());
    assert!(catalog.get("kept").is_some());
    let visible: Vec<_> = catalog.startup_diagnostics().collect();
    assert_eq!(visible.len(), 1);
    assert!(visible[0].path.ends_with("kept/SKILL.md"));
    let disabled = SkillsConfig {
        disabled: vec!["KEPT".into()],
        ..cfg
    };
    let catalog = ready(discover_with(&ParentDotDotSource, &roots, &disabled)).unwrap();
    assert_eq!(catalog.startup_diagnostics().count(), 0);
    assert_eq!(
        catalog
            .diagnostics()
            .iter()
            .filter(|d| d.kind == skills::SkillDiagnosticKind::UnknownField)
            .count(),
        2
    );
}

#[test]
fn remote_missing_configured_path_keeps_valid_skills() {
    let cwd = PathBuf::from("/remote/project");
    let source = RemoteSource { root: cwd.clone() };
    let roots = DiscoveryRoots {
        cwd: cwd.clone(),
        ..Default::default()
    };
    let config = SkillsConfig {
        paths: vec!["missing".into()],
        ..Default::default()
    };
    let catalog = ready(discover_with(&source, &roots, &config)).unwrap();
    assert!(catalog.get("remote").is_some());
    assert_eq!(catalog.diagnostics().len(), 1);
    let diagnostic = &catalog.diagnostics()[0];
    assert_eq!(diagnostic.path, cwd.join("missing"));
    assert_eq!(diagnostic.kind, skills::SkillDiagnosticKind::MissingPath);
}
