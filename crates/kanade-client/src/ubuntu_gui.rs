//! Passive Ubuntu desktop policy. No environment discovery, process launch or package mutation.

use crate::session::{Environment, Verification};

use crate::session::{
    AutomaticDelivery, Freshness, GuiSessionFacts, GuiTarget, automatic_delivery,
};

/// Independent logind and desktop/helper observations. Unknown or conflicting
/// observations must remain unknown/rejected, rather than inferred from argv or
/// environment variables. The caller verifies identity and freshness.
#[derive(Debug, Default)]
pub struct SessionEvidence {
    pub target: Option<GuiTarget>,
    pub environment: Environment,
    pub seat0: Verification,
    pub local: Verification,
    pub active: Verification,
    pub graphical_user: Verification,
    pub unique: Verification,
    pub logind_unlocked: Verification,
    pub desktop_unlocked: Verification,
    pub freshness: Freshness,
}

fn concordant(evidence: &[Verification]) -> Verification {
    if evidence.contains(&Verification::Rejected) {
        Verification::Rejected
    } else if evidence.iter().all(|v| *v == Verification::Verified) {
        Verification::Verified
    } else {
        Verification::Unknown
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionType {
    X11,
    Wayland,
    Other,
}

/// One session from a complete, trusted logind-style enumeration.
/// Lock evidence from the desktop helper must refer to the same target.
#[derive(Debug)]
pub struct LoginSession {
    pub target: GuiTarget,
    pub seat: Option<String>,
    pub session_type: SessionType,
    pub local: Verification,
    pub active: Verification,
    pub graphical_user: Verification,
    pub logind_unlocked: Verification,
    pub desktop_unlocked: Verification,
}

pub fn session_evidence(
    uid: u32,
    supported_host: Verification,
    sessions: &[LoginSession],
    freshness: Freshness,
) -> SessionEvidence {
    let mut evidence = SessionEvidence {
        freshness,
        ..Default::default()
    };
    if supported_host != Verification::Verified {
        evidence.environment = Environment::Unsupported;
        return evidence;
    }
    // Count before considering activity, locality, seat0 or lock state. A
    // background, remote or seatless GUI session must not win by exclusion.
    let mut candidates = sessions.iter().filter_map(|s| {
        if s.target.uid != uid {
            return None;
        }
        let environment = match s.session_type {
            SessionType::X11 => Environment::Ubuntu2404X86_64GnomeX11,
            SessionType::Wayland => Environment::Ubuntu2404X86_64GnomeWayland,
            SessionType::Other => return None,
        };
        Some((s, environment))
    });
    let Some((session, environment)) = candidates.next() else {
        evidence.unique = Verification::Rejected;
        return evidence;
    };
    if candidates.next().is_some() {
        evidence.unique = Verification::Rejected;
        return evidence;
    }
    SessionEvidence {
        target: Some(session.target.clone()),
        environment,
        seat0: if session.seat.as_deref() == Some("seat0") {
            Verification::Verified
        } else {
            Verification::Rejected
        },
        local: session.local,
        active: session.active,
        graphical_user: session.graphical_user,
        unique: Verification::Verified,
        logind_unlocked: session.logind_unlocked,
        desktop_unlocked: session.desktop_unlocked,
        freshness,
    }
}

impl SessionEvidence {
    pub fn delivery(&self, target: &GuiTarget) -> AutomaticDelivery {
        automatic_delivery(
            target,
            &GuiSessionFacts {
                target: self.target.clone(),
                environment: match self.environment {
                    Environment::Ubuntu2404X86_64GnomeX11
                    | Environment::Ubuntu2404X86_64GnomeWayland => self.environment,
                    _ => Environment::Unsupported,
                },
                local_active_gui: concordant(&[
                    self.seat0,
                    self.local,
                    self.active,
                    self.graphical_user,
                ]),
                unique: self.unique,
                unlocked: concordant(&[self.logind_unlocked, self.desktop_unlocked]),
                freshness: self.freshness,
            },
        )
    }

    /// Normal login/restoration additionally honors both independent vetoes.
    /// Missing Quit evidence is not evidence that the user has not quit.
    pub fn normal_start_allowed(
        &self,
        target: &GuiTarget,
        user: DesktopEntry<'_>,
        system: DesktopEntry<'_>,
        not_quit: Verification,
    ) -> bool {
        self.delivery(target) == AutomaticDelivery::Eligible
            && autostart_enabled(user, system)
            && not_quit == Verification::Verified
    }
}

/// Prerequisites verified by a future desktop adapter, not inferred from DISPLAY.
#[derive(Debug, Default)]
pub struct GuiPrerequisites {
    pub environment: Environment,
    pub webkitgtk: Verification,
    pub graphical_runtime: Verification,
    pub gui_build: bool,
}

pub const SHIM_DIAGNOSTIC: &str = "Ubuntu GUI target: Ubuntu 24.04 x86_64 GNOME (X11 or Wayland); requires libwebkit2gtk-4.1-0 (WebKitGTK 4.1), libgtk-3-0t64 (GTK 3), a graphical runtime and a GUI-enabled build (not yet provided).";

impl GuiPrerequisites {
    /// Manual GUI use does not require automatic delivery eligibility.
    pub fn missing(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if !matches!(
            self.environment,
            Environment::Ubuntu2404X86_64GnomeX11 | Environment::Ubuntu2404X86_64GnomeWayland
        ) {
            missing.push("Ubuntu 24.04 x86_64 GNOME (X11 or Wayland)");
        }
        if self.webkitgtk != Verification::Verified {
            missing.push("libwebkit2gtk-4.1-0");
        }
        if self.graphical_runtime != Verification::Verified {
            missing.push("libgtk-3-0t64 (graphical runtime)");
        }
        if !self.gui_build {
            missing.push("GUI-enabled build");
        }
        missing
    }
}

/// Read results from the target user's XDG config directory and the package
/// directory. Only a verified absence permits falling back to the next entry.
/// No file is written, removed or copied by this policy.
#[derive(Debug, Clone, Copy)]
pub enum DesktopEntry<'a> {
    Absent,
    Readable(&'a str),
    Unverified,
}

/// The user entry shadows the package entry, even when disabled or malformed.
/// This evaluates opt-out only; other desktop-entry launch restrictions and
/// session eligibility must independently be satisfied before any launch.
pub fn autostart_enabled(user: DesktopEntry<'_>, system: DesktopEntry<'_>) -> bool {
    let entry = match user {
        DesktopEntry::Absent => system,
        entry => entry,
    };
    match entry {
        DesktopEntry::Readable(text) => parse_optout(text).unwrap_or(false),
        _ => false,
    }
}

fn parse_optout(text: &str) -> Option<bool> {
    let mut in_entry = false;
    let mut seen_entry = false;
    let mut hidden = None;
    let mut enabled = None;
    let mut keys = std::collections::HashSet::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(group) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if group.is_empty() || group.contains(['[', ']']) {
                return None;
            }
            in_entry = group == "Desktop Entry";
            if in_entry && seen_entry {
                return None;
            }
            seen_entry |= in_entry;
            continue;
        }
        let (key, value) = line.split_once('=')?;
        if !seen_entry
            || key.is_empty()
            || key.contains(char::is_whitespace)
            || value.contains('\0')
        {
            return None;
        }
        if !in_entry {
            continue;
        }
        if !keys.insert(key) {
            return None;
        }
        let field = match key {
            "Hidden" => &mut hidden,
            "X-GNOME-Autostart-enabled" => &mut enabled,
            _ => continue,
        };
        *field = Some(match value {
            "true" => true,
            "false" => false,
            _ => return None,
        });
    }
    // An empty or unrelated group is not an affirmative opt-in.
    if !seen_entry || (!keys.contains("Exec") && hidden != Some(true) && enabled != Some(false)) {
        return None;
    }
    Some(hidden != Some(true) && enabled != Some(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use DesktopEntry::*;

    #[test]
    fn only_verified_local_unique_unlocked_sessions_allow_normal_start() {
        use Verification::*;
        let target = GuiTarget {
            uid: 1001,
            session_id: "gui".into(),
        };
        let good = || SessionEvidence {
            target: Some(target.clone()),
            environment: Environment::Ubuntu2404X86_64GnomeWayland,
            seat0: Verified,
            local: Verified,
            active: Verified,
            graphical_user: Verified,
            unique: Verified,
            logind_unlocked: Verified,
            desktop_unlocked: Verified,
            freshness: Freshness::Current,
        };
        let system = Readable("[Desktop Entry]\nExec=kanade-client --tray");
        let allowed =
            |facts: &SessionEvidence| facts.normal_start_allowed(&target, Absent, system, Verified);
        assert!(allowed(&good()));
        assert!(allowed(&SessionEvidence {
            environment: Environment::Ubuntu2404X86_64GnomeX11,
            ..good()
        }));
        for v in [Unknown, Rejected] {
            for facts in [
                SessionEvidence { seat0: v, ..good() },
                SessionEvidence { local: v, ..good() },
                SessionEvidence {
                    active: v,
                    ..good()
                },
                SessionEvidence {
                    graphical_user: v,
                    ..good()
                },
                SessionEvidence {
                    unique: v,
                    ..good()
                },
                SessionEvidence {
                    logind_unlocked: v,
                    ..good()
                },
                SessionEvidence {
                    desktop_unlocked: v,
                    ..good()
                },
            ] {
                assert!(!allowed(&facts), "{facts:?}");
            }
            assert!(!good().normal_start_allowed(&target, Absent, system, v));
        }
        for facts in [
            SessionEvidence {
                freshness: Freshness::Stale,
                ..good()
            },
            SessionEvidence {
                freshness: Freshness::Unknown,
                ..good()
            },
            SessionEvidence {
                target: Some(GuiTarget {
                    uid: 1002,
                    ..target.clone()
                }),
                ..good()
            },
            SessionEvidence {
                target: None,
                ..good()
            },
            SessionEvidence {
                environment: Environment::Unsupported,
                ..good()
            },
        ] {
            assert!(!allowed(&facts), "{facts:?}");
        }
        assert!(!good().normal_start_allowed(
            &target,
            Readable("[Desktop Entry]\nHidden=true"),
            system,
            Verified
        ));
    }

    #[test]
    fn enumeration_requires_unique_gui_session_on_seat0() {
        use Verification::*;
        let session = |id: &str| LoginSession {
            target: GuiTarget {
                uid: 1001,
                session_id: id.into(),
            },
            seat: Some("seat0".into()),
            session_type: SessionType::Wayland,
            local: Verified,
            active: Verified,
            graphical_user: Verified,
            logind_unlocked: Verified,
            desktop_unlocked: Verified,
        };
        let target = session("gui").target;
        let resolve = |sessions: &[LoginSession]| {
            session_evidence(target.uid, Verified, sessions, Freshness::Current)
        };
        for supported_host in [Unknown, Rejected] {
            let facts = session_evidence(
                target.uid,
                supported_host,
                &[session("gui")],
                Freshness::Current,
            );
            assert_eq!(facts.environment, Environment::Unsupported);
            assert_ne!(facts.delivery(&target), AutomaticDelivery::Eligible);
        }
        for session_type in [SessionType::X11, SessionType::Wayland] {
            let good = LoginSession {
                session_type,
                ..session("gui")
            };
            let mut foreign = session("foreign");
            foreign.target.uid += 1;
            let tty = LoginSession {
                session_type: SessionType::Other,
                ..session("tty")
            };
            let headless = LoginSession {
                seat: None,
                session_type: SessionType::Other,
                ..session("headless")
            };
            assert_eq!(
                resolve(&[good, foreign, tty, headless]).delivery(&target),
                AutomaticDelivery::Eligible
            );
        }
        for second in [
            session("other"),
            LoginSession {
                active: Rejected,
                seat: Some("seat1".into()),
                ..session("background")
            },
            LoginSession {
                seat: None,
                session_type: SessionType::X11,
                local: Rejected,
                ..session("remote")
            },
            LoginSession {
                seat: None,
                ..session("seatless")
            },
            session("gui"),
        ] {
            let evidence = resolve(&[session("gui"), second]);
            assert_eq!(evidence.unique, Rejected);
            assert!(evidence.target.is_none());
            assert_ne!(evidence.delivery(&target), AutomaticDelivery::Eligible);
        }
        assert!(resolve(&[]).target.is_none());
        assert_ne!(
            resolve(&[LoginSession {
                seat: None,
                ..session("gui")
            }])
            .delivery(&target),
            AutomaticDelivery::Eligible
        );
        assert_ne!(
            resolve(&[LoginSession {
                desktop_unlocked: Unknown,
                ..session("gui")
            }])
            .delivery(&target),
            AutomaticDelivery::Eligible
        );
    }

    #[test]
    fn prerequisites_distinguish_manual_gui_from_automatic_session_policy() {
        let mut facts = GuiPrerequisites::default();
        assert_eq!(
            facts.missing(),
            [
                "Ubuntu 24.04 x86_64 GNOME (X11 or Wayland)",
                "libwebkit2gtk-4.1-0",
                "libgtk-3-0t64 (graphical runtime)",
                "GUI-enabled build",
            ]
        );
        for environment in [
            Environment::Ubuntu2404X86_64GnomeX11,
            Environment::Ubuntu2404X86_64GnomeWayland,
        ] {
            facts.environment = environment;
            facts.webkitgtk = Verification::Verified;
            facts.graphical_runtime = Verification::Verified;
            facts.gui_build = false;
            assert_eq!(facts.missing(), ["GUI-enabled build"]);
            facts.gui_build = true;
            assert!(facts.missing().is_empty());
        }
    }

    #[test]
    fn user_optout_survives_package_entry_replacement() {
        let old = Readable("[Desktop Entry]\nType=Application\nExec=kanade-client --tray");
        let new = Readable(
            "[Desktop Entry]\nType=Application\nName=Kanade Client\nExec=/usr/bin/kanade-client --tray",
        );
        for system in [old, new] {
            assert!(autostart_enabled(Absent, system));
            for user in [
                Readable("[Desktop Entry]\nHidden=true"),
                Readable("[Desktop Entry]\nX-GNOME-Autostart-enabled=false"),
                Readable("[Desktop Entry]\nHidden=maybe"),
                Readable("[Desktop Entry]\nExec=client\nHidden=true\nHidden=false"),
                Readable("[Desktop Entry]\ninvalid line"),
                Readable(""),
                Unverified,
            ] {
                assert!(!autostart_enabled(user, system), "{user:?}");
            }
        }
        assert!(autostart_enabled(
            old,
            Readable("[Desktop Entry]\nHidden=true")
        ));
        assert!(!autostart_enabled(Absent, Absent));
        assert!(!autostart_enabled(Absent, Unverified));
    }

    #[test]
    fn malformed_user_override_never_falls_back_to_enabled_package_entry() {
        let system = Readable("[Desktop Entry]\nExec=kanade-client --tray");
        for malformed in [
            "[Desktop Entry]\nExec=client\n[]",
            "[Desktop Entry]\nExec=client\n[Bad[Group]]",
            "[Desktop Entry]\nExec=client\n[Desktop Entry]\nHidden=false",
            "Hidden=false\n[Desktop Entry]\nExec=client",
            "[Desktop Entry]\nExec=client\n=false",
            "[Desktop Entry]\nExec=client\nInvalid Key=false",
            "[Desktop Entry]\nExec=client\0",
            "[Desktop Entry]\nName=Client",
        ] {
            assert!(
                !autostart_enabled(Readable(malformed), system),
                "{malformed:?}"
            );
        }
    }

    #[test]
    fn explicit_opt_in_and_other_groups_are_interpreted_independently() {
        let system = Readable("[Desktop Entry]\nHidden=true");
        let user = Readable(
            "# User override\n\n[Desktop Entry]\nExec=client\nHidden=false\nX-GNOME-Autostart-enabled=true\n[Desktop Action Test]\nHidden=true",
        );
        assert!(autostart_enabled(user, system));
    }
}
