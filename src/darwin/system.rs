//! What Mac are we on, and what can it actually do.
//!
//! Darwin keeps none of this where Linux keeps it: there is no `/proc`, no
//! `/etc/os-release` and no `/boot`. Almost everything comes from `sysctl` and
//! a handful of small command-line tools, so this module is mostly careful
//! parsing of their output - and careful handling of what happens when they are
//! not there, which is the normal case when kertweaker is running on Linux and
//! only editing a recipe.

use crate::json::Json;
use crate::platform::Platform;
use crate::system::{free_disk_gib, is_root, suggested_jobs, uname, which};
use std::path::Path;
use std::process::Command;

use super::tunables::{self, Settings};
use super::xnu;

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// One `sysctl` value, by name.
pub fn sysctl(name: &str) -> Option<String> {
    if !tunables::valid_key(&format!("sysctl:{name}")) {
        return None;
    }
    run("sysctl", &["-n", name])
}

pub fn sysctl_num(name: &str) -> Option<f64> {
    sysctl(name)?.trim().parse().ok()
}

/// macOS product name, version and build, from `sw_vers`.
#[derive(Debug, Clone, Default)]
pub struct Os {
    pub name: String,
    pub version: String,
    pub build: String,
}

impl Os {
    pub fn pretty(&self) -> String {
        match (self.name.is_empty(), self.version.is_empty()) {
            (true, true) => "unknown".to_string(),
            (true, false) => self.version.clone(),
            (false, true) => self.name.clone(),
            (false, false) => format!("{} {}", self.name, self.version),
        }
    }
}

pub fn os() -> Os {
    Os {
        name: run("sw_vers", &["-productName"]).unwrap_or_default(),
        version: run("sw_vers", &["-productVersion"]).unwrap_or_default(),
        build: run("sw_vers", &["-buildVersion"]).unwrap_or_default(),
    }
}

/// The XNU version the running kernel reports.
///
/// `uname -v` is a long string of the form
/// `Darwin Kernel Version 23.1.0: ...; root:xnu-10063.101.15~1/RELEASE_ARM64_T6020`,
/// which names both the XNU tag the kernel was built from and the target it was
/// built for - exactly what you would want to start from.
#[derive(Debug, Clone, Default)]
pub struct RunningKernel {
    pub release: String,
    pub xnu_tag: Option<String>,
    pub target: Option<String>,
}

pub fn running_kernel() -> RunningKernel {
    let version = uname("-v");
    RunningKernel {
        release: uname("-r"),
        xnu_tag: parse_xnu_tag(&version),
        target: parse_build_target(&version),
    }
}

/// Pull `xnu-10063.101.15` out of a `uname -v` string.
pub fn parse_xnu_tag(version: &str) -> Option<String> {
    let start = version.find("xnu-")?;
    let rest = &version[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c.is_ascii_alphabetic()))
        .unwrap_or(rest.len());
    let candidate = &rest[..end];
    // The tag is followed by `~1` or `/`, and sometimes a `.y` suffix that is
    // not part of a release tag.
    let tag = candidate
        .split('~')
        .next()
        .unwrap_or(candidate)
        .trim_end_matches('.');
    xnu::valid_tag(tag).then(|| tag.to_string())
}

/// Pull `RELEASE_ARM64_T6020` out of a `uname -v` string.
pub fn parse_build_target(version: &str) -> Option<String> {
    let tail = version.rsplit('/').next()?.trim();
    let ok = !tail.is_empty()
        && tail.len() <= 64
        && tail.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    ok.then(|| tail.to_string())
}

/// The SoC token an arm64 XNU build needs, derived from the running machine.
///
/// `uname -v` is the reliable source: Apple's own kernels record the target
/// they were built for, and the third field of `RELEASE_ARM64_T6020` is it.
/// Guessing from `hw.model` does not work - a model identifier is a product,
/// not an SoC.
pub fn machine_config() -> Option<String> {
    let target = running_kernel().target?;
    let soc = target.rsplit('_').next()?.to_ascii_lowercase();
    xnu::valid_machine(&soc).then_some(soc)
}

/// Is System Integrity Protection on?
///
/// `Some(true)`/`Some(false)` when `csrutil` tells us, `None` when we cannot
/// know - which is the answer on any machine that is not a Mac. SIP decides
/// whether boot-args can be set at all and whether a kernel can be installed,
/// so a wrong guess here would be worse than an honest "unknown".
pub fn sip_enabled() -> Option<bool> {
    let status = run("csrutil", &["status"])?.to_ascii_lowercase();
    if status.contains("enabled") {
        Some(true)
    } else if status.contains("disabled") {
        Some(false)
    } else {
        None
    }
}

/// Is this a laptop? `hw.model` starts with `MacBook` on every portable Apple
/// has shipped.
pub fn is_laptop() -> bool {
    sysctl("hw.model")
        .map(|m| m.starts_with("MacBook"))
        .unwrap_or(false)
}

pub struct Cpu {
    pub model: String,
    pub threads: usize,
    pub arch: xnu::Arch,
}

pub fn cpu() -> Cpu {
    Cpu {
        model: sysctl("machdep.cpu.brand_string")
            .or_else(|| sysctl("hw.model"))
            .unwrap_or_else(|| "unknown".into()),
        threads: sysctl_num("hw.logicalcpu")
            .map(|n| n as usize)
            .filter(|n| *n >= 1)
            .or_else(|| std::thread::available_parallelism().map(|n| n.get()).ok())
            .unwrap_or(1),
        arch: xnu::Arch::host(),
    }
}

pub fn memory_gib() -> f64 {
    sysctl_num("hw.memsize")
        .map(|b| (b / 1073741824.0 * 10.0).round() / 10.0)
        .unwrap_or(0.0)
}

/// Is a VM? `machdep.cpu.features` carries `VMM` under a hypervisor on Intel;
/// on Apple silicon there is no equivalent, so `None` means "cannot tell"
/// rather than "no".
pub fn hypervisor() -> Option<bool> {
    if let Some(features) = sysctl("machdep.cpu.features") {
        return Some(features.split_whitespace().any(|f| f == "VMM"));
    }
    None
}

/// Can boot-args be set on this machine, and if not, why not.
pub fn boot_args_blocker() -> Option<String> {
    if which("nvram").is_none() {
        return Some("`nvram` is not on this machine, so boot-args cannot be read or set.".into());
    }
    if sip_enabled() == Some(true) {
        return Some(
            "System Integrity Protection is on, which refuses most boot-args. Changing them \
             means turning SIP off from Recovery, which lowers the machine's security for \
             everything, not just this."
                .into(),
        );
    }
    None
}

/// Can sysctls be set?
pub fn sysctl_blocker() -> Option<String> {
    if which("sysctl").is_none() {
        return Some("`sysctl` is not on this machine.".into());
    }
    (!is_root()).then(|| {
        "Setting a sysctl needs root. kertweaker shows the `sudo sysctl -w` commands for you \
         to run; it does not run them."
            .to_string()
    })
}

pub struct Warning {
    pub level: &'static str,
    pub text: String,
}

fn warnings(workdir: &Path) -> Vec<Warning> {
    let mut out = Vec::new();
    if !Platform::Darwin.is_host() {
        out.push(Warning {
            level: "warn",
            text: format!(
                "This is {}, not a Mac. You can edit a Darwin recipe and save it, but nothing \
                 here can be read from or applied to a running kernel, and XNU cannot be built.",
                crate::platform::host().label()
            ),
        });
        return out;
    }
    match sip_enabled() {
        Some(true) => out.push(Warning {
            level: "warn",
            text: "System Integrity Protection is on. Runtime sysctls still work; boot-args \
                   and installing a kernel do not."
                .into(),
        }),
        Some(false) => out.push(Warning {
            level: "warn",
            text: "System Integrity Protection is off. That is what makes boot-args and a \
                   custom kernel possible, and it also means nothing is protecting the system \
                   files. Turn it back on when you are done."
                .into(),
        }),
        None => {}
    }
    let report = crate::system::tool_report_for(Platform::Darwin);
    let missing: Vec<&str> = report
        .iter()
        .filter(|t| t.spec.required && !t.found)
        .map(|t| t.spec.tool)
        .collect();
    if !missing.is_empty() {
        out.push(Warning {
            level: "error",
            text: format!(
                "Missing build tools: {}. Most of these come with Xcode: run \
                 `xcode-select --install` for the command line tools, and install Xcode \
                 itself for `xcodebuild`.",
                missing.join(", ")
            ),
        });
    }
    if which("ctfconvert").is_none() {
        out.push(Warning {
            level: "warn",
            text: "ctfconvert is not installed. XNU links against it, and it comes from \
                   Apple's separate dtrace project rather than from Xcode. kertweaker can \
                   fetch and build it as part of the build."
                .into(),
        });
    }
    let free = free_disk_gib(workdir);
    if free > 0.0 && free < 15.0 {
        out.push(Warning {
            level: "warn",
            text: format!(
                "Only {free} GiB free where builds are staged. An XNU build wants 10-15 GiB."
            ),
        });
    }
    out
}

/// Everything the GUI's "Your machine" panel shows, for Darwin.
pub fn describe(workdir: &Path) -> Json {
    let on_mac = Platform::Darwin.is_host();
    let c = cpu();
    let os = os();
    let kernel = running_kernel();
    let report = crate::system::tool_report_for(Platform::Darwin);
    let pkgs = crate::system::missing_packages_in(
        crate::system::package_family_for(Platform::Darwin),
        &report,
    );
    let settings = if on_mac {
        Settings::from_host()
    } else {
        Settings::new()
    };

    Json::obj(vec![
        ("platform", Json::s("darwin")),
        ("on_host", Json::b(on_mac)),
        ("hostname", Json::s(uname("-n"))),
        ("distro", Json::s(os.pretty())),
        ("os_build", Json::s(os.build)),
        ("package_family", Json::s(pkgs.family)),
        ("running_kernel", Json::s(kernel.release.clone())),
        ("machine", Json::s(uname("-m"))),
        ("arch", Json::s(c.arch.as_str())),
        ("xnu_tag", Json::opt_s(kernel.xnu_tag.clone())),
        ("build_target", Json::opt_s(kernel.target.clone())),
        ("machine_config", Json::opt_s(machine_config())),
        (
            "cpu",
            Json::obj(vec![
                ("model", Json::s(c.model)),
                ("threads", Json::u(c.threads)),
                (
                    "hypervisor",
                    match hypervisor() {
                        Some(v) => Json::b(v),
                        None => Json::Null,
                    },
                ),
            ]),
        ),
        ("memory_gib", Json::n(memory_gib())),
        ("free_disk_gib", Json::n(free_disk_gib(workdir))),
        ("workdir", Json::s(workdir.to_string_lossy())),
        ("is_laptop", Json::b(is_laptop())),
        ("is_root", Json::b(is_root())),
        (
            "sip",
            match sip_enabled() {
                Some(v) => Json::b(v),
                None => Json::Null,
            },
        ),
        ("boot_args", Json::s(settings.boot_args_string())),
        (
            "sysctl_count",
            Json::u(settings.count_in(tunables::Scope::Sysctl)),
        ),
        ("boot_args_blocker", Json::opt_s(boot_args_blocker())),
        ("sysctl_blocker", Json::opt_s(sysctl_blocker())),
        (
            "suggested_profile",
            Json::s(super::catalog::profile_hint(c.threads, is_laptop())),
        ),
        ("suggested_jobs", Json::u(suggested_jobs())),
        (
            "scopes",
            Json::arr(tunables::SCOPES.iter().map(|s| s.to_json()).collect()),
        ),
        (
            "tools",
            Json::arr(
                report
                    .iter()
                    .map(|t| {
                        Json::obj(vec![
                            ("tool", Json::s(t.spec.tool)),
                            ("why", Json::s(t.spec.why)),
                            ("required", Json::b(t.spec.required)),
                            ("output", Json::opt_s(t.spec.output)),
                            ("package", Json::opt_s(t.spec.package(pkgs.family))),
                            ("found", Json::b(t.found)),
                            (
                                "path",
                                Json::opt_s(
                                    t.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                                ),
                            ),
                        ])
                    })
                    .collect(),
            ),
        ),
        (
            "packages",
            Json::obj(vec![
                ("family", Json::s(pkgs.family)),
                (
                    "missing_required",
                    Json::strs(pkgs.missing_required.clone()),
                ),
                (
                    "missing_optional",
                    Json::strs(pkgs.missing_optional.clone()),
                ),
                ("install_command", Json::opt_s(pkgs.install_command.clone())),
                (
                    "install_prefix",
                    Json::opt_s(crate::system::install_prefix(pkgs.family)),
                ),
            ]),
        ),
        (
            "warnings",
            Json::arr(
                warnings(workdir)
                    .into_iter()
                    .map(|w| {
                        Json::obj(vec![("level", Json::s(w.level)), ("text", Json::s(w.text))])
                    })
                    .collect(),
            ),
        ),
    ])
}
