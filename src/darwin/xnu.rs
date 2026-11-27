//! XNU source: finding it, editing its build options, compiling it.
//!
//! XNU has no Kconfig. Its compile-time options live in BSD-style `config`
//! files under `config/` - `MASTER`, plus a per-architecture `MASTER.x86_64` or
//! `MASTER.arm64` - and they look like this:
//!
//! ```text
//! options     CONFIG_DTRACE               # dtrace probes      # <config_dtrace>
//! #options    CONFIG_GZALLOC
//! makeoptions LIBKERN_CFLAGS = "-O2"
//! pseudo-device   bpfilter 4
//! ```
//!
//! An uncommented `options NAME` line means the option is on for the
//! configurations that include it. There is no `olddefconfig` to resolve
//! dependencies and no way to ask the tree what a change implies, so
//! kertweaker does the only honest thing available: it edits the file, re-reads
//! it, and reports exactly which requests are now present. A missing
//! dependency shows up as a compile error, which is why the Review page says so
//! before you start.
//!
//! Editing is conservative. Existing lines are commented and uncommented in
//! place rather than rewritten, anything kertweaker adds goes in a clearly
//! marked block at the end, and the original file is kept alongside as
//! `MASTER.*.kertweaker-orig` so a tree can always be put back.

use crate::json::Json;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::tunables::{self, Value};

pub const REPO: &str = "https://github.com/apple-oss-distributions/xnu";
pub const TAGS_API: &str =
    "https://api.github.com/repos/apple-oss-distributions/xnu/tags?per_page=100";

/// Tags that are known to exist, for when GitHub cannot be reached.
///
/// Apple publishes XNU per OS release, so the list is never complete; it is a
/// starting point, and the live list replaces it whenever the network is there.
const FALLBACK_TAGS: &[&str] = &[
    "xnu-11215.1.10",
    "xnu-10063.101.15",
    "xnu-10002.1.13",
    "xnu-8796.101.5",
    "xnu-8792.41.9",
    "xnu-8020.101.4",
    "xnu-7195.141.2",
    "xnu-6153.141.1",
];

/// The projects an XNU build needs built first, and the repository each comes
/// from. Without them the build stops at `ctfconvert`, which is a confusing
/// place to find out.
pub const DEPENDENCIES: &[(&str, &str)] = &[
    (
        "AvailabilityVersions",
        "https://github.com/apple-oss-distributions/AvailabilityVersions",
    ),
    (
        "dtrace",
        "https://github.com/apple-oss-distributions/dtrace",
    ),
];

// ------------------------------------------------------------------ versions

/// Accept only `xnu-<digits and dots>`, so a tag can never become a path
/// component or a URL fragment it should not be.
pub fn valid_tag(tag: &str) -> bool {
    let Some(rest) = tag.strip_prefix("xnu-") else {
        return false;
    };
    !rest.is_empty()
        && rest.len() < 32
        && !rest.contains("..")
        && rest.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && rest.bytes().next().is_some_and(|b| b.is_ascii_digit())
}

/// Accepts a bare version as well, so `--kernel 10063.101.15` works.
///
/// The prefix is only *inferred* for something that could plausibly be an XNU
/// version, which means a first component of at least four digits: XNU has been
/// numbered in the thousands since 10.6. Without that check a Linux version
/// typed on the Darwin side - `--kernel 6.12.1`, or a `.kernel` file whose
/// platform was changed by hand - would quietly become `xnu-6.12.1`, and the
/// first sign of trouble would be a 404 from GitHub. An explicit `xnu-` prefix
/// is taken at the user's word.
pub fn normalise_tag(input: &str) -> Option<String> {
    let input = input.trim();
    if let Some(rest) = input.strip_prefix("xnu-") {
        let _ = rest;
        return valid_tag(input).then(|| input.to_string());
    }
    let major = input.split('.').next().unwrap_or("");
    let plausible = major.len() >= 4 && major.bytes().all(|b| b.is_ascii_digit());
    if !plausible {
        return None;
    }
    let tag = format!("xnu-{input}");
    valid_tag(&tag).then_some(tag)
}

pub fn tarball_url(tag: &str) -> String {
    format!("{REPO}/archive/refs/tags/{tag}.tar.gz")
}

/// Available XNU tags, newest first, from GitHub with the fallback list behind
/// it. Cached on disk like the kernel.org release list.
pub fn releases(cache_dir: &Path) -> Json {
    let cached = cache_dir.join("xnu-tags.json");
    if let Some(j) = fresh_cache(&cached, 6 * 3600) {
        return j;
    }
    let live = crate::sources::fetch(TAGS_API, 20)
        .ok()
        .and_then(|b| crate::json::parse(&String::from_utf8_lossy(&b)).ok())
        .and_then(|j| j.as_array().map(|a| a.to_vec()))
        .map(|tags| {
            tags.iter()
                .filter_map(|t| t.get("name").and_then(Json::as_str))
                .filter(|n| valid_tag(n))
                .map(|n| n.to_string())
                .collect::<Vec<String>>()
        })
        .filter(|v| !v.is_empty());

    let tags = live.unwrap_or_else(|| FALLBACK_TAGS.iter().map(|s| s.to_string()).collect());
    let out = Json::obj(vec![
        (
            "releases",
            Json::arr(
                tags.iter()
                    .map(|t| {
                        Json::obj(vec![
                            ("version", Json::s(t.clone())),
                            ("url", Json::s(tarball_url(t))),
                        ])
                    })
                    .collect(),
            ),
        ),
        ("source", Json::s(REPO)),
    ]);
    let _ = fs::create_dir_all(cache_dir);
    let _ = fs::write(&cached, out.to_string());
    out
}

fn fresh_cache(path: &Path, max_age_secs: u64) -> Option<Json> {
    let meta = fs::metadata(path).ok()?;
    let age = meta
        .modified()
        .ok()?
        .elapsed()
        .ok()
        .map(|d| d.as_secs())
        .unwrap_or(u64::MAX);
    if age >= max_age_secs {
        return None;
    }
    crate::json::parse(&fs::read_to_string(path).ok()?).ok()
}

/// Is this an XNU source tree? Checks for the directories and the config file
/// the build actually needs, not just the name.
pub fn is_xnu_tree(path: &Path) -> bool {
    path.join("config").join("MASTER").is_file()
        && path.join("osfmk").is_dir()
        && path.join("bsd").is_dir()
        && path.join("Makefile").is_file()
}

/// The version an XNU tree reports, from `config/MasterVersion`.
pub fn tree_version(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path.join("config").join("MasterVersion")).ok()?;
    let v = text.trim();
    (!v.is_empty() && v.len() < 64).then(|| v.to_string())
}

// -------------------------------------------------------------- MASTER files

/// The MASTER files that apply to an architecture, nearest-last: `MASTER`
/// first, then the architecture's own file, which overrides it.
pub fn master_files(tree: &Path, arch: Arch) -> Vec<PathBuf> {
    let dir = tree.join("config");
    let mut out = Vec::new();
    for name in ["MASTER", arch.master_suffix()] {
        let p = dir.join(name);
        if p.is_file() {
            out.push(p);
        }
    }
    out
}

/// Is `line` an `options`/`makeoptions` declaration of `name`?
///
/// Returns the keyword and whether the line is commented out.
fn classify(line: &str) -> Option<(bool, &'static str, &str, Value)> {
    let trimmed = line.trim_start();
    let (commented, body) = match trimmed.strip_prefix('#') {
        Some(rest) => (true, rest.trim_start()),
        None => (false, trimmed),
    };
    for keyword in ["makeoptions", "options"] {
        if let Some(rest) = body.strip_prefix(keyword) {
            // `optionsfoo` is not an `options` line.
            if !rest.starts_with([' ', '\t']) {
                continue;
            }
            // Trailing `# comment` and `# <attribute>` are not part of the name.
            let decl = rest.split('#').next().unwrap_or("").trim();
            if decl.is_empty() {
                continue;
            }
            let (name, value) = match decl.split_once('=') {
                Some((n, v)) => (
                    n.trim(),
                    Some(v.trim().trim_matches('"').trim().to_string()).filter(|v| !v.is_empty()),
                ),
                None => (
                    decl.split_whitespace().next().unwrap_or("").trim(),
                    Some("y".to_string()),
                ),
            };
            if name.is_empty() || !valid_option_name(name) {
                continue;
            }
            return Some((commented, keyword, name, value));
        }
    }
    None
}

/// XNU option names are uppercase C identifiers. Anything else is not
/// something we are willing to write into a build file.
pub fn valid_option_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
}

/// Read a MASTER file into `xnu:`-prefixed keys.
///
/// A commented-out declaration is recorded as present-but-not-set, which is
/// what makes "this option exists in this tree but is off" distinguishable from
/// "this tree has never heard of it".
pub fn parse_master(text: &str) -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = Vec::new();
    for line in text.lines() {
        let Some((commented, _, name, value)) = classify(line) else {
            continue;
        };
        let key = format!("xnu:{name}");
        let value = if commented { None } else { value };
        match out.iter_mut().find(|(k, _)| *k == key) {
            // A later uncommented line wins over an earlier commented one.
            Some(slot) => {
                if value.is_some() {
                    slot.1 = value;
                }
            }
            None => out.push((key, value)),
        }
    }
    out
}

const BLOCK_HEADER: &str = "# --- added by kertweaker ---";

/// The suffix a kept-aside original gets.
const BACKUP_SUFFIX: &str = ".kertweaker-orig";

/// Where the original of `path` is kept.
///
/// The suffix is *appended*, not substituted for the existing extension:
/// `MASTER` and `MASTER.x86_64` are both edited in the same directory, and
/// replacing the extension would give them the same backup name - so the
/// architecture file would never be kept and `restore_tree` would silently
/// leave it edited.
fn backup_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!("{name}{BACKUP_SUFFIX}"))
}

/// Apply the `xnu:` part of a fragment to one MASTER file's text.
///
/// Returns the new text and the keys this file accounted for. A key the file
/// does not mention and that is being switched off is left alone - there is
/// nothing to turn off - and is not reported as handled, so the caller can tell
/// whether another MASTER file covers it.
pub fn edit_master(text: &str, fragment: &[(String, Value)]) -> (String, Vec<String>) {
    let wanted: Vec<(&str, &str, &Value)> = fragment
        .iter()
        .filter_map(|(key, value)| {
            let (scope, name) = tunables::split_key(key)?;
            (scope == tunables::Scope::Master && valid_option_name(name)).then_some((
                key.as_str(),
                name,
                value,
            ))
        })
        .collect();
    if wanted.is_empty() {
        return (text.to_string(), Vec::new());
    }

    let mut handled: Vec<String> = Vec::new();
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let trailing_newline = text.is_empty() || text.ends_with('\n');

    for (key, name, value) in &wanted {
        let mut touched = false;
        match value {
            // Turn it on: uncomment the first declaration, or leave an
            // already-live one be.
            Some(v) if *v == "y" => {
                let live = lines
                    .iter()
                    .any(|l| matches!(classify(l), Some((false, _, n, _)) if n == *name));
                if live {
                    touched = true;
                } else if let Some(slot) = lines
                    .iter_mut()
                    .find(|l| matches!(classify(l), Some((true, _, n, _)) if n == *name))
                {
                    *slot = uncomment(slot);
                    touched = true;
                }
            }
            // A value other than `y` is a makeoptions assignment.
            Some(v) => {
                if let Some(slot) = lines
                    .iter_mut()
                    .find(|l| matches!(classify(l), Some((_, "makeoptions", n, _)) if n == *name))
                {
                    *slot = format!("makeoptions {name} = {v}");
                    touched = true;
                }
            }
            // Turn it off: comment out every live declaration.
            None => {
                for slot in lines.iter_mut() {
                    if matches!(classify(slot), Some((false, _, n, _)) if n == *name) {
                        *slot = format!("#{slot}");
                        touched = true;
                    }
                }
            }
        }
        if touched {
            handled.push(key.to_string());
        }
    }

    // Anything still unaccounted for and being switched on gets appended. An
    // option being switched off that the file never mentions needs no line.
    let mut additions: Vec<String> = Vec::new();
    for (key, name, value) in &wanted {
        if handled.iter().any(|h| h == key) {
            continue;
        }
        match value.as_deref() {
            None => continue,
            Some("y") => additions.push(format!("options         {name}")),
            Some(v) => additions.push(format!("makeoptions     {name} = {v}")),
        }
        handled.push(key.to_string());
    }

    if !additions.is_empty() {
        // Add to a block a previous run left, rather than replacing it. Its
        // lines are live `options` declarations like any other, so an earlier
        // run's options would simply disappear if the block were rewritten -
        // and an option vanishing because of an unrelated later edit is the
        // kind of surprise this tool exists to avoid. Anything the new
        // fragment does mention was already found and handled above, so
        // appending cannot duplicate a declaration.
        if !lines.iter().any(|l| l.trim() == BLOCK_HEADER) {
            lines.push(String::new());
            lines.push(BLOCK_HEADER.to_string());
        }
        lines.extend(additions);
    }

    let mut out = lines.join("\n");
    if trailing_newline && !out.is_empty() {
        out.push('\n');
    }
    (out, handled)
}

fn uncomment(line: &str) -> String {
    let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
    let body = line.trim_start().trim_start_matches('#');
    // `# options FOO` and `#options FOO` both become `options FOO`.
    format!("{indent}{}", body.trim_start())
}

/// Edit every MASTER file that applies, keeping a one-time backup of each.
///
/// Returns the keys that ended up in some file. Keys nothing claimed are the
/// caller's to report - they are options this tree does not have.
pub fn apply_to_tree(
    tree: &Path,
    arch: Arch,
    fragment: &[(String, Value)],
    log: &mut dyn FnMut(&str),
) -> io::Result<Vec<String>> {
    let files = master_files(tree, arch);
    if files.is_empty() {
        return Err(io::Error::other(format!(
            "{} has no config/MASTER to edit",
            tree.display()
        )));
    }
    let mut handled: Vec<String> = Vec::new();
    for path in files {
        let text = fs::read_to_string(&path)?;
        let (new_text, mine) = edit_master(&text, fragment);
        if new_text == text {
            continue;
        }
        let backup = backup_path(&path);
        if !backup.exists() {
            fs::write(&backup, &text)?;
            log(&format!("Kept the original as {}", backup.display()));
        }
        fs::write(&path, &new_text)?;
        log(&format!(
            "Edited {} ({} option(s))",
            path.display(),
            mine.len()
        ));
        handled.extend(mine);
    }
    handled.sort();
    handled.dedup();
    Ok(handled)
}

/// Read back what the tree's MASTER files now say, for verification.
pub fn tree_settings(tree: &Path, arch: Arch) -> tunables::Settings {
    let mut settings = tunables::Settings::new();
    for path in master_files(tree, arch) {
        if let Ok(text) = fs::read_to_string(&path) {
            settings.ingest_master(&text);
        }
    }
    settings
}

/// Put a tree back the way it was, from the backups `apply_to_tree` kept.
pub fn restore_tree(tree: &Path) -> io::Result<usize> {
    let dir = tree.join("config");
    let mut restored = 0;
    for entry in fs::read_dir(&dir)?.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let Some(original) = name.strip_suffix(BACKUP_SUFFIX) else {
            continue;
        };
        fs::copy(&path, path.with_file_name(original))?;
        fs::remove_file(&path)?;
        restored += 1;
    }
    Ok(restored)
}

// -------------------------------------------------------------- build targets

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Arm64,
}

impl Arch {
    pub fn as_str(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64",
            Arch::Arm64 => "arm64",
        }
    }
    /// XNU wants these uppercase in `ARCH_CONFIGS`.
    pub fn target_token(self) -> &'static str {
        match self {
            Arch::X86_64 => "X86_64",
            Arch::Arm64 => "ARM64",
        }
    }
    pub fn master_suffix(self) -> &'static str {
        match self {
            Arch::X86_64 => "MASTER.x86_64",
            Arch::Arm64 => "MASTER.arm64",
        }
    }
    pub fn parse(s: &str) -> Option<Arch> {
        match s.trim().to_ascii_lowercase().as_str() {
            "x86_64" | "x86-64" | "amd64" | "intel" => Some(Arch::X86_64),
            "arm64" | "arm64e" | "aarch64" | "apple" | "silicon" => Some(Arch::Arm64),
            _ => None,
        }
    }
    pub fn host() -> Arch {
        match crate::system::uname("-m").trim() {
            "arm64" | "aarch64" => Arch::Arm64,
            _ => Arch::X86_64,
        }
    }
}

/// XNU's kernel configurations. These are not a size/speed trade-off the way
/// Linux debug options are: `DEVELOPMENT` and `DEBUG` enable assertions and
/// extra checks throughout the kernel, and are what Apple's own debug kernels
/// are built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelConfig {
    Release,
    Development,
    Debug,
    Kasan,
}

impl KernelConfig {
    pub fn as_str(self) -> &'static str {
        match self {
            KernelConfig::Release => "release",
            KernelConfig::Development => "development",
            KernelConfig::Debug => "debug",
            KernelConfig::Kasan => "kasan",
        }
    }
    pub fn parse(s: &str) -> Option<KernelConfig> {
        match s.trim().to_ascii_lowercase().as_str() {
            "release" => Some(KernelConfig::Release),
            "development" | "dev" => Some(KernelConfig::Development),
            "debug" => Some(KernelConfig::Debug),
            "kasan" => Some(KernelConfig::Kasan),
            _ => None,
        }
    }
    /// The name the built kernel ends up with.
    pub fn image_name(self) -> &'static str {
        match self {
            KernelConfig::Release => "kernel",
            KernelConfig::Development => "kernel.development",
            KernelConfig::Debug => "kernel.debug",
            KernelConfig::Kasan => "kernel.kasan",
        }
    }
}

/// What to build: one kernel configuration, for one architecture, for one
/// machine. `machine` is `none` on Intel; Apple silicon needs a real platform
/// such as `t8103`, because the arm64 kernel is built per SoC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub config: KernelConfig,
    pub arch: Arch,
    pub machine: String,
}

impl Default for Target {
    fn default() -> Target {
        Target {
            config: KernelConfig::Release,
            arch: Arch::host(),
            machine: default_machine(Arch::host()),
        }
    }
}

/// Apple silicon builds need the SoC. `sysctl hw.target` reports it (`J313AP`),
/// from which the platform is the lowercase `hw.model`-style token XNU wants;
/// when we cannot tell, say so rather than guessing a wrong SoC.
pub fn default_machine(arch: Arch) -> String {
    match arch {
        Arch::X86_64 => "none".to_string(),
        Arch::Arm64 => "".to_string(),
    }
}

pub fn valid_machine(m: &str) -> bool {
    !m.is_empty() && m.len() <= 32 && m.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

impl Target {
    /// The `TARGET_CONFIGS` triple XNU's makefiles read.
    pub fn target_configs(&self) -> String {
        format!(
            "{} {} {}",
            self.config.as_str(),
            self.arch.as_str(),
            self.machine
        )
    }
    pub fn dir_name(&self) -> String {
        format!(
            "{}_{}",
            self.config.as_str().to_uppercase(),
            self.arch.target_token()
        )
    }
    /// Why this target cannot be built, if it cannot.
    pub fn blocker(&self) -> Option<String> {
        if self.arch == Arch::Arm64 && !valid_machine(&self.machine) {
            return Some(
                "an arm64 XNU build needs the SoC to build for (the machine config, \
                 such as t8103 or t6000). kertweaker cannot guess it, so set it explicitly."
                    .to_string(),
            );
        }
        if self.arch == Arch::X86_64 && !valid_machine(&self.machine) {
            return Some("the machine config must be a word such as `none`".to_string());
        }
        None
    }
    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            ("config", Json::s(self.config.as_str())),
            ("arch", Json::s(self.arch.as_str())),
            ("machine", Json::s(self.machine.clone())),
            ("target_configs", Json::s(self.target_configs())),
            ("image", Json::s(self.config.image_name())),
        ])
    }
}

/// Where a build puts its intermediate and output trees. XNU insists on being
/// told all four; it will not build in place.
#[derive(Debug, Clone)]
pub struct Roots {
    pub src: PathBuf,
    pub obj: PathBuf,
    pub sym: PathBuf,
    pub dst: PathBuf,
}

impl Roots {
    pub fn under(build_dir: &Path, tree: &Path) -> Roots {
        Roots {
            src: tree.to_path_buf(),
            obj: build_dir.join("obj"),
            sym: build_dir.join("sym"),
            dst: build_dir.join("dst"),
        }
    }
    pub fn create(&self) -> io::Result<()> {
        for d in [&self.obj, &self.sym, &self.dst] {
            fs::create_dir_all(d)?;
        }
        Ok(())
    }
    fn vars(&self) -> Vec<String> {
        vec![
            format!("SRCROOT={}", self.src.display()),
            format!("OBJROOT={}", self.obj.display()),
            format!("SYMROOT={}", self.sym.display()),
            format!("DSTROOT={}", self.dst.display()),
        ]
    }
}

/// One step of an XNU build, as a program and its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    pub label: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

impl Cmd {
    pub fn shell(&self) -> String {
        let mut out = self.program.clone();
        for a in &self.args {
            out.push(' ');
            if a.contains(' ') {
                out.push('"');
                out.push_str(a);
                out.push('"');
            } else {
                out.push_str(a);
            }
        }
        out
    }
}

/// The SDK an XNU build compiles against. `macosx` is the public SDK that
/// ships with Xcode; Apple's own builds use `macosx.internal`, which nobody
/// outside Apple has, and several XNU configurations only build with it.
pub const SDKROOT: &str = "macosx";

/// The commands that build a dependency project, if it is on disk.
///
/// `make` is named rather than assumed, for the same reason the Linux side
/// does it: the test suite drives the whole pipeline against a stub.
pub fn dependency_commands(dir: &Path, roots: &Roots, arch: Arch, make: &str) -> Vec<Cmd> {
    let name = dir.file_name().map(|n| n.to_string_lossy().to_string());
    let mut vars = roots.vars();
    // Each project builds from its own SRCROOT, not XNU's.
    vars[0] = format!("SRCROOT={}", dir.display());
    match name.as_deref() {
        Some(n) if n.starts_with("AvailabilityVersions") => vec![Cmd {
            label: "AvailabilityVersions".into(),
            program: make.to_string(),
            args: [vec!["install".to_string()], vars].concat(),
            cwd: dir.to_path_buf(),
        }],
        Some(n) if n.starts_with("dtrace") => vec![Cmd {
            label: "dtrace (ctfconvert)".into(),
            program: "xcodebuild".into(),
            args: [
                vec![
                    "install".to_string(),
                    "-sdk".into(),
                    SDKROOT.into(),
                    "-target".into(),
                    "ctfconvert".into(),
                    "-target".into(),
                    "ctfdump".into(),
                    "-target".into(),
                    "ctfmerge".into(),
                    format!("ARCHS={}", arch.as_str()),
                ],
                vars,
            ]
            .concat(),
            cwd: dir.to_path_buf(),
        }],
        _ => Vec::new(),
    }
}

/// Dependency projects found next to an XNU tree.
pub fn find_dependencies(tree: &Path) -> Vec<PathBuf> {
    let Some(parent) = tree.parent() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, _) in DEPENDENCIES {
        // Both `dtrace` and the tarball's `dtrace-dtrace-xxx` spelling.
        if let Ok(entries) = fs::read_dir(parent) {
            let mut matches: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_dir()
                        && p.file_name()
                            .map(|n| n.to_string_lossy().starts_with(name))
                            .unwrap_or(false)
                })
                .collect();
            matches.sort();
            if let Some(found) = matches.pop() {
                out.push(found);
            }
        }
    }
    out
}

/// The XNU build itself: headers first, then the kernel.
pub fn build_commands(roots: &Roots, target: &Target, jobs: usize, make: &str) -> Vec<Cmd> {
    let common = |extra: Vec<String>| -> Vec<String> {
        [
            extra,
            vec![
                format!("SDKROOT={SDKROOT}"),
                format!("TARGET_CONFIGS={}", target.target_configs()),
            ],
            roots.vars(),
        ]
        .concat()
    };
    vec![
        Cmd {
            label: "install headers".into(),
            program: make.to_string(),
            args: common(vec!["installhdrs".to_string()]),
            cwd: roots.src.clone(),
        },
        Cmd {
            label: "compile".into(),
            program: make.to_string(),
            args: common(vec![format!("-j{}", jobs.max(1))]),
            cwd: roots.src.clone(),
        },
    ]
}

/// The kernel images and symbol bundles a build produced.
pub fn collect_artifacts(roots: &Roots, target: &Target) -> Vec<(PathBuf, u64)> {
    let image = target.config.image_name();
    let candidates = [
        roots.obj.join(target.dir_name()).join(image),
        roots.sym.join(image),
        roots
            .dst
            .join("System")
            .join("Library")
            .join("Kernels")
            .join(image),
    ];
    let mut out: Vec<(PathBuf, u64)> = Vec::new();
    for path in candidates {
        if let Ok(meta) = fs::metadata(&path) {
            if meta.is_file() && !out.iter().any(|(p, _)| *p == path) {
                out.push((path, meta.len()));
            }
        }
    }
    // The dSYM is a directory; report it with the size of its binary.
    let dsym = roots.sym.join(format!("{image}.dSYM"));
    if dsym.is_dir() {
        let inner = dsym
            .join("Contents")
            .join("Resources")
            .join("DWARF")
            .join(image);
        let size = fs::metadata(&inner).map(|m| m.len()).unwrap_or(0);
        out.push((dsym, size));
    }
    out
}

/// What to do with a kernel you just built, and the truth about whether you
/// can boot it.
///
/// This is deliberately not a copy-paste-and-go list. Replacing the kernel on a
/// modern Mac means turning off protections that exist for good reasons, and on
/// Apple silicon it means putting the machine into Permissive Security, which
/// is a decision nobody should make from a tool's "next steps" box.
pub fn install_steps(
    artifacts: &[(PathBuf, u64)],
    target: &Target,
    sip: Option<bool>,
) -> Vec<String> {
    let mut out = Vec::new();
    // The caller already found these on disk; what matters here is picking the
    // kernel itself rather than the .dSYM bundle beside it.
    let image = artifacts
        .iter()
        .find(|(p, _)| {
            p.file_name()
                .is_some_and(|n| n == target.config.image_name())
        })
        .or_else(|| artifacts.first());
    match image {
        Some((path, _)) => out.push(format!("Built {}", path.display())),
        None => {
            out.push("No kernel image was found where the build should have put it.".into());
            return out;
        }
    }

    out.push(
        "A kernel you built is unsigned, and macOS will not boot one unless the \
         machine's security settings allow it. Read the next two lines before doing anything."
            .into(),
    );
    if sip == Some(true) {
        out.push(
            "System Integrity Protection is on, so /System/Library/Kernels is read-only \
             and this kernel cannot be installed. Turning SIP off is done from Recovery \
             (`csrutil disable`), not from here."
                .into(),
        );
    }
    match target.arch {
        Arch::X86_64 => {
            out.push(
                "On an Intel Mac with SIP off, installing means copying the image into \
                 /System/Library/Kernels and rebuilding the boot caches:"
                    .into(),
            );
            out.push(format!(
                "sudo cp <image> /System/Library/Kernels/{}",
                target.config.image_name()
            ));
            out.push("sudo kmutil install --volume-root / --update-all".into());
        }
        Arch::Arm64 => {
            out.push(
                "On Apple silicon a custom kernel needs the volume's security policy set to \
                 Permissive Security from Recovery, and then `kmutil configure-boot` to point \
                 the boot object at it. kertweaker will not do either: get it wrong and the \
                 machine does not boot, and recovering means a DFU restore."
                    .into(),
            );
        }
    }
    out.push(
        "Keep a known-good kernel installed. On Intel, hold Option at boot to pick another \
         volume if the new one fails."
            .into(),
    );
    out
}

/// A one-line explanation for a build that failed in a way XNU is known for.
pub fn explain_failure(log_tail: &str) -> Option<&'static str> {
    let text = log_tail.to_ascii_lowercase();
    if text.contains("ctfconvert") && text.contains("no such file") {
        return Some(
            "ctfconvert is missing: the dtrace project has to be built and installed into \
             the same DSTROOT before XNU will link. kertweaker fetches it when you let it.",
        );
    }
    if text.contains("macosx.internal") {
        return Some(
            "this configuration wants Apple's internal SDK (macosx.internal), which is not \
             part of Xcode. Try the release configuration, which builds against the public SDK.",
        );
    }
    if text.contains("availabilityversions") || text.contains("availabilityinternal") {
        return Some(
            "the AvailabilityVersions project has not been installed into DSTROOT. It has to \
             be built before XNU's headers will resolve.",
        );
    }
    if text.contains("xcrun") || text.contains("xcode-select") {
        return Some(
            "the Xcode command-line tools are not set up. `xcode-select --install`, and \
             `sudo xcode-select -s /Applications/Xcode.app` if you have the full Xcode.",
        );
    }
    if text.contains("unsupported configuration") || text.contains("no rule to make target") {
        return Some(
            "XNU rejected the target triple. Check the machine config: Intel builds use \
             `none`, arm64 builds need a real SoC such as t8103.",
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shaped like a real `config/MASTER`: a configuration block in comments,
    /// `options` lines with and without attribute gates, trailing comments, a
    /// commented-out option, and a `makeoptions` assignment.
    const MASTER: &str = "\
#
# Standard Apple OS Configurations:
# -------- ----- -- ---------------
#
# KERNEL_BASE =    [ intel medium msgb_large ]
# KERNEL_RELEASE = [ KERNEL_BASE ]
# KERNEL_DEV =     [ KERNEL_BASE development mach_assert ]
#

machine         \"x86_64\"
cpu             \"x86_64\"

options         MACH_KERNEL_PRIVATE
options         CONFIG_MACF                     # mandatory access control
options         CONFIG_AUDIT
options         MACH_ASSERT                     # <mach_assert>
#options        CONFIG_DTRACE
#options        CONFIG_GZALLOC
options         SYSV_SEM
options         SYSV_SHM
makeoptions     LIBKERN_CFLAGS = \"-O2\"
pseudo-device   bpfilter 4
";

    fn get<'a>(parsed: &'a [(String, Value)], key: &str) -> Option<&'a Value> {
        parsed.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    #[test]
    fn master_parsing_tells_absent_from_switched_off() {
        let parsed = parse_master(MASTER);
        assert_eq!(get(&parsed, "xnu:CONFIG_MACF"), Some(&Some("y".into())));
        assert_eq!(get(&parsed, "xnu:MACH_ASSERT"), Some(&Some("y".into())));
        // Commented out: this tree has the option, and it is off. That is a
        // different thing from the tree never having heard of it, which is
        // what makes the verification message honest.
        assert_eq!(get(&parsed, "xnu:CONFIG_DTRACE"), Some(&None));
        assert_eq!(get(&parsed, "xnu:CONFIG_GZALLOC"), Some(&None));
        assert_eq!(get(&parsed, "xnu:CONFIG_NOT_A_THING"), None);
        // A makeoptions assignment keeps its value.
        assert_eq!(
            get(&parsed, "xnu:LIBKERN_CFLAGS"),
            Some(&Some("-O2".into()))
        );
        // Neither `machine`/`cpu` nor `pseudo-device` are options.
        assert!(parsed.iter().all(|(k, _)| k != "xnu:bpfilter"));
        assert!(parsed.iter().all(|(k, _)| !k.contains("x86_64")));
    }

    #[test]
    fn turning_an_option_on_uncomments_the_line_that_is_already_there() {
        // Appending a second `options CONFIG_DTRACE` would work, but editing in
        // place keeps the file diffable against Apple's.
        let (out, handled) = edit_master(MASTER, &[("xnu:CONFIG_DTRACE".into(), Some("y".into()))]);
        assert_eq!(handled, vec!["xnu:CONFIG_DTRACE"]);
        assert!(out.contains("options        CONFIG_DTRACE"), "{out}");
        assert!(!out.contains("#options        CONFIG_DTRACE"), "{out}");
        assert!(
            !out.contains(BLOCK_HEADER),
            "nothing needed appending:\n{out}"
        );
        assert_eq!(
            get(&parse_master(&out), "xnu:CONFIG_DTRACE"),
            Some(&Some("y".into()))
        );
        // The other commented option is untouched.
        assert_eq!(get(&parse_master(&out), "xnu:CONFIG_GZALLOC"), Some(&None));
    }

    #[test]
    fn turning_an_option_off_comments_it_out_in_place() {
        let (out, handled) = edit_master(MASTER, &[("xnu:CONFIG_AUDIT".into(), None)]);
        assert_eq!(handled, vec!["xnu:CONFIG_AUDIT"]);
        assert!(out.contains("#options         CONFIG_AUDIT"), "{out}");
        assert_eq!(get(&parse_master(&out), "xnu:CONFIG_AUDIT"), Some(&None));
        // And the attribute-gated line next to it is left alone.
        assert_eq!(
            get(&parse_master(&out), "xnu:MACH_ASSERT"),
            Some(&Some("y".into()))
        );
    }

    #[test]
    fn an_option_the_tree_does_not_have_is_appended_in_a_marked_block() {
        let (out, handled) = edit_master(
            MASTER,
            &[
                ("xnu:CONFIG_XNUPOST".into(), Some("y".into())),
                ("xnu:KERNEL_INTEGRITY".into(), Some("2".into())),
            ],
        );
        assert_eq!(handled.len(), 2);
        assert!(out.contains(BLOCK_HEADER), "{out}");
        assert!(out.contains("options         CONFIG_XNUPOST"), "{out}");
        // A value other than `y` is a makeoptions assignment.
        assert!(
            out.contains("makeoptions     KERNEL_INTEGRITY = 2"),
            "{out}"
        );
        let parsed = parse_master(&out);
        assert_eq!(get(&parsed, "xnu:CONFIG_XNUPOST"), Some(&Some("y".into())));
        assert_eq!(
            get(&parsed, "xnu:KERNEL_INTEGRITY"),
            Some(&Some("2".into()))
        );
    }

    #[test]
    fn switching_off_an_option_the_tree_never_mentions_changes_nothing() {
        // There is nothing to turn off, and appending a commented-out line
        // would be noise in someone else's source tree.
        let (out, handled) = edit_master(MASTER, &[("xnu:CONFIG_NOT_A_THING".into(), None)]);
        assert_eq!(out, MASTER);
        assert!(handled.is_empty());
    }

    #[test]
    fn editing_twice_adds_to_one_block_without_losing_the_first_pass() {
        let (once, _) = edit_master(MASTER, &[("xnu:CONFIG_XNUPOST".into(), Some("y".into()))]);
        let (twice, _) = edit_master(&once, &[("xnu:CONFIG_KASAN".into(), Some("y".into()))]);
        // One block, not a stack of them...
        assert_eq!(twice.matches(BLOCK_HEADER).count(), 1, "{twice}");
        // ...and the first pass's option is still there. An option disappearing
        // because of a later, unrelated edit would be exactly the kind of
        // surprise this tool exists to avoid.
        let parsed = parse_master(&twice);
        assert_eq!(get(&parsed, "xnu:CONFIG_XNUPOST"), Some(&Some("y".into())));
        assert_eq!(get(&parsed, "xnu:CONFIG_KASAN"), Some(&Some("y".into())));
        // Re-applying the same option does not add a second declaration.
        let (thrice, handled) =
            edit_master(&twice, &[("xnu:CONFIG_KASAN".into(), Some("y".into()))]);
        assert_eq!(thrice, twice);
        assert_eq!(handled, vec!["xnu:CONFIG_KASAN"]);
        assert_eq!(thrice.matches("CONFIG_KASAN").count(), 1, "{thrice}");
    }

    #[test]
    fn an_already_enabled_option_is_reported_as_handled_without_a_change() {
        let (out, handled) = edit_master(MASTER, &[("xnu:CONFIG_MACF".into(), Some("y".into()))]);
        assert_eq!(out, MASTER);
        assert_eq!(handled, vec!["xnu:CONFIG_MACF"]);
    }

    #[test]
    fn a_fragments_other_scopes_are_ignored_here() {
        let (out, handled) = edit_master(
            MASTER,
            &[
                ("sysctl:kern.maxfiles".into(), Some("1".into())),
                ("bootarg:-v".into(), Some(String::new())),
            ],
        );
        assert_eq!(out, MASTER);
        assert!(handled.is_empty());
    }

    #[test]
    fn an_option_name_that_could_be_injected_is_refused() {
        for bad in ["CONFIG; reboot", "$(id)", "a b", "", "9LEADING", "a-b"] {
            assert!(!valid_option_name(bad), "{bad:?} should be refused");
        }
        assert!(valid_option_name("CONFIG_DTRACE"));
        assert!(valid_option_name("MACH_ASSERT"));
        // And such a name never reaches the file.
        let (out, handled) =
            edit_master(MASTER, &[("xnu:CONFIG; reboot".into(), Some("y".into()))]);
        assert_eq!(out, MASTER);
        assert!(handled.is_empty());
        assert!(!out.contains("reboot"));
    }

    #[test]
    fn optionsfoo_is_not_an_options_line() {
        let text = "optionsfoo BAR\noptions_other BAZ\n";
        assert!(parse_master(text).is_empty(), "{:?}", parse_master(text));
    }

    #[test]
    fn tags_are_validated_and_normalised() {
        assert!(valid_tag("xnu-10063.101.15"));
        assert!(!valid_tag("10063.101.15"));
        assert!(!valid_tag("xnu-../../etc"));
        assert!(!valid_tag("xnu-10063;reboot"));
        assert!(!valid_tag("xnu-"));

        assert_eq!(
            normalise_tag("10063.101.15").as_deref(),
            Some("xnu-10063.101.15")
        );
        assert_eq!(
            normalise_tag(" xnu-8792.41.9 ").as_deref(),
            Some("xnu-8792.41.9")
        );
        // A Linux version typed on the Darwin side is not quietly turned into
        // a tag that does not exist.
        assert_eq!(normalise_tag("6.12.1"), None);
        assert_eq!(normalise_tag("6"), None);
        assert_eq!(normalise_tag("nonsense"), None);
        assert_eq!(normalise_tag("../../etc/passwd"), None);

        // Every fallback tag is one the URL builder can use.
        for tag in FALLBACK_TAGS {
            assert!(valid_tag(tag), "{tag}");
            assert!(tarball_url(tag).starts_with(REPO));
            assert!(!tarball_url(tag).contains(".."));
        }
    }

    #[test]
    fn a_target_names_what_xnu_expects() {
        let intel = Target {
            config: KernelConfig::Release,
            arch: Arch::X86_64,
            machine: "none".into(),
        };
        assert_eq!(intel.target_configs(), "release x86_64 none");
        assert_eq!(intel.dir_name(), "RELEASE_X86_64");
        assert_eq!(intel.config.image_name(), "kernel");
        assert!(intel.blocker().is_none());

        let dev = Target {
            config: KernelConfig::Development,
            arch: Arch::Arm64,
            machine: "t8103".into(),
        };
        assert_eq!(dev.target_configs(), "development arm64 t8103");
        assert_eq!(dev.config.image_name(), "kernel.development");
        assert!(dev.blocker().is_none());

        // An arm64 build without an SoC is refused up front rather than
        // guessed at: the kernel is built per SoC, and the wrong one is a
        // machine that does not boot.
        let vague = Target {
            config: KernelConfig::Release,
            arch: Arch::Arm64,
            machine: String::new(),
        };
        let why = vague.blocker().expect("an arm64 build needs a machine");
        assert!(why.contains("SoC"), "{why}");
        assert!(crate::json::parse(&dev.to_json().to_string()).is_ok());
    }

    #[test]
    fn machine_configs_that_could_be_injected_are_refused() {
        for bad in ["t8103; reboot", "$(id)", "a b", "", "a-b", "../x"] {
            assert!(!valid_machine(bad), "{bad:?} should be refused");
        }
        assert!(valid_machine("none"));
        assert!(valid_machine("t8103"));
        assert!(valid_machine("T6000"));
    }

    #[test]
    fn kernel_configs_and_arches_round_trip() {
        for c in [
            KernelConfig::Release,
            KernelConfig::Development,
            KernelConfig::Debug,
            KernelConfig::Kasan,
        ] {
            assert_eq!(KernelConfig::parse(c.as_str()), Some(c));
            assert!(!c.image_name().is_empty());
        }
        assert_eq!(KernelConfig::parse("DEV"), Some(KernelConfig::Development));
        assert_eq!(KernelConfig::parse("nonsense"), None);
        for a in [Arch::X86_64, Arch::Arm64] {
            assert_eq!(Arch::parse(a.as_str()), Some(a));
            assert!(a.master_suffix().starts_with("MASTER."));
        }
        assert_eq!(Arch::parse("aarch64"), Some(Arch::Arm64));
        assert_eq!(Arch::parse("amd64"), Some(Arch::X86_64));
    }

    #[test]
    fn build_commands_pass_the_roots_xnu_insists_on() {
        let roots = Roots {
            src: PathBuf::from("/src/xnu"),
            obj: PathBuf::from("/b/obj"),
            sym: PathBuf::from("/b/sym"),
            dst: PathBuf::from("/b/dst"),
        };
        let target = Target {
            config: KernelConfig::Release,
            arch: Arch::X86_64,
            machine: "none".into(),
        };
        let cmds = build_commands(&roots, &target, 8, "make");
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].args[0], "installhdrs");
        assert_eq!(cmds[1].args[0], "-j8");
        for cmd in &cmds {
            assert_eq!(cmd.program, "make");
            assert_eq!(cmd.cwd, PathBuf::from("/src/xnu"));
            let line = cmd.shell();
            // XNU will not build in place, so all four roots are required.
            for needed in ["SRCROOT=", "OBJROOT=", "SYMROOT=", "DSTROOT="] {
                assert!(line.contains(needed), "{needed} missing from {line}");
            }
            assert!(line.contains("SDKROOT=macosx"), "{line}");
            assert!(
                line.contains("\"TARGET_CONFIGS=release x86_64 none\""),
                "{line}"
            );
        }
    }

    #[test]
    fn dependency_commands_build_from_their_own_srcroot() {
        let roots = Roots {
            src: PathBuf::from("/src/xnu"),
            obj: PathBuf::from("/b/obj"),
            sym: PathBuf::from("/b/sym"),
            dst: PathBuf::from("/b/dst"),
        };
        let av = dependency_commands(
            Path::new("/src/AvailabilityVersions-100"),
            &roots,
            Arch::Arm64,
            "make",
        );
        assert_eq!(av.len(), 1);
        assert_eq!(av[0].program, "make");
        assert!(av[0]
            .shell()
            .contains("SRCROOT=/src/AvailabilityVersions-100"));
        // The DSTROOT is shared, which is the whole point: XNU looks there.
        assert!(av[0].shell().contains("DSTROOT=/b/dst"));

        let dt = dependency_commands(Path::new("/src/dtrace-400"), &roots, Arch::Arm64, "make");
        assert_eq!(dt[0].program, "xcodebuild");
        assert!(dt[0].shell().contains("ctfconvert"));
        assert!(dt[0].shell().contains("ARCHS=arm64"));

        // Anything else next to the tree is not a dependency project.
        assert!(
            dependency_commands(Path::new("/src/notes"), &roots, Arch::Arm64, "make").is_empty()
        );
    }

    #[test]
    fn install_steps_never_pretend_a_custom_kernel_just_boots() {
        let artifacts = vec![(PathBuf::from("/b/obj/RELEASE_ARM64/kernel"), 42)];
        let target = Target {
            config: KernelConfig::Release,
            arch: Arch::Arm64,
            machine: "t8103".into(),
        };
        let steps = install_steps(&artifacts, &target, Some(true)).join("\n");
        assert!(steps.contains("unsigned"), "{steps}");
        assert!(
            steps.contains("System Integrity Protection is on"),
            "{steps}"
        );
        assert!(steps.contains("Permissive Security"), "{steps}");
        // No copy-and-go command for Apple silicon, where getting it wrong
        // means a DFU restore.
        assert!(!steps.contains("kmutil configure-boot\n"), "{steps}");

        let intel = Target {
            config: KernelConfig::Release,
            arch: Arch::X86_64,
            machine: "none".into(),
        };
        let steps = install_steps(&artifacts, &intel, Some(false)).join("\n");
        assert!(steps.contains("/System/Library/Kernels/kernel"), "{steps}");
        assert!(steps.contains("kmutil install"), "{steps}");
        assert!(
            !steps.contains("System Integrity Protection is on"),
            "{steps}"
        );

        // Nothing built: say so rather than offering install instructions.
        let none = install_steps(&[], &intel, None);
        assert_eq!(none.len(), 1);
        assert!(none[0].contains("No kernel image"));
    }

    #[test]
    fn known_failures_get_an_explanation() {
        assert!(explain_failure("ld: ctfconvert: No such file or directory")
            .unwrap()
            .contains("dtrace"));
        assert!(
            explain_failure("error: SDK \"macosx.internal\" cannot be located")
                .unwrap()
                .contains("internal SDK")
        );
        assert!(explain_failure("xcrun: error: unable to find utility")
            .unwrap()
            .contains("xcode-select"));
        assert!(explain_failure("make: *** No rule to make target 'frob'")
            .unwrap()
            .contains("machine config"));
        assert!(explain_failure("something nobody has seen before").is_none());
    }

    #[test]
    fn a_tree_is_recognised_by_what_the_build_needs() {
        let dir = std::env::temp_dir().join(format!("kt-xnu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("config")).unwrap();
        assert!(!is_xnu_tree(&dir), "a config/ alone is not an XNU tree");
        fs::write(dir.join("config").join("MASTER"), MASTER).unwrap();
        fs::write(dir.join("Makefile"), "all:\n").unwrap();
        fs::create_dir_all(dir.join("osfmk")).unwrap();
        fs::create_dir_all(dir.join("bsd")).unwrap();
        assert!(is_xnu_tree(&dir));

        assert_eq!(tree_version(&dir), None);
        fs::write(dir.join("config").join("MasterVersion"), "10063.101.15\n").unwrap();
        assert_eq!(tree_version(&dir).as_deref(), Some("10063.101.15"));

        // Editing keeps the original alongside, exactly once.
        let mut log = |_: &str| {};
        let handled = apply_to_tree(
            &dir,
            Arch::X86_64,
            &[("xnu:CONFIG_DTRACE".into(), Some("y".into()))],
            &mut log,
        )
        .unwrap();
        assert_eq!(handled, vec!["xnu:CONFIG_DTRACE"]);
        let backup = dir.join("config").join("MASTER.kertweaker-orig");
        assert_eq!(fs::read_to_string(&backup).unwrap(), MASTER);
        let settings = tree_settings(&dir, Arch::X86_64);
        assert_eq!(settings.get("xnu:CONFIG_DTRACE"), Some("y"));

        // A second edit does not overwrite the pristine backup with an
        // already-edited file.
        apply_to_tree(
            &dir,
            Arch::X86_64,
            &[("xnu:CONFIG_AUDIT".into(), None)],
            &mut log,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&backup).unwrap(), MASTER);

        // And the tree can be put back.
        assert_eq!(restore_tree(&dir).unwrap(), 1);
        assert_eq!(
            fs::read_to_string(dir.join("config").join("MASTER")).unwrap(),
            MASTER
        );
        assert!(!backup.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
