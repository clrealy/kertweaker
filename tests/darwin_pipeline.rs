//! The Darwin side, end to end as far as a Linux test host can take it.
//!
//! Two halves, tested differently and for a reason:
//!
//! The **XNU half** is all file manipulation - parse `config/MASTER`, edit it,
//! read it back, report what stuck - so it runs for real here against a stub
//! tree, with no Mac and no compiler involved.
//!
//! The **runtime half** reads and writes a live Darwin kernel through `sysctl`
//! and `nvram`, which cannot be faked on Linux without pretending to be a Mac.
//! So what is checked here is that it refuses to run, clearly, and that the
//! plan it would follow is the right shape. The parsing and command building
//! underneath it are covered by the unit tests in `darwin::tunables`.

use kertweaker::build::{self, Base, Request, Source, StageState, Status};
use kertweaker::darwin::tunables::{self, Scope};
use kertweaker::darwin::xnu;
use kertweaker::platform::Platform;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A stub XNU tree: just enough of the real layout that `is_xnu_tree` accepts
/// it and `config/MASTER` can be edited.
struct Tree {
    root: PathBuf,
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

const MASTER: &str = "\
# KERNEL_BASE =    [ intel medium ]
# KERNEL_RELEASE = [ KERNEL_BASE ]

machine         \"x86_64\"

options         MACH_KERNEL_PRIVATE
options         CONFIG_MACF
options         CONFIG_AUDIT
options         CONFIG_TELEMETRY
options         SYSV_SEM
options         SYSV_MSG
options         SYSV_SHM
#options        CONFIG_DTRACE
#options        MACH_ASSERT
#options        CONFIG_XNUPOST
";

const MASTER_X86: &str = "\
options         CONFIG_MCA
#options        CONFIG_GZALLOC
";

fn tree() -> Tree {
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("kt-darwin-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let xnu_dir = root.join("xnu");
    fs::create_dir_all(xnu_dir.join("config")).unwrap();
    fs::create_dir_all(xnu_dir.join("osfmk")).unwrap();
    fs::create_dir_all(xnu_dir.join("bsd")).unwrap();
    fs::write(xnu_dir.join("Makefile"), "all:\n\t@true\n").unwrap();
    fs::write(xnu_dir.join("config").join("MASTER"), MASTER).unwrap();
    fs::write(xnu_dir.join("config").join("MASTER.x86_64"), MASTER_X86).unwrap();
    fs::write(
        xnu_dir.join("config").join("MasterVersion"),
        "10063.101.15\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("work")).unwrap();
    Tree { root }
}

impl Tree {
    fn xnu(&self) -> PathBuf {
        self.root.join("xnu")
    }
    fn workdir(&self) -> PathBuf {
        self.root.join("work")
    }
}

fn sel(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn request(t: &Tree, selections: BTreeMap<String, String>) -> Request {
    Request {
        platform: Platform::Darwin,
        source: Source::Local(t.xnu()),
        base: Base::Defconfig,
        selections,
        workdir: t.workdir(),
        jobs: 2,
        skip_tool_check: true,
        machine: Some("none".into()),
        ..Request::default()
    }
}

fn run(req: Request) -> std::sync::Arc<build::Job> {
    let job = build::new_job("darwin-test".into(), req);
    build::run(job.clone());
    job
}

fn stage_ids(job: &build::Job) -> Vec<String> {
    job.state
        .lock()
        .unwrap()
        .stages
        .iter()
        .map(|s| s.id.to_string())
        .collect()
}

// ---------------------------------------------------------------- the XNU half

#[test]
fn applying_a_selection_edits_every_master_file_that_applies() {
    let t = tree();
    let resolved = kertweaker::darwin::resolve(
        &sel(&[
            ("dtrace", "on"),
            ("assertions", "on"),
            ("xnupost", "on"),
            ("telemetry", "off"),
            ("zone_debug", "guard"),
        ]),
        "",
    );
    let mut log = |_: &str| {};
    let handled =
        xnu::apply_to_tree(&t.xnu(), xnu::Arch::X86_64, &resolved.fragment, &mut log).unwrap();

    let after = xnu::tree_settings(&t.xnu(), xnu::Arch::X86_64);
    // Commented-out options in MASTER were switched on in place.
    assert_eq!(after.get("xnu:CONFIG_DTRACE"), Some("y"));
    assert_eq!(after.get("xnu:MACH_ASSERT"), Some("y"));
    assert_eq!(after.get("xnu:CONFIG_XNUPOST"), Some("y"));
    // A live option was switched off.
    assert!(!after.present("xnu:CONFIG_TELEMETRY") || after.get("xnu:CONFIG_TELEMETRY").is_none());
    // The architecture's own MASTER is edited too, not just the shared one.
    assert_eq!(after.get("xnu:CONFIG_GZALLOC"), Some("y"));
    assert!(handled.contains(&"xnu:CONFIG_GZALLOC".to_string()));

    // And verification agrees: nothing was refused.
    let v = tunables::check(
        &resolved.fragment,
        &after,
        &[],
        kertweaker::darwin::catalog::ALIASES,
    );
    assert!(v.unapplied.is_empty(), "{:?}", v.unapplied);
    assert!(v.deferred.is_empty());
}

#[test]
fn an_option_this_tree_has_never_heard_of_is_reported_not_invented() {
    let t = tree();
    // CONFIG_EXCLAVES is in recent XNU and not in this stub, which is exactly
    // the situation someone building an older tree hits.
    let fragment = vec![("xnu:CONFIG_EXCLAVES".to_string(), None)];
    let mut log = |_: &str| {};
    let handled = xnu::apply_to_tree(&t.xnu(), xnu::Arch::X86_64, &fragment, &mut log).unwrap();
    // Nothing to switch off, so nothing was written and no backup was made.
    assert!(handled.is_empty());
    assert!(!t
        .xnu()
        .join("config")
        .join("MASTER.kertweaker-orig")
        .exists());
    // Asking to leave it alone is satisfied by it not being there.
    let after = xnu::tree_settings(&t.xnu(), xnu::Arch::X86_64);
    assert!(tunables::check(&fragment, &after, &[], &[])
        .unapplied
        .is_empty());

    // Asking to turn it *on*, however, is a real request and is appended.
    let on = vec![("xnu:CONFIG_EXCLAVES".to_string(), Some("y".to_string()))];
    xnu::apply_to_tree(&t.xnu(), xnu::Arch::X86_64, &on, &mut log).unwrap();
    assert_eq!(
        xnu::tree_settings(&t.xnu(), xnu::Arch::X86_64).get("xnu:CONFIG_EXCLAVES"),
        Some("y")
    );
}

#[test]
fn a_tree_can_always_be_put_back() {
    let t = tree();
    let before = fs::read_to_string(t.xnu().join("config").join("MASTER")).unwrap();
    let before_x86 = fs::read_to_string(t.xnu().join("config").join("MASTER.x86_64")).unwrap();
    let resolved = kertweaker::darwin::resolve(
        &sel(&[("dtrace", "on"), ("macf", "off"), ("zone_debug", "leaks")]),
        "",
    );
    let mut log = |_: &str| {};
    xnu::apply_to_tree(&t.xnu(), xnu::Arch::X86_64, &resolved.fragment, &mut log).unwrap();
    assert_ne!(
        fs::read_to_string(t.xnu().join("config").join("MASTER")).unwrap(),
        before
    );

    let restored = xnu::restore_tree(&t.xnu()).unwrap();
    // Both MASTER files were edited, so both have to come back. An earlier
    // version of this gave them the same backup name, and the architecture
    // file stayed edited.
    assert_eq!(restored, 2);
    assert_eq!(
        fs::read_to_string(t.xnu().join("config").join("MASTER")).unwrap(),
        before
    );
    assert_eq!(
        fs::read_to_string(t.xnu().join("config").join("MASTER.x86_64")).unwrap(),
        before_x86
    );
}

#[test]
fn the_users_own_xnu_lines_reach_the_tree() {
    let t = tree();
    let resolved = kertweaker::darwin::resolve(&BTreeMap::new(), "xnu:CONFIG_IOTRACE=y\n");
    let mut log = |_: &str| {};
    xnu::apply_to_tree(&t.xnu(), xnu::Arch::X86_64, &resolved.fragment, &mut log).unwrap();
    assert_eq!(
        xnu::tree_settings(&t.xnu(), xnu::Arch::X86_64).get("xnu:CONFIG_IOTRACE"),
        Some("y")
    );
    // And a line that is not a tunable never reaches a build file.
    let hostile = kertweaker::darwin::resolve(&BTreeMap::new(), "rm -rf /\nxnu:A; reboot=y\n");
    assert!(hostile.fragment.is_empty());
    let (text, handled) = xnu::edit_master(MASTER, &hostile.fragment);
    assert_eq!(text, MASTER);
    assert!(handled.is_empty());
    assert!(!text.contains("reboot"));
}

// ------------------------------------------------------------ the plan's shape

#[test]
fn the_stage_plan_matches_what_the_recipe_actually_needs() {
    let t = tree();

    // XNU options only: a source, a MASTER edit and a compile.
    let xnu_only = request(&t, sel(&[("dtrace", "on")]));
    let stages = build::new_job("plan-xnu".into(), xnu_only);
    let ids = stage_ids(&stages);
    assert!(ids.contains(&"source".to_string()), "{ids:?}");
    assert!(ids.contains(&"master".to_string()), "{ids:?}");
    assert!(ids.contains(&"build".to_string()), "{ids:?}");
    // Nothing runtime is touched, so there is nothing to apply.
    assert!(!ids.contains(&"apply".to_string()), "{ids:?}");

    // Runtime only: no source, no compiler, no MASTER.
    let runtime = Request {
        source: Source::None,
        ..request(&t, sel(&[("file_limits", "high"), ("keepsyms", "on")]))
    };
    let ids = stage_ids(&build::new_job("plan-runtime".into(), runtime));
    assert!(!ids.contains(&"source".to_string()), "{ids:?}");
    assert!(!ids.contains(&"master".to_string()), "{ids:?}");
    assert!(!ids.contains(&"build".to_string()), "{ids:?}");
    assert!(ids.contains(&"apply".to_string()), "{ids:?}");

    // Both halves at once.
    let both = request(&t, sel(&[("dtrace", "on"), ("file_limits", "high")]));
    let ids = stage_ids(&build::new_job("plan-both".into(), both));
    for needed in [
        "host", "source", "base", "tweaks", "master", "verify", "build", "apply",
    ] {
        assert!(
            ids.contains(&needed.to_string()),
            "{needed} missing from {ids:?}"
        );
    }

    // config_only never compiles and never changes the machine.
    let dry = Request {
        config_only: true,
        ..request(&t, sel(&[("dtrace", "on"), ("file_limits", "high")]))
    };
    let ids = stage_ids(&build::new_job("plan-dry".into(), dry));
    assert!(!ids.contains(&"build".to_string()), "{ids:?}");
    assert!(!ids.contains(&"apply".to_string()), "{ids:?}");
    assert!(ids.contains(&"verify".to_string()), "{ids:?}");
}

// ------------------------------------------------------- refusing to guess

#[test]
fn a_darwin_job_on_a_non_mac_fails_at_the_first_stage_with_a_reason() {
    // This test only means something off Darwin, which is where it runs.
    if Platform::Darwin.is_host() {
        return;
    }
    let t = tree();
    let job = run(request(
        &t,
        sel(&[("dtrace", "on"), ("file_limits", "high")]),
    ));
    let st = job.state.lock().unwrap();
    assert_eq!(st.status, Status::Failed);
    let error = st.error.clone().unwrap_or_default();
    assert!(error.contains("XNU"), "{error}");
    assert!(
        error.contains(".kernel"),
        "say what can still be done: {error}"
    );

    // It stopped at the host check, and nothing after it claims to have run.
    let host = st.stages.iter().find(|s| s.id == "host").unwrap();
    assert_eq!(host.state, StageState::Failed);
    assert!(st
        .stages
        .iter()
        .filter(|s| s.id != "host")
        .all(|s| s.state == StageState::Skipped));
    // Above all: the tree it was pointed at was not touched.
    assert_eq!(
        fs::read_to_string(t.xnu().join("config").join("MASTER")).unwrap(),
        MASTER
    );
    assert!(!t
        .xnu()
        .join("config")
        .join("MASTER.kertweaker-orig")
        .exists());
}

#[test]
fn a_linux_job_will_not_accept_an_xnu_tree_and_the_other_way_round() {
    let t = tree();
    // The Linux engine checks for a Linux tree, so an XNU tree is refused
    // before anything is downloaded, extracted or written.
    let linux = Request {
        platform: Platform::Linux,
        source: Source::Local(t.xnu()),
        workdir: t.workdir(),
        skip_tool_check: true,
        ..Request::default()
    };
    let job = run(linux);
    let st = job.state.lock().unwrap();
    assert_eq!(st.status, Status::Failed);
    assert!(st
        .error
        .clone()
        .unwrap_or_default()
        .contains("Linux kernel source tree"));
}

#[test]
fn a_platform_cannot_be_built_on_the_other_one() {
    // Not a missing feature: kbuild needs a Linux tree and a GNU toolchain,
    // XNU needs Xcode and an Apple SDK. Saying so up front is the honest
    // behaviour, and the message has to point at what can still be done.
    let host = kertweaker::platform::host();
    assert!(kertweaker::platform::build_blocker(host).is_none());
    let other = if host == Platform::Linux {
        Platform::Darwin
    } else {
        Platform::Linux
    };
    let why = kertweaker::platform::build_blocker(other).expect("the other platform is blocked");
    assert!(why.contains(other.kernel_name()), "{why}");
    assert!(why.contains(".kernel"), "{why}");
}

// ------------------------------------------------------ recipes across machines

#[test]
fn a_darwin_recipe_survives_a_trip_through_a_file() {
    // The point of a .kernel file on Darwin: put the recipe together anywhere,
    // including on the Linux box these tests run on, and open it on a Mac.
    let selections = sel(&[
        ("file_limits", "high"),
        ("delayed_ack", "off"),
        ("dtrace", "on"),
        ("kdp_interface", "en0"),
        ("xnu_config", "development"),
    ]);
    let mut r = kertweaker::recipe::Recipe::for_platform(Platform::Darwin);
    r.name = "mac-recipe".into();
    r.selections = selections.clone();
    r.extra = "sysctl:kern.ipc.somaxconn=1024\n".into();
    r.kernel_version = Some("xnu-10063.101.15".into());
    r.machine = Some("t8103".into());

    let (back, warnings) = kertweaker::recipe::parse(&r.render()).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(back, r);
    assert_eq!(back.platform, Platform::Darwin);

    // And it resolves to the same thing on the other side.
    let before = kertweaker::darwin::resolve(&r.selections, &r.extra);
    let after = kertweaker::darwin::resolve(&back.selections, &back.extra);
    assert_eq!(before.fragment, after.fragment);
    assert_eq!(
        tunables::scopes_touched(&after.fragment),
        vec![Scope::Sysctl, Scope::BootArg, Scope::Master]
    );
    assert_eq!(
        kertweaker::darwin::kernel_config(&back.selections),
        xnu::KernelConfig::Development
    );
}

#[test]
fn the_commands_a_recipe_would_run_are_derived_not_guessed() {
    // Built from a snapshot rather than a live machine, so this runs anywhere.
    let mut current = tunables::Settings::new();
    current.ingest_sysctl("kern.maxfiles: 49152\nkern.maxfilesperproc: 24576\n");
    current.ingest_boot_args("-v kdp_match_name=en0");

    let resolved = kertweaker::darwin::resolve(
        &sel(&[
            ("file_limits", "high"),
            ("keepsyms", "on"),
            ("dtrace", "on"),
        ]),
        "",
    );
    let steps = tunables::steps(&current, &resolved.fragment);
    let lines: Vec<String> = steps.iter().map(|s| s.shell()).collect();

    // Two sysctls, one at a time, so a refusal names itself.
    assert_eq!(
        lines.iter().filter(|l| l.contains("sysctl -w")).count(),
        2,
        "{lines:?}"
    );
    assert!(lines.iter().any(|l| l.contains("kern.maxfiles=131072")));
    // One nvram command, with the existing arguments preserved.
    let nvram: Vec<&String> = lines.iter().filter(|l| l.contains("nvram")).collect();
    assert_eq!(nvram.len(), 1, "{lines:?}");
    assert!(nvram[0].contains("kdp_match_name=en0"), "{}", nvram[0]);
    assert!(nvram[0].contains("keepsyms=1"), "{}", nvram[0]);
    assert!(nvram[0].contains("-v"), "{}", nvram[0]);
    // The XNU option is not something a command can apply.
    assert!(!lines.iter().any(|l| l.contains("CONFIG_DTRACE")));

    // Every command is shown with sudo for a person to read, and nothing in
    // them could be anything but a literal argument.
    for step in &steps {
        assert_eq!(step.command[0], "sudo");
        assert!(step
            .command
            .iter()
            .all(|a| !a.contains(';') && !a.contains('`')));
    }
}

#[test]
fn a_job_that_is_cancelled_before_it_starts_does_not_touch_the_tree() {
    let t = tree();
    let job = build::new_job("cancelled".into(), request(&t, sel(&[("dtrace", "on")])));
    job.request_cancel();
    let runner = job.clone();
    let handle = std::thread::spawn(move || build::run(runner));
    assert_ne!(
        build::wait(&job, Duration::from_secs(10)),
        Status::Running,
        "the job should have finished"
    );
    let _ = handle.join();
    assert_eq!(
        fs::read_to_string(t.xnu().join("config").join("MASTER")).unwrap(),
        MASTER
    );
}

#[test]
fn trees_are_told_apart_by_what_their_build_needs() {
    let t = tree();
    assert!(xnu::is_xnu_tree(&t.xnu()));
    assert!(!kertweaker::sources::is_kernel_tree(&t.xnu()));
    assert_eq!(xnu::tree_version(&t.xnu()).as_deref(), Some("10063.101.15"));
    // A directory that merely has the name is not a tree.
    let fake = t.root.join("xnu-lookalike");
    fs::create_dir_all(&fake).unwrap();
    assert!(!xnu::is_xnu_tree(&fake));
    assert_eq!(xnu::tree_version(Path::new("/nonexistent")), None);
}
