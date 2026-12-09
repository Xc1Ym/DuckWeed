//! Terminal-level session status: the tab indicator and title mark.
//!
//! Duckweed reports "waiting on you" through the terminal itself instead of
//! posting desktop notifications, following Claude Code's approach:
//!
//! - iTerm2 draws a coloured status dot and text from `OSC 21337`;
//! - terminals that implement the Program Status Protocol read `OSC 7501`
//!   (`state=blocked:kind=permission` while an approval is open);
//! - the window title carries a mark everywhere else (`✳` while waiting,
//!   `◐` while working), so a background tab still shows the state.
//!
//! Every sequence is best effort: terminals ignore what they do not know, so
//! no capability probe is required. tmux needs a DCS passthrough for the two
//! OSC protocols; the title is handled by tmux itself.

use std::io::{self, Write};

/// What the session is doing, as shown by the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SessionStatus {
    Idle,
    Busy,
    /// An approval, plan offer or trust prompt waits for the user.
    Waiting,
}

impl SessionStatus {
    /// `state` value of the Program Status Protocol (OSC 7501).
    fn program_state(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Busy => "working",
            Self::Waiting => "blocked",
        }
    }

    /// Mark placed before the window title. `None` keeps the bare title.
    fn title_mark(self) -> Option<&'static str> {
        match self {
            Self::Idle => None,
            Self::Busy => Some("◐"),
            Self::Waiting => Some("🔴"),
        }
    }

    /// Movement suffix after the mark, so a plain title reads as a sentence.
    fn title_suffix(self) -> &'static str {
        match self {
            Self::Idle => "",
            Self::Busy => " · 执行中",
            Self::Waiting => " · 等待审批",
        }
    }

    /// iTerm2 tab status: (indicator colour, text, text colour).
    fn iterm_status(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Idle => ("#00d75f", "空闲", "#888888"),
            Self::Busy => ("#ff9500", "执行中…", "#ff9500"),
            Self::Waiting => ("#5f87ff", "等待审批", "#5f87ff"),
        }
    }
}

/// Which terminal features are known to be available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Profile {
    iterm2: bool,
    /// Apple Terminal has no status protocol; it uses the bell instead.
    apple_terminal: bool,
    /// Windows consoles and Windows Terminal also have no status protocol.
    windows: bool,
    tmux: bool,
}

impl Profile {
    fn sniff() -> Self {
        Self::classify(
            &std::env::var("TERM_PROGRAM").unwrap_or_default(),
            &std::env::var("LC_TERMINAL").unwrap_or_default(),
            std::env::var_os("TMUX").is_some(),
            cfg!(windows),
        )
    }

    fn classify(term_program: &str, lc_terminal: &str, tmux: bool, windows: bool) -> Self {
        Self {
            iterm2: term_program.eq_ignore_ascii_case("iTerm.app")
                || lc_terminal.to_ascii_lowercase().contains("iterm"),
            apple_terminal: term_program.eq_ignore_ascii_case("Apple_Terminal"),
            windows,
            tmux,
        }
    }
}

/// Writes the session state to the terminal that owns stdout.
pub(super) struct StatusLine {
    profile: Profile,
    /// Bare application title; marks are prefixed to it.
    title: String,
    last: Option<SessionStatus>,
    enabled: bool,
}

impl StatusLine {
    pub(super) fn new(title: impl Into<String>) -> Self {
        Self {
            profile: Profile::sniff(),
            title: title.into(),
            last: None,
            enabled: !cfg!(test),
        }
    }

    /// Publish one state, skipping the write when it did not change.
    pub(super) fn update(&mut self, status: SessionStatus) {
        if !self.enabled || self.last == Some(status) {
            return;
        }
        self.last = Some(status);
        write(&sequences(self.profile, &self.title, status));
    }

    /// Remove the status and restore the bare title.
    pub(super) fn reset(&mut self) {
        if !self.enabled {
            return;
        }
        self.last = None;
        write(&clear_sequences(self.profile, &self.title));
    }
}

/// Escape sequences for one state: OSC 7501, optional iTerm2 tab status, title.
fn sequences(profile: Profile, title: &str, status: SessionStatus) -> String {
    let mut out = String::new();

    // Apple Terminal and Windows consoles implement neither status protocol.
    // Their native attention cue is the bell character: Terminal.app can flash
    // the window or bounce the Dock icon, and Windows Terminal can flash its
    // taskbar button (`bellStyle`), and both can beep.
    if profile.apple_terminal || profile.windows {
        if status == SessionStatus::Waiting {
            out.push('\x07');
        }
        out.push_str(&window_title(title, status));
        return out;
    }

    let mut state = format!("state={}:app=duckweed", status.program_state());
    if status == SessionStatus::Waiting {
        state.push_str(":kind=permission");
    }
    out.push_str(&osc(7501, &state, profile.tmux));

    if profile.iterm2 {
        let (indicator, text, color) = status.iterm_status();
        let payload = format!("indicator={indicator};status={text};status-color={color}");
        out.push_str(&osc(21337, &payload, profile.tmux));
    }

    out.push_str(&window_title(title, status));
    out
}

/// Clear both status protocols and restore the bare title.
fn clear_sequences(profile: Profile, title: &str) -> String {
    if profile.apple_terminal || profile.windows {
        return format!("\x1b]0;{title}\x1b\\");
    }
    let mut out = osc(7501, "state=clear", profile.tmux);
    if profile.iterm2 {
        out.push_str(&osc(
            21337,
            "indicator=;status=;status-color=",
            profile.tmux,
        ));
    }
    out.push_str(&format!("\x1b]0;{title}\x1b\\"));
    out
}

fn window_title(title: &str, status: SessionStatus) -> String {
    match status.title_mark() {
        Some(mark) => format!("\x1b]0;{mark} {title}{}\x1b\\", status.title_suffix()),
        None => format!("\x1b]0;{title}\x1b\\"),
    }
}

/// One OSC sequence, optionally wrapped for tmux passthrough.
fn osc(code: u16, payload: &str, tmux: bool) -> String {
    let sequence = format!("\x1b]{code};{payload}\x1b\\");
    if !tmux {
        return sequence;
    }
    let escaped = sequence.replace('\x1b', "\x1b\x1b");
    format!("\x1bPtmux;{escaped}\x1b\\")
}

fn write(sequence: &str) {
    let mut out = io::stdout().lock();
    let _ = out
        .write_all(sequence.as_bytes())
        .and_then(|()| out.flush());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain() -> Profile {
        Profile {
            iterm2: false,
            apple_terminal: false,
            windows: false,
            tmux: false,
        }
    }

    #[test]
    fn waiting_is_blocked_and_names_the_permission() {
        let text = sequences(plain(), "Duckweed", SessionStatus::Waiting);
        assert!(
            text.contains("\x1b]7501;state=blocked:app=duckweed:kind=permission\x1b\\"),
            "{text:?}"
        );
        assert!(
            text.contains("\x1b]0;🔴 Duckweed · 等待审批\x1b\\"),
            "{text:?}"
        );
    }

    #[test]
    fn busy_and_idle_use_their_own_program_states() {
        let busy = sequences(plain(), "Duckweed", SessionStatus::Busy);
        assert!(busy.contains("state=working:app=duckweed"), "{busy:?}");
        assert!(
            busy.contains("\x1b]0;◐ Duckweed · 执行中\x1b\\"),
            "{busy:?}"
        );

        let idle = sequences(plain(), "Duckweed", SessionStatus::Idle);
        assert!(idle.contains("state=idle:app=duckweed"), "{idle:?}");
        assert!(idle.contains("\x1b]0;Duckweed\x1b\\"), "{idle:?}");
    }

    #[test]
    fn iterm2_gets_a_status_dot_and_text() {
        let profile = Profile {
            iterm2: true,
            apple_terminal: false,
            windows: false,
            tmux: false,
        };
        let waiting = sequences(profile, "Duckweed", SessionStatus::Waiting);
        assert!(
            waiting.contains(
                "\x1b]21337;indicator=#5f87ff;status=等待审批;status-color=#5f87ff\x1b\\"
            ),
            "{waiting:?}"
        );

        let busy = sequences(profile, "Duckweed", SessionStatus::Busy);
        assert!(
            busy.contains("\x1b]21337;indicator=#ff9500;status=执行中…;status-color=#ff9500\x1b\\"),
            "{busy:?}"
        );

        let idle = sequences(profile, "Duckweed", SessionStatus::Idle);
        assert!(
            idle.contains("\x1b]21337;indicator=#00d75f;status=空闲;status-color=#888888\x1b\\"),
            "{idle:?}"
        );
    }

    #[test]
    fn tmux_wraps_osc_but_not_the_title() {
        let profile = Profile {
            iterm2: true,
            apple_terminal: false,
            windows: false,
            tmux: true,
        };
        let text = sequences(profile, "Duckweed", SessionStatus::Waiting);
        assert!(text.starts_with("\x1bPtmux;\x1b\x1b]7501;"), "{text:?}");
        assert!(text.contains("\x1bPtmux;\x1b\x1b]21337;"), "{text:?}");
        assert!(
            text.contains("\x1b]0;🔴 Duckweed · 等待审批\x1b\\"),
            "{text:?}"
        );
    }

    #[test]
    fn terminals_are_classified_from_the_environment() {
        let apple = Profile::classify("Apple_Terminal", "", false, false);
        assert!(apple.apple_terminal);
        assert!(!apple.iterm2);

        let iterm = Profile::classify("iTerm.app", "", false, false);
        assert!(iterm.iterm2);
        assert!(!iterm.apple_terminal);

        let tmux_iterm = Profile::classify("tmux", "iTerm2", true, false);
        assert!(tmux_iterm.iterm2 && tmux_iterm.tmux);

        let windows = Profile::classify("Windows_Terminal", "", false, true);
        assert!(windows.windows);
    }

    #[test]
    fn apple_terminal_rings_once_while_waiting() {
        let profile = Profile {
            iterm2: false,
            apple_terminal: true,
            windows: false,
            tmux: false,
        };
        let waiting = sequences(profile, "Duckweed", SessionStatus::Waiting);
        assert!(waiting.starts_with('\x07'), "{waiting:?}");
        assert!(
            waiting.contains("\x1b]0;🔴 Duckweed · 等待审批\x1b\\"),
            "{waiting:?}"
        );
        assert!(!waiting.contains("7501"), "{waiting:?}");

        let busy = sequences(profile, "Duckweed", SessionStatus::Busy);
        assert!(!busy.contains('\x07'), "only waiting rings: {busy:?}");
        assert!(
            busy.contains("\x1b]0;◐ Duckweed · 执行中\x1b\\"),
            "{busy:?}"
        );

        let cleared = clear_sequences(profile, "Duckweed");
        assert_eq!(cleared, "\x1b]0;Duckweed\x1b\\");
    }

    #[test]
    fn windows_rings_once_while_waiting() {
        let profile = Profile {
            iterm2: false,
            apple_terminal: false,
            windows: true,
            tmux: false,
        };
        let waiting = sequences(profile, "Duckweed", SessionStatus::Waiting);
        assert!(waiting.starts_with('\x07'), "{waiting:?}");
        assert!(
            waiting.contains("\x1b]0;🔴 Duckweed · 等待审批\x1b\\"),
            "{waiting:?}"
        );
        assert!(!waiting.contains("7501"), "{waiting:?}");

        let busy = sequences(profile, "Duckweed", SessionStatus::Busy);
        assert!(!busy.contains('\x07'), "only waiting rings: {busy:?}");

        assert_eq!(
            clear_sequences(profile, "Duckweed"),
            "\x1b]0;Duckweed\x1b\\"
        );
    }

    #[test]
    fn clearing_removes_the_status_and_restores_the_title() {
        let profile = Profile {
            iterm2: true,
            apple_terminal: false,
            windows: false,
            tmux: false,
        };
        let text = clear_sequences(profile, "Duckweed");
        assert!(text.contains("state=clear"), "{text:?}");
        assert!(
            text.contains("\x1b]21337;indicator=;status=;status-color=\x1b\\"),
            "{text:?}"
        );
        assert!(text.ends_with("\x1b]0;Duckweed\x1b\\"), "{text:?}");
    }

    #[test]
    fn unit_tests_never_write_to_the_terminal() {
        // `StatusLine::new` disables writes under `cfg(test)`; calling every
        // method must therefore be a no-op.
        let mut status = StatusLine::new("Duckweed");
        status.update(SessionStatus::Waiting);
        status.update(SessionStatus::Idle);
        status.reset();
    }
}
