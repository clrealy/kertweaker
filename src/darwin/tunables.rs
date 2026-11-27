//! Reading, editing and diffing the three things a Darwin kernel is tuned with.
//!
//! Linux keeps every compile-time decision in one `.config`. Darwin spreads the
//! equivalent over three places that behave quite differently:
//!
//! | Scope | Where it lives | When it takes effect |
//! | --- | --- | --- |
//! | `sysctl` | the running kernel | immediately, and is lost on reboot unless persisted |
//! | `bootarg` | the `boot-args` string in NVRAM | at the next boot |
//! | `xnu` | `config/MASTER*` in an XNU source tree | only if you compile that tree |
//!
//! To keep one fragment able to carry all three, every key is prefixed with its
//! scope: `sysctl:kern.maxfiles`, `bootarg:serverperfmode`, `xnu:CONFIG_DTRACE`.
//! The text format deliberately mirrors a Linux `.config`, so the "extra
//! options" box, the saved fragment and the diff all read the same way on both
//! platforms:
//!
//! ```text
//! sysctl:kern.maxfiles=65536
//! bootarg:serverperfmode=1
//! bootarg:-v
//! xnu:CONFIG_DTRACE=y
//! # sysctl:kern.maxproc is not set
//! ```
//!
//! `None` (the `is not set` form) means *not managed*, and what that amounts to
//! depends on the scope: a boot-arg flag is removed, an XNU option is commented
//! out, and a sysctl is simply left at whatever the kernel already has. A
//! sysctl cannot be unset, so turning one off means writing `0`, not `None`.

use crate::json::Json;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::process::Command;

pub type Value = Option<String>;

/// Which of Darwin's three tuning mechanisms a key belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    /// A `sysctl` on the running kernel.
    Sysctl,
    /// A token in the NVRAM `boot-args` string.
    BootArg,
    /// An option in an XNU source tree's `config/MASTER*`.
    Master,
}

pub const SCOPES: &[Scope] = &[Scope::Sysctl, Scope::BootArg, Scope::Master];

impl Scope {
    pub fn prefix(self) -> &'static str {
        match self {
            Scope::Sysctl => "sysctl",
            Scope::BootArg => "bootarg",
            Scope::Master => "xnu",
        }
    }
    pub fn parse(s: &str) -> Option<Scope> {
        match s {
            "sysctl" => Some(Scope::Sysctl),
            "bootarg" | "boot-arg" | "bootargs" => Some(Scope::BootArg),
            "xnu" | "master" | "option" => Some(Scope::Master),
            _ => None,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Scope::Sysctl => "sysctl",
            Scope::BootArg => "boot-args",
            Scope::Master => "XNU build option",
        }
    }
    /// When a change to this scope starts mattering.
    pub fn when(self) -> &'static str {
        match self {
            Scope::Sysctl => "immediately",
            Scope::BootArg => "at the next boot",
            Scope::Master => "only in a kernel you compile",
        }
    }
    /// Does changing this need root?
    pub fn needs_root(self) -> bool {
        matches!(self, Scope::Sysctl | Scope::BootArg)
    }
    pub fn to_json(self) -> Json {
        Json::obj(vec![
            ("id", Json::s(self.prefix())),
            ("label", Json::s(self.label())),
            ("when", Json::s(self.when())),
            ("needs_root", Json::b(self.needs_root())),
        ])
    }
}

/// Split `"sysctl:kern.maxfiles"` into its scope and bare name.
pub fn split_key(key: &str) -> Option<(Scope, &str)> {
    let (prefix, name) = key.split_once(':')?;
    let scope = Scope::parse(prefix)?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Some((scope, name))
}

pub fn scope_of(key: &str) -> Option<Scope> {
    split_key(key).map(|(s, _)| s)
}

/// Does this look like a key we could write? Rejects anything that could not
/// be a sysctl, a boot-arg token or an XNU option, which also keeps shell
/// metacharacters out of the commands these end up in.
pub fn valid_key(key: &str) -> bool {
    let Some((scope, name)) = split_key(key) else {
        return false;
    };
    if name.len() > 128 {
        return false;
    }
    let body = match scope {
        // `-v`, `-s` and friends are real boot-args.
        Scope::BootArg => name.strip_prefix('-').unwrap_or(name),
        _ => name,
    };
    !body.is_empty()
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-')
}

/// Is this a value we are willing to pass to `sysctl -w` or put in `boot-args`?
///
/// Deliberately narrow. These strings reach a command line (without a shell)
/// and an NVRAM variable, and nothing in the catalog needs more than this.
pub fn valid_value(value: &str) -> bool {
    value.len() <= 256
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'_' | b'.' | b'-' | b',' | b'/' | b':' | b'%' | b'+')
        })
}

/// Render one fragment line, mirroring `.config` syntax.
pub fn format_line(key: &str, value: &Value) -> String {
    match value {
        None => format!("# {key} is not set"),
        // A bare boot-arg flag such as `-v` has no value at all.
        Some(v) if v.is_empty() => key.to_string(),
        Some(v) => format!("{key}={v}"),
    }
}

/// Parse one fragment line. Returns `None` for blanks and comments that are
/// not the `is not set` form.
fn parse_line(line: &str) -> Option<(String, Value)> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    if let Some(rest) = line.strip_prefix('#') {
        let rest = rest.trim();
        let key = rest.strip_suffix("is not set")?.trim();
        return valid_key(key).then(|| (key.to_string(), None));
    }
    match line.split_once('=') {
        Some((key, value)) => {
            let (key, value) = (key.trim(), value.trim());
            // Strip the quotes a person might copy from a `.config`.
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(value);
            (valid_key(key) && valid_value(value)).then(|| (key.to_string(), Some(value.into())))
        }
        // No `=`: a bare boot-arg flag.
        None => (valid_key(line) && scope_of(line) == Some(Scope::BootArg))
            .then(|| (line.to_string(), Some(String::new()))),
    }
}

/// Parse the "extra options" box, keeping the order the user wrote.
///
/// Unparseable lines are dropped rather than failing the whole fragment: the
/// box is free text, and one typo should not lose the rest.
pub fn parse_fragment(text: &str) -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = Vec::new();
    for line in text.lines() {
        if let Some((key, value)) = parse_line(line) {
            match out.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = value,
                None => out.push((key, value)),
            }
        }
    }
    out
}

/// Lines in `text` that are not blank, not a comment and not parseable.
pub fn fragment_errors(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter(|l| parse_line(l).is_none())
        .map(|l| l.to_string())
        .take(20)
        .collect()
}

pub fn fragment_text(fragment: &[(String, Value)]) -> String {
    let mut sorted: Vec<&(String, Value)> = fragment.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::new();
    for (key, value) in sorted {
        let _ = writeln!(out, "{}", format_line(key, value));
    }
    out
}

pub fn fragment_text_ordered(fragment: &[(String, Value)]) -> String {
    let mut out = String::new();
    for (key, value) in fragment {
        let _ = writeln!(out, "{}", format_line(key, value));
    }
    out
}

// -------------------------------------------------------------------- settings

/// A snapshot of Darwin tuning state: the `sysctl` values we were able to read,
/// the `boot-args` currently in NVRAM, and the options an XNU tree has set.
///
/// Only keys that are actually present are stored. A missing key means "we did
/// not see it", which is not the same as "it is off" - a sysctl that does not
/// exist on this release is a different situation from one set to `0`, and
/// [`check`] reports them differently.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    values: BTreeMap<String, Value>,
    /// `boot-args` tokens in the order NVRAM has them, so merging can preserve
    /// arguments kertweaker knows nothing about.
    boot_order: Vec<String>,
}

impl Settings {
    pub fn new() -> Settings {
        Settings::default()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// `Some(&value)` when the key is present, including when it is present and
    /// not set.
    pub fn raw(&self, key: &str) -> Option<&Value> {
        self.values.get(key)
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).and_then(|v| v.as_deref())
    }

    pub fn present(&self, key: &str) -> bool {
        self.values.contains_key(key)
    }

    pub fn set(&mut self, key: &str, value: Value) {
        if scope_of(key) == Some(Scope::BootArg) && !self.boot_order.iter().any(|k| k == key) {
            self.boot_order.push(key.to_string());
        }
        self.values.insert(key.to_string(), value);
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.values.keys()
    }

    /// Every key in one scope, in name order.
    pub fn in_scope(&self, scope: Scope) -> Vec<(&String, &Value)> {
        self.values
            .iter()
            .filter(|(k, _)| scope_of(k) == Some(scope))
            .collect()
    }

    pub fn count_in(&self, scope: Scope) -> usize {
        self.values
            .keys()
            .filter(|k| scope_of(k) == Some(scope))
            .count()
    }

    /// Apply a fragment, returning the keys whose value actually changed.
    pub fn merge(&mut self, fragment: &[(String, Value)]) -> Vec<String> {
        let mut changed = Vec::new();
        for (key, value) in fragment {
            if self.values.get(key) != Some(value) {
                changed.push(key.clone());
            }
            self.set(key, value.clone());
        }
        changed
    }

    /// `boot-args` as it would be written, in NVRAM's own order with anything
    /// kertweaker added appended.
    pub fn boot_args_string(&self) -> String {
        let mut parts = Vec::new();
        for key in &self.boot_order {
            let Some(value) = self.values.get(key) else {
                continue;
            };
            let Some((_, name)) = split_key(key) else {
                continue;
            };
            match value {
                None => continue,
                Some(v) if v.is_empty() => parts.push(name.to_string()),
                Some(v) => parts.push(format!("{name}={v}")),
            }
        }
        parts.join(" ")
    }

    // ------------------------------------------------------------- ingestion

    /// Parse `sysctl -a` output. macOS separates with `: `, Linux with ` = `;
    /// both are accepted so fixtures can be captured from either.
    pub fn ingest_sysctl(&mut self, text: &str) {
        for line in text.lines() {
            let line = line.trim_end();
            if line.is_empty() {
                continue;
            }
            let (name, value) = match line.split_once(": ") {
                Some(pair) => pair,
                None => match line.split_once(" = ") {
                    Some(pair) => pair,
                    // A sysctl with no value prints as `name: ` - and the
                    // trailing space does not survive trimming, so the bare
                    // `name:` form has to be read too. It matters: a key that
                    // exists and is empty is not the same as one this release
                    // does not have, and [`check`] reports them differently.
                    None => match line.strip_suffix(':') {
                        Some(name) => (name, ""),
                        None => continue,
                    },
                },
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let key = format!("sysctl:{name}");
            if !valid_key(&key) {
                continue;
            }
            let value = value.trim();
            self.values.insert(
                key,
                if value.is_empty() {
                    None
                } else {
                    Some(value.to_string())
                },
            );
        }
    }

    /// Parse the `boot-args` string itself, e.g. `-v keepsyms=1 cpus=4`.
    pub fn ingest_boot_args(&mut self, args: &str) {
        for token in args.split_whitespace() {
            let (name, value) = match token.split_once('=') {
                Some((n, v)) => (n, v.to_string()),
                None => (token, String::new()),
            };
            let key = format!("bootarg:{name}");
            if !valid_key(&key) || !valid_value(&value) {
                continue;
            }
            if !self.boot_order.contains(&key) {
                self.boot_order.push(key.clone());
            }
            self.values.insert(key, Some(value));
        }
    }

    /// Parse `nvram boot-args` output, which is `boot-args\t<value>`.
    pub fn ingest_nvram(&mut self, text: &str) {
        for line in text.lines() {
            if let Some(rest) = line.trim_start().strip_prefix("boot-args") {
                self.ingest_boot_args(rest.trim_start_matches(['\t', ' ', '=']));
            }
        }
    }

    /// Parse an XNU `config/MASTER*` file. See [`super::xnu`] for the format.
    pub fn ingest_master(&mut self, text: &str) {
        for (key, value) in super::xnu::parse_master(text) {
            self.values.insert(key, value);
        }
    }

    /// Read what the machine we are on currently has.
    ///
    /// Everything here is best-effort: a sysctl we cannot read, or an `nvram`
    /// that refuses because `boot-args` has never been set, leaves the scope
    /// empty rather than failing. An empty scope is reported as such instead of
    /// being mistaken for "nothing is set".
    pub fn from_host() -> Settings {
        let mut s = Settings::new();
        if let Some(text) = run("sysctl", &["-a"]) {
            s.ingest_sysctl(&text);
        }
        if let Some(text) = run("nvram", &["boot-args"]) {
            s.ingest_nvram(&text);
        }
        s
    }

    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            ("count", Json::u(self.len())),
            ("boot_args", Json::s(self.boot_args_string())),
            (
                "scopes",
                Json::Obj(
                    SCOPES
                        .iter()
                        .map(|s| (s.prefix().to_string(), Json::u(self.count_in(*s))))
                        .collect(),
                ),
            ),
        ])
    }
}

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

// ------------------------------------------------------------------ diff/check

pub use crate::kconfig::{Change, ChangeKind, Unapplied};

/// Key-level diff, sorted by key. Mirrors [`crate::kconfig::diff`].
pub fn diff(old: &Settings, new: &Settings) -> Vec<Change> {
    let mut keys: Vec<&String> = old.values.keys().chain(new.values.keys()).collect();
    keys.sort();
    keys.dedup();

    let mut out = Vec::new();
    for key in keys {
        let before = old.values.get(key);
        let after = new.values.get(key);
        match (before, after) {
            (Some(b), None) => {
                if b.is_some() {
                    out.push(Change {
                        symbol: key.clone(),
                        before: b.clone(),
                        after: None,
                        present_before: true,
                    });
                }
            }
            (b, Some(a)) => {
                let present_before = b.is_some();
                let before = b.cloned().flatten();
                if present_before && &before == a {
                    continue;
                }
                if !present_before && a.is_none() {
                    continue;
                }
                out.push(Change {
                    symbol: key.clone(),
                    before,
                    after: a.clone(),
                    present_before,
                });
            }
            (None, None) => unreachable!(),
        }
    }
    out
}

/// What came of asking for a fragment.
#[derive(Debug, Clone, Default)]
pub struct Verification {
    /// Requests that did not take effect.
    pub unapplied: Vec<Unapplied>,
    /// Requests that were written but cannot be confirmed yet, because the
    /// scope only takes effect at the next boot or in a later build.
    pub deferred: Vec<String>,
}

/// Compare a requested fragment with what the machine (or the tree) now has.
///
/// `deferred_scopes` are the scopes that cannot be read back yet. A boot-arg is
/// the obvious case: it is in NVRAM, the running kernel knows nothing about it,
/// and claiming it "did not stick" would be wrong. Those are listed separately
/// so the UI can say "takes effect at the next boot" instead of warning.
pub fn check(
    wanted: &[(String, Value)],
    result: &Settings,
    deferred_scopes: &[Scope],
    aliases: &[&[&str]],
) -> Verification {
    let satisfied = |key: &str, want: &Value| -> bool {
        match result.raw(key) {
            Some(actual) => actual == want,
            // A key this kernel or tree does not have satisfies a request to
            // leave it alone.
            None => want.is_none(),
        }
    };
    let mut out = Verification::default();
    for (key, want) in wanted {
        if let Some(scope) = scope_of(key) {
            if deferred_scopes.contains(&scope) {
                if want.is_some() {
                    out.deferred.push(key.clone());
                }
                continue;
            }
        }
        if satisfied(key, want) {
            continue;
        }
        // XNU renames options between releases, so an option group is
        // satisfied when any of its spellings took.
        let covered_by_alias = aliases
            .iter()
            .filter(|group| group.contains(&key.as_str()))
            .flat_map(|group| group.iter())
            .filter(|other| **other != key.as_str())
            .any(|other| {
                wanted
                    .iter()
                    .any(|(k, v)| k == other && v == want && satisfied(k, v))
            });
        if covered_by_alias {
            continue;
        }
        let actual = result.raw(key);
        out.unapplied.push(Unapplied {
            symbol: key.clone(),
            wanted: want.clone(),
            actual: actual.cloned().flatten(),
            present: actual.is_some(),
        });
    }
    out.unapplied.sort_by(|a, b| a.symbol.cmp(&b.symbol));
    out.deferred.sort();
    out.deferred.dedup();
    out
}

// --------------------------------------------------------------------- applying

/// One thing to do to the machine, with the command that would do it.
///
/// kertweaker builds this list and shows it. Running it is a separate,
/// explicit step, and the boot-args and sysctl parts need root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub scope: Scope,
    pub what: String,
    pub command: Vec<String>,
    /// True when this changes state that survives a reboot.
    pub persistent: bool,
}

impl Step {
    pub fn shell(&self) -> String {
        self.command.join(" ")
    }
    pub fn to_json(&self) -> Json {
        Json::obj(vec![
            ("scope", Json::s(self.scope.prefix())),
            ("what", Json::s(self.what.clone())),
            ("command", Json::s(self.shell())),
            ("persistent", Json::b(self.persistent)),
        ])
    }
}

/// Where sysctl settings are reapplied at boot. `sysctl.conf` is read by
/// `com.apple.sysctl` on macOS; it is the only persistence mechanism Apple
/// ships, and it does not exist by default.
pub const SYSCTL_CONF: &str = "/etc/sysctl.conf";

/// The `sysctl -w` commands for a fragment, one per key.
///
/// One command per key on purpose: `sysctl -w a=1 b=2` stops at the first
/// rejection and leaves you guessing which one it was. Separate commands make
/// it obvious, and every one of them is verified afterwards.
pub fn sysctl_steps(fragment: &[(String, Value)]) -> Vec<Step> {
    let mut out = Vec::new();
    for (key, value) in fragment {
        let Some((Scope::Sysctl, name)) = split_key(key) else {
            continue;
        };
        let Some(value) = value else { continue };
        if !valid_value(value) {
            continue;
        }
        out.push(Step {
            scope: Scope::Sysctl,
            what: format!("set {name} to {value}"),
            command: vec![
                "sudo".into(),
                "sysctl".into(),
                "-w".into(),
                format!("{name}={value}"),
            ],
            persistent: false,
        });
    }
    out
}

/// The lines to add to `/etc/sysctl.conf` so the sysctls come back after a
/// reboot.
pub fn sysctl_conf_text(fragment: &[(String, Value)]) -> String {
    let mut out = String::new();
    for (key, value) in fragment {
        let Some((Scope::Sysctl, name)) = split_key(key) else {
            continue;
        };
        if let Some(value) = value {
            let _ = writeln!(out, "{name}={value}");
        }
    }
    out
}

/// The single `nvram boot-args` command that applies the boot-arg changes,
/// having merged them into whatever is already there.
///
/// `current` must be the machine's existing settings, so arguments kertweaker
/// does not know about are preserved. Replacing `boot-args` wholesale is how
/// people lose their serial-console or kdp settings.
pub fn boot_args_step(current: &Settings, fragment: &[(String, Value)]) -> Option<Step> {
    let touches_boot = fragment
        .iter()
        .any(|(k, _)| scope_of(k) == Some(Scope::BootArg));
    if !touches_boot {
        return None;
    }
    let mut merged = current.clone();
    for (key, value) in fragment {
        if scope_of(key) == Some(Scope::BootArg) {
            merged.set(key, value.clone());
        }
    }
    let args = merged.boot_args_string();
    Some(Step {
        scope: Scope::BootArg,
        what: if args.is_empty() {
            "clear boot-args".to_string()
        } else {
            format!("set boot-args to {args:?}")
        },
        command: vec!["sudo".into(), "nvram".into(), format!("boot-args={args}")],
        persistent: true,
    })
}

/// Everything that would have to happen for a fragment to take effect.
pub fn steps(current: &Settings, fragment: &[(String, Value)]) -> Vec<Step> {
    let mut out = sysctl_steps(fragment);
    out.extend(boot_args_step(current, fragment));
    out
}

/// Which scopes a fragment touches, in display order.
pub fn scopes_touched(fragment: &[(String, Value)]) -> Vec<Scope> {
    SCOPES
        .iter()
        .copied()
        .filter(|s| fragment.iter().any(|(k, _)| scope_of(k) == Some(*s)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYSCTL_SAMPLE: &str = "\
kern.ostype: Darwin
kern.osrelease: 23.1.0
kern.maxfiles: 49152
kern.maxfilesperproc: 24576
kern.maxproc: 2048
kern.ipc.somaxconn: 128
net.inet.tcp.delayed_ack: 3
kern.timer.coalescing_enabled: 1
kern.bootargs:
machdep.cpu.brand_string: Apple M2
";

    fn host_like() -> Settings {
        let mut s = Settings::new();
        s.ingest_sysctl(SYSCTL_SAMPLE);
        s.ingest_nvram("boot-args\t-v keepsyms=1 kdp_match_name=en0\n");
        s
    }

    #[test]
    fn keys_carry_their_scope() {
        assert_eq!(
            split_key("sysctl:kern.maxfiles"),
            Some((Scope::Sysctl, "kern.maxfiles"))
        );
        assert_eq!(split_key("bootarg:-v"), Some((Scope::BootArg, "-v")));
        assert_eq!(
            split_key("xnu:CONFIG_DTRACE"),
            Some((Scope::Master, "CONFIG_DTRACE"))
        );
        // A bare name is not a key: there would be no way to know what to do
        // with it, and guessing would be the wrong kind of helpful.
        assert_eq!(split_key("kern.maxfiles"), None);
        assert_eq!(split_key("sysctl:"), None);
        assert_eq!(split_key("nonsense:x"), None);
    }

    #[test]
    fn keys_and_values_that_could_reach_a_command_line_are_refused() {
        for bad in [
            "sysctl:kern.maxfiles; reboot",
            "sysctl:$(id)",
            "sysctl:a b",
            "bootarg:--;rm -rf /",
            "xnu:CONFIG;X",
            "sysctl:`id`",
        ] {
            assert!(!valid_key(bad), "{bad:?} should not be a valid key");
        }
        assert!(valid_key("sysctl:kern.sysv.shmmax"));
        assert!(valid_key("bootarg:-v"));
        assert!(valid_key("bootarg:vm_compressor"));

        for bad in ["a; reboot", "$(id)", "`id`", "a b", "a|b", "a&b", "a>b"] {
            assert!(!valid_value(bad), "{bad:?} should not be a valid value");
        }
        assert!(valid_value("65536"));
        assert!(valid_value("0x14e"));
        assert!(valid_value("-1"));
        assert!(valid_value("/cores/core.%P"));
        assert!(valid_value(""));
    }

    #[test]
    fn fragment_text_round_trips() {
        let text = "\
sysctl:kern.maxfiles=131072
bootarg:keepsyms=1
bootarg:-v
xnu:CONFIG_DTRACE=y
# sysctl:kern.maxproc is not set
";
        let fragment = parse_fragment(text);
        assert_eq!(fragment.len(), 5);
        assert_eq!(
            fragment,
            vec![
                ("sysctl:kern.maxfiles".into(), Some("131072".into())),
                ("bootarg:keepsyms".into(), Some("1".into())),
                // A bare boot-arg flag has no value at all, which is not the
                // same as being off.
                ("bootarg:-v".into(), Some(String::new())),
                ("xnu:CONFIG_DTRACE".into(), Some("y".into())),
                ("sysctl:kern.maxproc".into(), None),
            ]
        );
        assert_eq!(fragment_text_ordered(&fragment), text);
        // Sorted rendering reparses to the same set.
        assert_eq!(parse_fragment(&fragment_text(&fragment)).len(), 5);
    }

    #[test]
    fn unparseable_extra_lines_are_dropped_and_reported() {
        let text = "sysctl:kern.maxfiles=131072\nkern.maxfiles=99\nrm -rf /\n# a comment\n\n";
        let fragment = parse_fragment(text);
        assert_eq!(fragment.len(), 1);
        let errors = fragment_errors(text);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors.iter().any(|e| e.contains("rm -rf")));
    }

    #[test]
    fn a_later_line_replaces_an_earlier_one_in_place() {
        let fragment = parse_fragment("sysctl:kern.maxproc=4096\nsysctl:kern.maxproc=8192\n");
        assert_eq!(
            fragment,
            vec![("sysctl:kern.maxproc".into(), Some("8192".into()))]
        );
    }

    #[test]
    fn sysctl_output_is_read_in_both_separator_styles() {
        let mut s = Settings::new();
        s.ingest_sysctl(SYSCTL_SAMPLE);
        assert_eq!(s.get("sysctl:kern.maxfiles"), Some("49152"));
        assert_eq!(s.get("sysctl:machdep.cpu.brand_string"), Some("Apple M2"));
        // A valueless entry is present but not set, which is distinguishable
        // from one that does not exist.
        assert!(s.present("sysctl:kern.bootargs"));
        assert_eq!(s.get("sysctl:kern.bootargs"), None);
        assert!(!s.present("sysctl:kern.nonexistent"));

        // Linux-style output parses too, which is what makes fixtures portable.
        let mut l = Settings::new();
        l.ingest_sysctl("kern.maxfiles = 49152\n");
        assert_eq!(l.get("sysctl:kern.maxfiles"), Some("49152"));
    }

    #[test]
    fn boot_args_are_parsed_and_rendered_back() {
        let s = host_like();
        assert_eq!(s.get("bootarg:-v"), Some(""));
        assert_eq!(s.get("bootarg:keepsyms"), Some("1"));
        assert_eq!(s.get("bootarg:kdp_match_name"), Some("en0"));
        assert_eq!(s.boot_args_string(), "-v keepsyms=1 kdp_match_name=en0");
    }

    #[test]
    fn merging_boot_args_preserves_what_was_already_there() {
        // Losing someone's serial-console or kdp settings because kertweaker
        // rewrote boot-args wholesale is exactly the failure to avoid.
        let current = host_like();
        let fragment = vec![
            ("bootarg:serverperfmode".to_string(), Some("1".to_string())),
            ("bootarg:keepsyms".to_string(), Some("0".to_string())),
            ("bootarg:-v".to_string(), None),
        ];
        let step = boot_args_step(&current, &fragment).expect("boot-args are touched");
        assert_eq!(step.scope, Scope::BootArg);
        assert!(step.persistent);
        let args = step.command.last().unwrap();
        // Untouched arguments survive, the changed one is updated, and the
        // removed flag is gone.
        assert!(args.contains("kdp_match_name=en0"), "{args}");
        assert!(args.contains("keepsyms=0"), "{args}");
        assert!(args.contains("serverperfmode=1"), "{args}");
        assert!(!args.contains("-v"), "{args}");
        assert!(args.starts_with("boot-args="), "{args}");
    }

    #[test]
    fn no_boot_args_command_when_nothing_touches_them() {
        let fragment = vec![("sysctl:kern.maxfiles".to_string(), Some("1".to_string()))];
        assert!(boot_args_step(&host_like(), &fragment).is_none());
    }

    #[test]
    fn sysctl_steps_are_one_command_each() {
        // One per key on purpose: `sysctl -w a=1 b=2` stops at the first
        // rejection and leaves you guessing which one it was.
        let fragment = vec![
            (
                "sysctl:kern.maxfiles".to_string(),
                Some("131072".to_string()),
            ),
            ("sysctl:kern.maxproc".to_string(), Some("4096".to_string())),
            // Not managed: nothing to run.
            ("sysctl:kern.maxprocperuid".to_string(), None),
            ("xnu:CONFIG_DTRACE".to_string(), Some("y".to_string())),
        ];
        let steps = sysctl_steps(&fragment);
        assert_eq!(steps.len(), 2);
        assert_eq!(
            steps[0].command,
            vec!["sudo", "sysctl", "-w", "kern.maxfiles=131072"]
        );
        assert!(steps.iter().all(|s| !s.persistent));
        assert_eq!(
            sysctl_conf_text(&fragment),
            "kern.maxfiles=131072\nkern.maxproc=4096\n"
        );
    }

    #[test]
    fn diff_reports_only_real_changes() {
        let before = host_like();
        let mut after = before.clone();
        after.merge(&[
            (
                "sysctl:kern.maxfiles".to_string(),
                Some("131072".to_string()),
            ),
            // Already this value: not a change.
            ("sysctl:kern.maxproc".to_string(), Some("2048".to_string())),
            // Brand new key.
            ("xnu:CONFIG_DTRACE".to_string(), Some("y".to_string())),
            ("bootarg:-v".to_string(), None),
        ]);
        let changes = diff(&before, &after);
        let touched: Vec<&str> = changes.iter().map(|c| c.symbol.as_str()).collect();
        assert_eq!(
            touched,
            vec!["bootarg:-v", "sysctl:kern.maxfiles", "xnu:CONFIG_DTRACE"]
        );
        let kinds: Vec<&str> = changes.iter().map(|c| c.kind().as_str()).collect();
        assert_eq!(kinds, vec!["disabled", "changed", "added"]);
    }

    #[test]
    fn check_separates_refused_from_not_yet_in_effect() {
        let mut result = host_like();
        result.set("sysctl:kern.maxfiles", Some("131072".to_string()));
        // The kernel clamped this one.
        result.set("sysctl:kern.maxproc", Some("2048".to_string()));
        let wanted = vec![
            (
                "sysctl:kern.maxfiles".to_string(),
                Some("131072".to_string()),
            ),
            ("sysctl:kern.maxproc".to_string(), Some("8192".to_string())),
            (
                "sysctl:kern.not_on_this_release".to_string(),
                Some("1".to_string()),
            ),
            ("bootarg:serverperfmode".to_string(), Some("1".to_string())),
        ];
        let v = check(&wanted, &result, &[Scope::BootArg], &[]);
        // A boot-arg is in NVRAM and the running kernel knows nothing about it,
        // so calling it a failure would be wrong.
        assert_eq!(v.deferred, vec!["bootarg:serverperfmode"]);
        let refused: Vec<&str> = v.unapplied.iter().map(|u| u.symbol.as_str()).collect();
        assert_eq!(
            refused,
            vec!["sysctl:kern.maxproc", "sysctl:kern.not_on_this_release"]
        );
        // "Clamped to 2048" and "this key does not exist" are different
        // situations and are reported as such.
        let clamped = &v.unapplied[0];
        assert!(clamped.present);
        assert_eq!(clamped.actual.as_deref(), Some("2048"));
        assert!(!v.unapplied[1].present);
    }

    #[test]
    fn a_renamed_option_satisfied_under_either_name_is_not_a_warning() {
        let mut result = Settings::new();
        result.set("xnu:CONFIG_CPU_COUNTERS", Some("y".to_string()));
        let wanted = vec![
            ("xnu:MONOTONIC".to_string(), Some("y".to_string())),
            ("xnu:CONFIG_CPU_COUNTERS".to_string(), Some("y".to_string())),
        ];
        let aliases: &[&[&str]] = &[&["xnu:MONOTONIC", "xnu:CONFIG_CPU_COUNTERS"]];
        let v = check(&wanted, &result, &[], aliases);
        assert!(v.unapplied.is_empty(), "{:?}", v.unapplied);
        // Without the alias group, the older spelling looks like a failure.
        assert_eq!(check(&wanted, &result, &[], &[]).unapplied.len(), 1);
    }

    #[test]
    fn not_managed_is_satisfied_by_a_key_that_does_not_exist() {
        let wanted = vec![("sysctl:kern.whatever".to_string(), None)];
        let v = check(&wanted, &Settings::new(), &[], &[]);
        assert!(v.unapplied.is_empty());
        assert!(v.deferred.is_empty());
    }

    #[test]
    fn scopes_touched_is_in_display_order() {
        let fragment = vec![
            ("xnu:CONFIG_DTRACE".to_string(), Some("y".to_string())),
            ("bootarg:-v".to_string(), Some(String::new())),
            ("sysctl:kern.maxfiles".to_string(), Some("1".to_string())),
        ];
        assert_eq!(
            scopes_touched(&fragment),
            vec![Scope::Sysctl, Scope::BootArg, Scope::Master]
        );
        assert_eq!(steps(&Settings::new(), &fragment).len(), 2);
    }

    #[test]
    fn every_scope_describes_itself_for_the_ui() {
        for scope in SCOPES {
            assert!(!scope.label().is_empty());
            assert!(!scope.when().is_empty());
            assert_eq!(Scope::parse(scope.prefix()), Some(*scope));
            assert!(crate::json::parse(&scope.to_json().to_string()).is_ok());
        }
        // An XNU option is a source edit, so root has nothing to do with it.
        assert!(!Scope::Master.needs_root());
        assert!(Scope::Sysctl.needs_root());
    }
}
