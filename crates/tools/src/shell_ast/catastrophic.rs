//! Mandatory destructive-target checks for the built-in shell. Only AST operands
//! with a known effect participate. Never interpret a command string as a path.
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::access::{ShellAccessKind, ShellAnalysis, ShellAnalysisContext, ShellFileAccess, Word};
use crate::paths::normalize_lexically;

const SYSTEM_ROOTS: &[&str] = &[
    "/",
    "/home",
    "/Users",
    "/opt",
    "/root",
    "/srv",
    "/var",
    "/Applications",
];
const SYSTEM_TREES: &[&str] = &[
    "/bin", "/boot", "/dev", "/etc", "/lib", "/lib64", "/proc", "/sbin", "/sys", "/usr",
    "/var/lib", "/System", "/Library",
];
const CREDENTIALS: &[&str] = &[".ssh", ".gnupg", ".aws", ".kube", ".docker"];
const HOME_ROOTS: &[&str] = &[".config", "Documents"];

// NUL is impossible in an OS path. These markers live only in the deny-only
// walk, which neither probes the host nor contributes paths to approval.
const SYMBOLIC_HOME: &str = "/\0HOME";
const GLOB: &str = "\0G";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Effect {
    Metadata,
    Remove,
    // A find predicate excludes the search root itself.
    RemoveDescendants,
    Write,
    // A directory operand of cp/mv may merely contain the actual target.
    Destination,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProtectedPaths {
    home: PathBuf,
    inherited: Option<PathBuf>,
    native_macos: bool,
}

// Only the native macOS user trees have these alternate spellings. Keep
// /System/Volumes/Data itself and its non-user subtrees under /System policy.
fn policy_path(path: &Path, native_macos: bool) -> PathBuf {
    let path = normalize_lexically(path);
    if native_macos {
        if let Ok(tail) = path.strip_prefix("/System/Volumes/Data") {
            if tail.starts_with("Users") || tail.starts_with("home") {
                return Path::new("/").join(tail);
            }
        }
    }
    path
}

fn standard_sink(path: &Path) -> bool {
    ["/dev/null", "/dev/stdout", "/dev/stderr"]
        .iter()
        .any(|sink| path == Path::new(sink))
}

impl ProtectedPaths {
    pub(super) fn new(context: &ShellAnalysisContext<'_>) -> Self {
        // ACP client terminals have no native environment evidence. Do not
        // substitute the server's HOME or probe its filesystem for remote paths.
        let inherited = context
            .environment
            .native_inherited()
            .and_then(|env| env.get(OsStr::new("HOME")))
            .map(Path::new)
            .filter(|p| p.is_absolute());
        let exported = context
            .exports
            .iter()
            .rev()
            .find(|(key, _)| key == "HOME")
            .map(|(_, value)| Path::new(value))
            .filter(|p| p.is_absolute());
        let native_macos =
            cfg!(target_os = "macos") && context.environment.native_inherited().is_some();
        let home = policy_path(
            exported.or(inherited).unwrap_or(Path::new(SYMBOLIC_HOME)),
            native_macos,
        );
        Self {
            native_macos,
            inherited: inherited
                .map(|p| policy_path(p, native_macos))
                .filter(|p| *p != home),
            home,
        }
    }

    pub(super) fn expansion_home(&self) -> String {
        self.home.to_string_lossy().into_owned()
    }

    pub(crate) fn refusal(&self, access: &ShellFileAccess, path: &Path) -> Option<String> {
        if access.kind != ShellAccessKind::Edit || access.effect == Effect::Metadata {
            return None;
        }
        let path = policy_path(path, self.native_macos);
        // Preserve sink identity across descriptor aliases, without treating
        // arbitrary /dev/fd operands or unlink operations as standard output.
        if matches!(access.effect, Effect::Write | Effect::Destination)
            && (standard_sink(&path) || standard_sink(&access.path))
        {
            return None;
        }
        let label = self.protected(&path, access.effect)?;
        Some(format!("Refused: this command targets a protected path ({label}). Tandrio never runs it; run it yourself in a terminal if intended."))
    }

    fn protected(&self, path: &Path, effect: Effect) -> Option<String> {
        let exact = effect != Effect::Destination;
        // A wildcard may also select a protected ancestor of the operand.
        // Compare only the relevant component prefix, never enumerate files.
        let mut patterns = std::collections::BTreeMap::new();
        let mut matches = |root: &Path, tree: bool| {
            if path == root || (tree && path.starts_with(root)) {
                return true;
            }
            if !path.as_os_str().as_encoded_bytes().contains(&0) {
                return false;
            }
            let mut components = path.components();
            for (index, wanted) in root.components().enumerate() {
                let Some(component) = components.next() else {
                    return false;
                };
                if component == wanted {
                    continue;
                }
                let Some(raw) = component.as_os_str().to_str().filter(|s| s.contains(GLOB)) else {
                    return false;
                };
                // Bash globs skip dotfiles unless the component begins with a dot.
                if !raw.starts_with('.') && wanted.as_os_str().as_encoded_bytes().starts_with(b".")
                {
                    return false;
                }
                let pattern = patterns.entry(index).or_insert_with(|| {
                    globset::Glob::new(&raw.replace(GLOB, ""))
                        .ok()
                        .map(|g| g.compile_matcher())
                });
                if !pattern
                    .as_ref()
                    .is_some_and(|p| p.is_match(wanted.as_os_str()))
                {
                    return false;
                }
            }
            tree || components.next().is_none()
        };
        let all = |root: &Path| {
            path.parent() == Some(root) && path.file_name() == Some(OsStr::new("\0G*"))
        };
        for home in std::iter::once(&self.home).chain(&self.inherited) {
            if exact && (matches(home, false) || all(home)) {
                return Some("~".into());
            }
            for dir in CREDENTIALS {
                let root = home.join(dir);
                if matches(&root, true) {
                    return Some(format!("~/{dir}"));
                }
            }
            if exact && effect != Effect::RemoveDescendants {
                for dir in HOME_ROOTS {
                    if matches(&home.join(dir), false) {
                        return Some(format!("~/{dir}"));
                    }
                }
            }
        }
        if exact {
            for root in SYSTEM_ROOTS {
                if matches(Path::new(root), false) || all(Path::new(root)) {
                    return Some((*root).into());
                }
            }
        }
        for root in SYSTEM_TREES {
            if matches(Path::new(root), true) {
                return Some((*root).into());
            }
        }
        None
    }
}

impl ShellAnalysis {
    pub(crate) fn static_refusal(&self) -> Option<String> {
        self.files
            .iter()
            .find_map(|access| self.protected_paths.refusal(access, &access.path))
    }
}

// Called only for unquoted AST words, after tree-sitter has separated syntax,
// quoted fragments and parameter expansions.
pub(super) fn expand_word(
    text: &str,
    home: Option<&String>,
    first: bool,
    mark_globs: bool,
) -> Option<String> {
    let mut out = String::new();
    let mut tail = text;
    if first && (text == "~" || text.starts_with("~/")) {
        out.push_str(home?);
        tail = &text[1..];
    }
    let mut chars = tail.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                let escaped = chars.next()?;
                if escaped != '\n' {
                    out.push(escaped);
                }
            }
            '*' | '?' | '[' if mark_globs => {
                out.push_str(GLOB);
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    Some(out)
}

/// Only peel options with known arity. In particular sudo -n takes no value
/// while xargs -n consumes the next word.
pub(super) fn wrapped_args<'a>(name: &str, mut args: &'a [Word]) -> Option<&'a [Word]> {
    while let Some((arg, rest)) = args.split_first() {
        match (name, arg.text()?) {
            (_, "--") => return Some(rest),
            ("sudo", "-n" | "-E" | "-H" | "-S") | ("xargs", "-0" | "-r" | "-t") => args = rest,
            ("sudo", "-u" | "-g" | "--user" | "--group") | ("xargs", "-n" | "-I" | "-P" | "-d") => {
                args = rest.get(1..)?
            }
            (_, flag) if flag.starts_with('-') => return None,
            _ => return Some(args),
        }
    }
    None
}
