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

pub const SHIM_DIAGNOSTIC: &str = "Ubuntu GUI target: Ubuntu 24.04 x86_64 GNOME (X11 or Wayland); requires WebKitGTK 4.1, a graphical runtime and a GUI-enabled build (not yet provided).";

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
            missing.push("WebKitGTK 4.1");
        }
        if self.graphical_runtime != Verification::Verified {
            missing.push("graphical runtime");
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
    fn prerequisites_distinguish_manual_gui_from_automatic_session_policy() {
        let mut facts = GuiPrerequisites::default();
        assert_eq!(facts.missing().len(), 4);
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
    }
}
