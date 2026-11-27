//! Darwin support: tuning the kernel a Mac is running, and building XNU.
//!
//! The split matters, so it is worth stating plainly. On Linux every tweak in
//! kertweaker is a build-time decision, and the only way to get one is to
//! compile a kernel. On Darwin most of the useful knobs are runtime state you
//! can change in a second, and the compile-time ones are the harder, rarer
//! case. So the Darwin side offers two things:
//!
//! - **Tunables.** `sysctl` values and `boot-args`, read from the running
//!   system, changed with commands kertweaker shows you, and verified by
//!   reading them back. No compiler involved.
//! - **An XNU build.** Apple publishes XNU per OS release. kertweaker can
//!   fetch a tagged tree, edit its `config/MASTER` options, and build it with
//!   Xcode. Whether the result can be *booted* is a separate question, and the
//!   answer on a modern Mac is "only with the machine's security turned down".
//!
//! Nothing here installs a kernel or writes to NVRAM by itself.

pub mod build;
pub mod catalog;
pub mod system;
pub mod tunables;
pub mod xnu;

use crate::catalog::{Requirement, Resolved};
use std::collections::BTreeMap;

/// Resolve Darwin selections into a fragment, the same way the Linux side
/// resolves Kconfig selections.
pub fn resolve(selections: &BTreeMap<String, String>, extra: &str) -> Resolved {
    resolve_full(selections, &[], extra)
}

pub fn resolve_full(
    selections: &BTreeMap<String, String>,
    requirements: &[Requirement],
    extra: &str,
) -> Resolved {
    crate::catalog::resolve_in(
        catalog::tweaks(),
        selections,
        requirements,
        extra,
        tunables::parse_fragment,
        // Darwin values are never quoted: a sysctl string, a boot-arg token and
        // an XNU option all take the bare text.
        |v| v.trim().to_string(),
    )
}

/// Which XNU kernel configuration a set of selections asks for.
pub fn kernel_config(selections: &BTreeMap<String, String>) -> xnu::KernelConfig {
    selections
        .get(catalog::KERNEL_CONFIG_TWEAK)
        .and_then(|v| xnu::KernelConfig::parse(v))
        .unwrap_or(xnu::KernelConfig::Release)
}

/// Render a Darwin fragment the way the GUI and saved files show it.
pub fn fragment_text(fragment: &[(String, tunables::Value)]) -> String {
    tunables::fragment_text(fragment)
}
