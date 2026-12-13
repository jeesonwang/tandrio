use std::fmt;
use std::io::{self, Read, Write};
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{execute, Command};

const DISABLE_KEYBOARD_ENHANCEMENT_ENV_VAR: &str = "TANDRIO_DISABLE_KEYBOARD_ENHANCEMENT";
const TMUX_PROBE_TIMEOUT: Duration = Duration::from_millis(300);

static KEYBOARD_FLAGS_PUSHED: AtomicBool = AtomicBool::new(false);
static MODIFY_OTHER_KEYS_ENABLED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TerminalKind {
    Ghostty,
    Iterm2,
    Alacritty,
    Other,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TmuxKeyboardOptions {
    pub(super) extended_keys: Option<String>,
    pub(super) extended_keys_format: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct KeyboardEnhancementPlan {
    pub(super) flags: Option<KeyboardEnhancementFlags>,
    pub(super) enable_modify_other_keys: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ResolvedKeyboardEnhancement {
    pub(super) in_tmux: bool,
    pub(super) plan: KeyboardEnhancementPlan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EnableModifyOtherKeys;

impl Command for EnableModifyOtherKeys {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        f.write_str("\x1b[>4;2m")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Ok(())
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DisableModifyOtherKeys;

impl Command for DisableModifyOtherKeys {
    fn write_ansi(&self, f: &mut impl fmt::Write) -> fmt::Result {
        f.write_str("\x1b[>4;0m")
    }

    #[cfg(windows)]
    fn execute_winapi(&self) -> io::Result<()> {
        Ok(())
    }

    #[cfg(windows)]
    fn is_ansi_code_supported(&self) -> bool {
        false
    }
}

pub(super) fn parse_bool_env(value: Option<&str>) -> Option<bool> {
    let trimmed = value?.trim();
    if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") || trimmed.eq_ignore_ascii_case("yes")
    {
        Some(true)
    } else if trimmed == "0"
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
    {
        Some(false)
    } else {
        None
    }
}

fn non_empty_trimmed(value: Option<String>) -> Option<String> {
    value.and_then(|v| {
        let trimmed = v.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

pub(super) fn detect_terminal_from_env(get: impl Fn(&str) -> Option<String>) -> TerminalKind {
    if let Some(term_program) = non_empty_trimmed(get("TERM_PROGRAM")) {
        if !term_program.eq_ignore_ascii_case("tmux") {
            if term_program.eq_ignore_ascii_case("ghostty") {
                return TerminalKind::Ghostty;
            }
            if term_program.eq_ignore_ascii_case("iterm.app")
                || term_program.eq_ignore_ascii_case("iterm2")
            {
                return TerminalKind::Iterm2;
            }
            if term_program.eq_ignore_ascii_case("alacritty") {
                return TerminalKind::Alacritty;
            }
            return TerminalKind::Other;
        }
    }

    if non_empty_trimmed(get("GHOSTTY_RESOURCES_DIR")).is_some() {
        return TerminalKind::Ghostty;
    }

    if non_empty_trimmed(get("LC_TERMINAL")).is_some_and(|v| v.eq_ignore_ascii_case("iterm2"))
        || non_empty_trimmed(get("ITERM_SESSION_ID")).is_some()
        || non_empty_trimmed(get("ITERM_PROFILE")).is_some()
        || non_empty_trimmed(get("ITERM_PROFILE_NAME")).is_some()
    {
        return TerminalKind::Iterm2;
    }

    if non_empty_trimmed(get("ALACRITTY_SOCKET")).is_some() {
        return TerminalKind::Alacritty;
    }

    if let Some(term) = non_empty_trimmed(get("TERM")) {
        if term == "xterm-ghostty" {
            return TerminalKind::Ghostty;
        }
        if term == "alacritty" || term == "alacritty-direct" {
            return TerminalKind::Alacritty;
        }
    }

    TerminalKind::Other
}

pub(super) fn tmux_session_detected(tmux: Option<&str>, tmux_pane: Option<&str>) -> bool {
    tmux.is_some_and(|v| !v.trim().is_empty()) || tmux_pane.is_some_and(|v| !v.trim().is_empty())
}

pub(super) fn tmux_target_from_env(tmux: Option<&str>, tmux_pane: Option<&str>) -> Option<String> {
    if let Some(pane) = tmux_pane.map(str::trim).filter(|v| !v.is_empty()) {
        return Some(pane.to_owned());
    }
    let tmux = tmux.map(str::trim).filter(|v| !v.is_empty())?;
    let mut parts = tmux.rsplitn(3, ',');
    let session = parts.next()?;
    let pid = parts.next()?;
    let socket = parts.next()?;
    if socket.is_empty() || pid.parse::<u32>().is_err() {
        return None;
    }
    let id = session.parse::<u32>().ok()?;
    Some(format!("${id}:"))
}

pub(super) fn parse_tmux_options_output(output: &str) -> TmuxKeyboardOptions {
    let trimmed = output.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.split('\t');
    let extended_keys = parts
        .next()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let extended_keys_format = parts
        .next()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    TmuxKeyboardOptions {
        extended_keys,
        extended_keys_format,
    }
}

pub(super) fn plan_keyboard_enhancement(
    disabled: bool,
    terminal: TerminalKind,
    in_tmux: bool,
    tmux_options: &TmuxKeyboardOptions,
) -> KeyboardEnhancementPlan {
    if disabled {
        return KeyboardEnhancementPlan {
            flags: None,
            enable_modify_other_keys: false,
        };
    }

    if in_tmux
        && tmux_options
            .extended_keys
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("off"))
    {
        return KeyboardEnhancementPlan {
            flags: None,
            enable_modify_other_keys: false,
        };
    }

    // Never include REPORT_ALL_KEYS_AS_ESCAPE_CODES: crossterm 0.28 does not
    // implement REPORT_ASSOCIATED_TEXT, so flag 8 drops IME composition commits.
    // Under non-csi-u tmux (e.g. xterm format), still push the baseline 5u
    // without EnableModifyOtherKeys so Shift+Enter won't degrade to a bare Enter
    // that accidentally submits an unfinished prompt.
    let base = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS;
    let tmux_csi_u = in_tmux
        && tmux_options
            .extended_keys_format
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("csi-u"));
    let suppress_event_types = matches!(
        terminal,
        TerminalKind::Ghostty | TerminalKind::Iterm2 | TerminalKind::Alacritty
    ) || (in_tmux && !tmux_csi_u);

    let flags = if suppress_event_types {
        base
    } else {
        base | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
    };

    KeyboardEnhancementPlan {
        flags: Some(flags),
        enable_modify_other_keys: tmux_csi_u,
    }
}

fn probe_tmux_options(tmux: Option<&str>, tmux_pane: Option<&str>) -> TmuxKeyboardOptions {
    if !tmux_session_detected(tmux, tmux_pane) {
        return TmuxKeyboardOptions::default();
    }

    let mut cmd = ProcessCommand::new("tmux");
    cmd.args(["display-message", "-p"]);
    if let Some(target) = tmux_target_from_env(tmux, tmux_pane) {
        cmd.args(["-t", &target]);
    }
    cmd.arg("#{extended-keys}\t#{extended-keys-format}");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let Ok(mut child) = cmd.spawn() else {
        return TmuxKeyboardOptions::default();
    };

    let deadline = Instant::now() + TMUX_PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return TmuxKeyboardOptions::default();
                }
                let mut buf = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    if stdout.read_to_string(&mut buf).is_err() {
                        return TmuxKeyboardOptions::default();
                    }
                }
                return parse_tmux_options_output(&buf);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return TmuxKeyboardOptions::default();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return TmuxKeyboardOptions::default();
            }
        }
    }
}

pub(super) fn apply_keyboard_enhancement(
    writer: &mut impl Write,
    in_tmux: bool,
    plan: KeyboardEnhancementPlan,
    mut on_pushed: impl FnMut(),
    mut on_modify_other_keys: impl FnMut(),
) -> io::Result<()> {
    let Some(flags) = plan.flags else {
        return Ok(());
    };
    if in_tmux {
        execute!(writer, DisableModifyOtherKeys)?;
    }
    execute!(writer, PushKeyboardEnhancementFlags(flags))?;
    on_pushed();
    if plan.enable_modify_other_keys {
        execute!(writer, EnableModifyOtherKeys)?;
        on_modify_other_keys();
    }
    Ok(())
}

pub(super) fn resolve_keyboard_enhancement() -> ResolvedKeyboardEnhancement {
    let disabled = parse_bool_env(
        std::env::var(DISABLE_KEYBOARD_ENHANCEMENT_ENV_VAR)
            .ok()
            .as_deref(),
    )
    .unwrap_or(false);
    let terminal = detect_terminal_from_env(|key| std::env::var(key).ok());
    let tmux = std::env::var("TMUX").ok();
    let tmux_pane = std::env::var("TMUX_PANE").ok();
    let in_tmux = tmux_session_detected(tmux.as_deref(), tmux_pane.as_deref());
    let tmux_options = if disabled {
        TmuxKeyboardOptions::default()
    } else {
        probe_tmux_options(tmux.as_deref(), tmux_pane.as_deref())
    };
    let plan = plan_keyboard_enhancement(disabled, terminal, in_tmux, &tmux_options);
    ResolvedKeyboardEnhancement { in_tmux, plan }
}

pub(super) fn enable_keyboard_enhancement(
    writer: &mut impl Write,
    resolved: ResolvedKeyboardEnhancement,
) -> io::Result<()> {
    apply_keyboard_enhancement(
        writer,
        resolved.in_tmux,
        resolved.plan,
        || KEYBOARD_FLAGS_PUSHED.store(true, Ordering::Release),
        || MODIFY_OTHER_KEYS_ENABLED.store(true, Ordering::Release),
    )
}

fn restore_keyboard_enhancement_with(
    writer: &mut impl Write,
    pushed: bool,
    modify_other_keys: bool,
) {
    if modify_other_keys {
        let _ = execute!(writer, DisableModifyOtherKeys);
    }
    if pushed {
        let _ = execute!(writer, PopKeyboardEnhancementFlags);
    }
}

pub(super) fn restore_keyboard_enhancement(writer: &mut impl Write) {
    let modify_other_keys = MODIFY_OTHER_KEYS_ENABLED.swap(false, Ordering::AcqRel);
    let pushed = KEYBOARD_FLAGS_PUSHED.swap(false, Ordering::AcqRel);
    restore_keyboard_enhancement_with(writer, pushed, modify_other_keys);
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io;

    use super::*;

    fn ansi_for(in_tmux: bool, plan: KeyboardEnhancementPlan) -> String {
        let mut out = Vec::new();
        apply_keyboard_enhancement(&mut out, in_tmux, plan, || {}, || {}).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn env_lookup<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        let map: HashMap<&str, &str> = vars.iter().copied().collect();
        move |key| map.get(key).map(|v| (*v).to_owned())
    }

    #[test]
    fn never_enables_report_all_keys_as_escape_codes() {
        let terminals = [
            TerminalKind::Ghostty,
            TerminalKind::Iterm2,
            TerminalKind::Alacritty,
            TerminalKind::Other,
        ];
        let tmux_cases = [
            (false, TmuxKeyboardOptions::default()),
            (
                true,
                TmuxKeyboardOptions {
                    extended_keys: Some("on".into()),
                    extended_keys_format: Some("csi-u".into()),
                },
            ),
            (
                true,
                TmuxKeyboardOptions {
                    extended_keys: Some("on".into()),
                    extended_keys_format: Some("xterm".into()),
                },
            ),
            (
                true,
                TmuxKeyboardOptions {
                    extended_keys: Some("off".into()),
                    extended_keys_format: Some("csi-u".into()),
                },
            ),
            (true, TmuxKeyboardOptions::default()),
        ];

        for terminal in terminals {
            for (in_tmux, opts) in &tmux_cases {
                let plan = plan_keyboard_enhancement(false, terminal, *in_tmux, opts);
                if let Some(flags) = plan.flags {
                    assert!(
                        !flags.contains(KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES),
                        "flag 8 must never be enabled for {terminal:?} in_tmux={in_tmux} opts={opts:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn ghostty_iterm_and_alacritty_suppress_event_types() {
        for terminal in [
            TerminalKind::Ghostty,
            TerminalKind::Iterm2,
            TerminalKind::Alacritty,
        ] {
            let plan =
                plan_keyboard_enhancement(false, terminal, false, &TmuxKeyboardOptions::default());
            assert_eq!(ansi_for(false, plan), "\x1b[>5u");
            assert!(!plan.enable_modify_other_keys);
        }
    }

    #[test]
    fn other_terminal_preserves_event_types() {
        let plan = plan_keyboard_enhancement(
            false,
            TerminalKind::Other,
            false,
            &TmuxKeyboardOptions::default(),
        );
        assert_eq!(ansi_for(false, plan), "\x1b[>7u");
        assert!(!plan.enable_modify_other_keys);
    }

    #[test]
    fn tmux_matrix() {
        let off = TmuxKeyboardOptions {
            extended_keys: Some("off".into()),
            extended_keys_format: Some("csi-u".into()),
        };
        let off_plan = plan_keyboard_enhancement(false, TerminalKind::Other, true, &off);
        assert_eq!(off_plan.flags, None);
        assert!(!off_plan.enable_modify_other_keys);
        assert_eq!(ansi_for(true, off_plan), "");

        let csi_u = TmuxKeyboardOptions {
            extended_keys: Some("on".into()),
            extended_keys_format: Some("csi-u".into()),
        };
        let other_csi_u = plan_keyboard_enhancement(false, TerminalKind::Other, true, &csi_u);
        assert_eq!(ansi_for(true, other_csi_u), "\x1b[>4;0m\x1b[>7u\x1b[>4;2m");

        for terminal in [
            TerminalKind::Ghostty,
            TerminalKind::Iterm2,
            TerminalKind::Alacritty,
        ] {
            let plan = plan_keyboard_enhancement(false, terminal, true, &csi_u);
            assert_eq!(ansi_for(true, plan), "\x1b[>4;0m\x1b[>5u\x1b[>4;2m");
        }

        let xterm = TmuxKeyboardOptions {
            extended_keys: Some("on".into()),
            extended_keys_format: Some("xterm".into()),
        };
        for opts in [xterm, TmuxKeyboardOptions::default()] {
            for terminal in [
                TerminalKind::Ghostty,
                TerminalKind::Iterm2,
                TerminalKind::Alacritty,
                TerminalKind::Other,
            ] {
                let plan = plan_keyboard_enhancement(false, terminal, true, &opts);
                assert_eq!(ansi_for(true, plan), "\x1b[>4;0m\x1b[>5u");
                assert!(!plan.enable_modify_other_keys);
            }
        }
    }

    #[test]
    fn env_disable_override_skips_enhancement() {
        assert_eq!(parse_bool_env(Some("1")), Some(true));
        assert_eq!(parse_bool_env(Some("true")), Some(true));
        assert_eq!(parse_bool_env(Some("YES")), Some(true));
        assert_eq!(parse_bool_env(Some("0")), Some(false));
        assert_eq!(parse_bool_env(Some("false")), Some(false));
        assert_eq!(parse_bool_env(Some("No")), Some(false));
        assert_eq!(parse_bool_env(Some("maybe")), None);
        assert_eq!(parse_bool_env(None), None);

        let plan = plan_keyboard_enhancement(
            true,
            TerminalKind::Other,
            false,
            &TmuxKeyboardOptions::default(),
        );
        assert_eq!(plan.flags, None);
        assert!(!plan.enable_modify_other_keys);
        assert_eq!(ansi_for(false, plan), "");
    }

    #[test]
    fn detect_terminal_from_env_handles_direct_and_tmux_sessions() {
        assert_eq!(
            detect_terminal_from_env(env_lookup(&[("TERM_PROGRAM", "ghostty")])),
            TerminalKind::Ghostty
        );
        assert_eq!(
            detect_terminal_from_env(env_lookup(&[("TERM_PROGRAM", "iTerm.app")])),
            TerminalKind::Iterm2
        );
        assert_eq!(
            detect_terminal_from_env(env_lookup(&[("TERM_PROGRAM", "Alacritty")])),
            TerminalKind::Alacritty
        );
        // Non-tmux TERM_PROGRAM must prevent leaked outer terminal env vars from winning.
        assert_eq!(
            detect_terminal_from_env(env_lookup(&[
                ("TERM_PROGRAM", "kitty"),
                ("GHOSTTY_RESOURCES_DIR", "/tmp/ghostty"),
                ("ITERM_SESSION_ID", "w0t0p0:123"),
            ])),
            TerminalKind::Other
        );
        // Under tmux, fall through to outer terminal env vars.
        assert_eq!(
            detect_terminal_from_env(env_lookup(&[
                ("TERM_PROGRAM", "tmux"),
                ("GHOSTTY_RESOURCES_DIR", "/tmp/ghostty"),
            ])),
            TerminalKind::Ghostty
        );
        assert_eq!(
            detect_terminal_from_env(env_lookup(&[
                ("TERM_PROGRAM", "tmux"),
                ("ITERM_SESSION_ID", "w0t0p0:123"),
            ])),
            TerminalKind::Iterm2
        );
        assert_eq!(
            detect_terminal_from_env(env_lookup(&[
                ("TERM_PROGRAM", "tmux"),
                ("LC_TERMINAL", "iTerm2"),
            ])),
            TerminalKind::Iterm2
        );
        assert_eq!(
            detect_terminal_from_env(env_lookup(&[
                ("TERM_PROGRAM", "tmux"),
                ("ALACRITTY_SOCKET", "/tmp/alacritty.sock"),
            ])),
            TerminalKind::Alacritty
        );
        assert_eq!(
            detect_terminal_from_env(env_lookup(&[("TERM", "xterm-ghostty")])),
            TerminalKind::Ghostty
        );
        assert_eq!(
            detect_terminal_from_env(env_lookup(&[("TERM", "alacritty")])),
            TerminalKind::Alacritty
        );
        assert_eq!(
            detect_terminal_from_env(env_lookup(&[("TERM", "xterm-256color")])),
            TerminalKind::Other
        );
    }

    #[test]
    fn tmux_target_and_options_parsing_handle_edge_cases() {
        assert_eq!(
            tmux_target_from_env(Some("/tmp/tmux-1000/default,1234,2"), Some("%42")),
            Some("%42".into())
        );
        assert_eq!(
            tmux_target_from_env(Some("/tmp/tmux-1000/default,1234,2"), None),
            Some("$2:".into())
        );
        assert_eq!(
            tmux_target_from_env(Some("/tmp/tmux,with,comma,1234,7"), None),
            Some("$7:".into())
        );
        assert_eq!(tmux_target_from_env(Some("invalid"), None), None);
        assert_eq!(tmux_target_from_env(Some(",1234,7"), None), None);
        assert_eq!(tmux_target_from_env(Some("/tmp/sock,,7"), None), None);
        assert_eq!(tmux_target_from_env(Some("/tmp/sock,abc,7"), None), None);
        assert_eq!(tmux_target_from_env(Some("/tmp/sock,1234,abc"), None), None);

        assert_eq!(
            parse_tmux_options_output("on\tcsi-u\n"),
            TmuxKeyboardOptions {
                extended_keys: Some("on".into()),
                extended_keys_format: Some("csi-u".into()),
            }
        );
        assert_eq!(
            parse_tmux_options_output("off\t\r\n"),
            TmuxKeyboardOptions {
                extended_keys: Some("off".into()),
                extended_keys_format: None,
            }
        );
        assert_eq!(
            parse_tmux_options_output(""),
            TmuxKeyboardOptions::default()
        );
    }

    #[test]
    fn apply_keyboard_enhancement_records_push_before_partial_write_failure() {
        struct FailAfterFirstFlush {
            buf: Vec<u8>,
            flushes: usize,
        }

        impl Write for FailAfterFirstFlush {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.flushes >= 1 {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "boom"));
                }
                self.buf.extend_from_slice(data);
                Ok(data.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }

        let plan = KeyboardEnhancementPlan {
            flags: Some(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
            enable_modify_other_keys: true,
        };
        let mut writer = FailAfterFirstFlush {
            buf: Vec::new(),
            flushes: 0,
        };
        let mut pushed = false;
        let mut mok = false;
        let err =
            apply_keyboard_enhancement(&mut writer, false, plan, || pushed = true, || mok = true)
                .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(writer.buf, b"\x1b[>1u");
        assert!(
            pushed,
            "push must be recorded once PushKeyboardEnhancementFlags succeeds"
        );
        assert!(!mok, "modifyOtherKeys failed before enabling");
    }

    #[test]
    fn restore_keyboard_enhancement_pops_in_lifo_order() {
        for (pushed, modify_other_keys, expected) in [
            (true, true, "\x1b[>4;0m\x1b[<1u"),
            (true, false, "\x1b[<1u"),
            (false, true, "\x1b[>4;0m"),
            (false, false, ""),
        ] {
            let mut out = Vec::new();
            restore_keyboard_enhancement_with(&mut out, pushed, modify_other_keys);
            assert_eq!(
                String::from_utf8(out).unwrap(),
                expected,
                "pushed={pushed} modify_other_keys={modify_other_keys}"
            );
        }
    }
}
