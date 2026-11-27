//! Which kernel are we tweaking: Linux, or Darwin's XNU.
//!
//! The two are not variations on a theme. Linux has Kconfig, a single `.config`
//! and `make olddefconfig` to make it consistent. XNU has none of that: its
//! compile-time options live in BSD-style `config/MASTER*` files, and most of
//! what a person can actually change on a running Mac is runtime state -
//! `sysctl` values and the `boot-args` string in NVRAM.
//!
//! So each platform gets its own catalog, its own notion of a "config", and its
//! own build engine. What they share is everything above that: the tweak model
//! (a knob a human can reason about, expanding into symbols), conflict
//! reporting, `.kernel` files, the job runner and the GUI.
//!
//! One rule holds on both: you can only build a kernel on the kind of machine
//! it is for. kbuild cross-compiles between CPUs, not between kernels, and XNU
//! needs Xcode and an Apple SDK. kertweaker says so up front rather than
//! letting a build discover it.

use crate::json::Json;
use std::process::Command;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Platform {
    #[default]
    Linux,
    Darwin,
}

pub const ALL: &[Platform] = &[Platform::Linux, Platform::Darwin];

impl Platform {
    /// `"linux"` or `"darwin"`, as used in `.kernel` files, the API and the CLI.
    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Linux => "linux",
            Platform::Darwin => "darwin",
        }
    }

    /// Accepts the spellings a person might reasonably type, plus `uname -s`.
    pub fn parse(s: &str) -> Option<Platform> {
        match s.trim().to_ascii_lowercase().as_str() {
            "linux" | "gnu/linux" => Some(Platform::Linux),
            "darwin" | "macos" | "mac" | "osx" | "mac os x" | "xnu" => Some(Platform::Darwin),
            _ => None,
        }
    }

    /// What the thing being built is called.
    pub fn kernel_name(self) -> &'static str {
        match self {
            Platform::Linux => "Linux",
            Platform::Darwin => "XNU",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Platform::Linux => "Linux",
            Platform::Darwin => "Darwin (XNU)",
        }
    }

    /// The name of the compile-time config language, for messages.
    pub fn config_language(self) -> &'static str {
        match self {
            Platform::Linux => "Kconfig",
            Platform::Darwin => "XNU MASTER options",
        }
    }

    /// Can tweaks be applied to the kernel that is already running, without a
    /// compiler? On Darwin most of them can: `sysctl` and `boot-args` are
    /// runtime state. On Linux a `.config` only means anything at build time.
    pub fn has_runtime_tunables(self) -> bool {
        matches!(self, Platform::Darwin)
    }

    /// Is this the platform we are running on? Only then can its kernel be
    /// built here.
    pub fn is_host(self) -> bool {
        self == host()
    }

    pub fn to_json(self) -> Json {
        Json::obj(vec![
            ("id", Json::s(self.as_str())),
            ("label", Json::s(self.label())),
            ("kernel", Json::s(self.kernel_name())),
            ("config_language", Json::s(self.config_language())),
            ("runtime_tunables", Json::b(self.has_runtime_tunables())),
            ("host", Json::b(self.is_host())),
        ])
    }
}

/// The platform this copy of kertweaker is running on.
///
/// Compiled in, not probed: a Linux binary cannot be running on Darwin. The
/// `uname -s` fallback only matters on a target neither `cfg` covers, and is
/// cheap enough to leave in rather than guess.
pub fn host() -> Platform {
    if cfg!(target_os = "macos") {
        return Platform::Darwin;
    }
    if cfg!(target_os = "linux") {
        return Platform::Linux;
    }
    Command::new("uname")
        .arg("-s")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| Platform::parse(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

/// Why a platform's kernel cannot be built here, if it cannot.
///
/// Building a kernel for the other platform is not a missing feature that could
/// be added: kbuild needs a Linux tree and GNU toolchain, XNU needs Xcode and
/// an Apple SDK that only ships on macOS.
pub fn build_blocker(target: Platform) -> Option<String> {
    if target.is_host() {
        return None;
    }
    Some(format!(
        "{} kernels can only be built on {}, and this is {}. \
         You can still edit the recipe here and save a .kernel file to build there.",
        target.kernel_name(),
        target.label(),
        host().label(),
    ))
}

pub fn to_json() -> Json {
    Json::obj(vec![
        ("host", Json::s(host().as_str())),
        (
            "platforms",
            Json::arr(ALL.iter().map(|p| p.to_json()).collect()),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_a_person_might_type_are_accepted() {
        for s in ["linux", "Linux", "GNU/Linux", " linux "] {
            assert_eq!(Platform::parse(s), Some(Platform::Linux), "{s:?}");
        }
        for s in ["darwin", "Darwin", "macos", "macOS", "osx", "xnu", "mac"] {
            assert_eq!(Platform::parse(s), Some(Platform::Darwin), "{s:?}");
        }
        for s in ["", "windows", "plan9", "freebsd", "nonsense"] {
            assert_eq!(Platform::parse(s), None, "{s:?}");
        }
    }

    #[test]
    fn the_wire_name_round_trips() {
        for p in ALL {
            assert_eq!(Platform::parse(p.as_str()), Some(*p));
            assert!(!p.label().is_empty());
            assert!(!p.kernel_name().is_empty());
            assert!(!p.config_language().is_empty());
        }
        // Default is Linux, which is what a .kernel file with no platform
        // field means and what the API assumes when none is given.
        assert_eq!(Platform::default(), Platform::Linux);
    }

    #[test]
    fn only_darwin_has_runtime_tunables() {
        // Not a quirk of the implementation: a Linux `.config` only means
        // anything at build time, while a sysctl is live state.
        assert!(Platform::Darwin.has_runtime_tunables());
        assert!(!Platform::Linux.has_runtime_tunables());
    }

    #[test]
    fn exactly_one_platform_is_the_host() {
        let hosts: Vec<Platform> = ALL.iter().copied().filter(|p| p.is_host()).collect();
        assert_eq!(hosts, vec![host()]);
    }

    #[test]
    fn the_other_platform_is_blocked_with_somewhere_to_go() {
        assert!(build_blocker(host()).is_none());
        for p in ALL.iter().filter(|p| !p.is_host()) {
            let why = build_blocker(*p).expect("a non-host platform is blocked");
            assert!(why.contains(p.kernel_name()), "{why}");
            assert!(why.contains(host().label()), "{why}");
            // A refusal that does not say what can still be done is just a
            // dead end.
            assert!(why.contains(".kernel"), "{why}");
        }
    }

    #[test]
    fn the_json_the_ui_reads_is_complete() {
        let doc = to_json();
        assert_eq!(
            doc.get("host").and_then(crate::json::Json::as_str),
            Some(host().as_str())
        );
        let list = doc
            .get("platforms")
            .and_then(crate::json::Json::as_array)
            .unwrap();
        assert_eq!(list.len(), ALL.len());
        for row in list {
            for key in [
                "id",
                "label",
                "kernel",
                "config_language",
                "runtime_tunables",
                "host",
            ] {
                assert!(row.get(key).is_some(), "a platform row is missing {key}");
            }
        }
        assert!(crate::json::parse(&doc.to_string()).is_ok());
    }
}
