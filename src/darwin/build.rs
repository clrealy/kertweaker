//! The Darwin build pipeline.
//!
//! It has two halves, and a recipe may use either or both:
//!
//! 1. **Runtime tunables.** Read what the machine has, work out what the
//!    recipe changes, and produce the `sudo sysctl -w` and `sudo nvram`
//!    commands that would apply it. If - and only if - the job was asked to
//!    apply them *and* is running as root, it runs the sysctl ones and reads
//!    every value back. Boot-args are written to NVRAM but cannot be verified
//!    until the machine reboots, and are reported as such rather than as
//!    failures.
//!
//! 2. **An XNU build.** Fetch or use an XNU tree, edit `config/MASTER`, and
//!    compile. The dependency projects XNU links against (`AvailabilityVersions`
//!    and `dtrace`, for `ctfconvert`) are built first when they are on disk,
//!    and their absence is reported up front rather than as a link error two
//!    stages later.
//!
//! What this will never do is install a kernel. On Intel that means turning SIP
//! off and overwriting `/System/Library/Kernels`; on Apple silicon it means
//! putting the machine into Permissive Security. Both are decisions for a
//! person, and the commands are printed for them to read.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::build::{bail_if_cancelled, Base, Job, Request, Source, Stage, StageState};
use crate::platform::Platform;

use super::tunables::{self, Scope, Settings};
use super::xnu::{self, Roots, Target};

/// Which halves of the pipeline a fragment asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shape {
    pub runtime: bool,
    pub xnu: bool,
}

pub fn shape(req: &Request) -> Shape {
    let resolved = super::resolve(&req.selections, &req.extra);
    let touched = tunables::scopes_touched(&resolved.fragment);
    Shape {
        runtime: touched
            .iter()
            .any(|s| matches!(s, Scope::Sysctl | Scope::BootArg)),
        // An XNU option, or an explicit source, means a tree is involved.
        xnu: touched.contains(&Scope::Master) || !matches!(req.source, Source::None),
    }
}

pub fn plan(req: &Request) -> Vec<Stage> {
    let shape = shape(req);
    let mut stages = vec![Stage::new("host", "Check this machine")];
    if shape.xnu {
        stages.push(Stage::new("source", "XNU source"));
    }
    stages.push(Stage::new("base", "What is set now"));
    stages.push(Stage::new("tweaks", "Work out the changes"));
    if shape.xnu {
        stages.push(Stage::new("master", "Edit config/MASTER"));
    }
    stages.push(Stage::new("verify", "Verify the result"));
    if !req.config_only {
        if shape.xnu {
            stages.push(Stage::new("deps", "Dependency projects"));
            stages.push(Stage::new("build", "Compile XNU"));
            stages.push(Stage::new("collect", "Collect artifacts"));
        }
        if shape.runtime {
            stages.push(Stage::new("apply", "Apply runtime changes"));
        }
    }
    stages
}

pub fn run(job: &Arc<Job>) -> Result<(), String> {
    let req = job.request.clone();
    fs::create_dir_all(&req.workdir).map_err(|e| format!("cannot create workdir: {e}"))?;
    let shape = shape(&req);
    let on_mac = Platform::Darwin.is_host();

    // ------------------------------------------------------------ 1. host
    job.begin("host");
    if !on_mac {
        job.finish("host", StageState::Failed, "not a Mac");
        return Err(crate::platform::build_blocker(Platform::Darwin)
            .unwrap_or_else(|| "this is not a Mac".into()));
    }
    let os = super::system::os();
    let kernel = super::system::running_kernel();
    let sip = super::system::sip_enabled();
    job.log(&format!(
        "{} (build {}), kernel {}",
        os.pretty(),
        if os.build.is_empty() {
            "unknown"
        } else {
            &os.build
        },
        kernel.release
    ));
    if let Some(tag) = &kernel.xnu_tag {
        job.log(&format!("This kernel was built from {tag}"));
    }
    match sip {
        Some(true) => job
            .log("System Integrity Protection is on: sysctls still work, boot-args mostly do not."),
        Some(false) => job.log("System Integrity Protection is off."),
        None => job.log("Could not tell whether System Integrity Protection is on."),
    }
    if shape.xnu && !req.config_only && !req.skip_tool_check {
        let report = crate::system::tool_report_for(Platform::Darwin);
        let missing: Vec<&str> = report
            .iter()
            .filter(|t| t.spec.required && !t.found)
            .map(|t| t.spec.tool)
            .collect();
        if !missing.is_empty() {
            job.log(
                "Most of these come with Xcode: `xcode-select --install` for the command \
                 line tools, and Xcode itself for xcodebuild.",
            );
            job.finish("host", StageState::Failed, missing.join(", "));
            return Err(format!("missing build tools: {}", missing.join(", ")));
        }
    }
    job.finish(
        "host",
        StageState::Done,
        format!(
            "{}, {}",
            os.pretty(),
            match sip {
                Some(true) => "SIP on",
                Some(false) => "SIP off",
                None => "SIP unknown",
            }
        ),
    );
    bail_if_cancelled(job)?;

    // ---------------------------------------------------------- 2. source
    let mut tree: Option<PathBuf> = None;
    let target = Target {
        config: super::kernel_config(&req.selections),
        arch: xnu::Arch::host(),
        machine: req
            .machine
            .clone()
            .or_else(super::system::machine_config)
            .unwrap_or_else(|| xnu::default_machine(xnu::Arch::host())),
    };
    if shape.xnu {
        job.begin("source");
        let found = match &req.source {
            Source::Local(p) => {
                if !xnu::is_xnu_tree(p) {
                    job.finish("source", StageState::Failed, "not an XNU tree");
                    return Err(format!(
                        "{} is not an XNU source tree (no config/MASTER, osfmk or bsd)",
                        p.display()
                    ));
                }
                p.clone()
            }
            Source::Download(tag) => {
                let Some(tag) = xnu::normalise_tag(tag) else {
                    job.finish("source", StageState::Failed, "bad tag");
                    return Err(format!(
                        "{tag:?} is not an XNU tag - they look like xnu-10063.101.15"
                    ));
                };
                let url = xnu::tarball_url(&tag);
                let tarball = {
                    let j = job.clone();
                    crate::sources::download(
                        &url,
                        &req.workdir.join("downloads"),
                        &mut |l| j.log(l),
                        &job.cancel,
                    )
                    .map_err(|e| {
                        job.finish("source", StageState::Failed, "download failed");
                        e.to_string()
                    })?
                };
                let j = job.clone();
                crate::sources::extract_with(
                    &tarball,
                    &req.workdir.join("sources"),
                    &mut |l| j.log(l),
                    &xnu::is_xnu_tree,
                )
                .map_err(|e| {
                    job.finish("source", StageState::Failed, "extract failed");
                    e.to_string()
                })?
            }
            Source::None => {
                job.finish("source", StageState::Failed, "no source");
                return Err(
                    "this recipe changes XNU build options, so it needs an XNU source tree \
                     or a tag to download"
                        .into(),
                );
            }
        };
        let version = xnu::tree_version(&found).unwrap_or_else(|| "unknown".into());
        if let Ok(mut st) = job.state.lock() {
            st.tree = Some(found.clone());
        }
        job.log(&format!("XNU {} at {}", version, found.display()));
        if let Some(why) = target.blocker() {
            job.finish("source", StageState::Failed, "no machine config");
            return Err(why);
        }
        job.log(&format!(
            "Building TARGET_CONFIGS=\"{}\"",
            target.target_configs()
        ));
        tree = Some(found);
        job.finish("source", StageState::Done, format!("XNU {version}"));
        bail_if_cancelled(job)?;
    }

    // ------------------------------------------------------------ 3. base
    job.begin("base");
    let (base, base_desc) = read_base(&req, tree.as_deref(), target.arch)?;
    job.log(&format!("Starting point: {base_desc}"));
    job.finish("base", StageState::Done, base_desc);
    bail_if_cancelled(job)?;

    // ---------------------------------------------------------- 4. tweaks
    job.begin("tweaks");
    let resolved = super::resolve(&req.selections, &req.extra);
    if !resolved.unknown.is_empty() {
        job.finish("tweaks", StageState::Failed, "unknown tweaks");
        return Err(format!("unknown tweaks: {}", resolved.unknown.join(", ")));
    }
    for c in &resolved.conflicts {
        job.log(&format!(
            "note: {} set {}={} after {} set it to {}",
            c.winning_tweak, c.symbol, c.winning_value, c.previous_tweak, c.previous_value
        ));
    }
    for n in &resolved.notes {
        job.log(&format!("note: {}", n.text));
    }
    let mut wanted = base.clone();
    let changed = wanted.merge(&resolved.fragment);
    let fragment_path = req
        .workdir
        .join("configs")
        .join(format!("{}.fragment", job.id));
    let _ = fs::create_dir_all(fragment_path.parent().unwrap_or(&req.workdir));
    let _ = fs::write(&fragment_path, tunables::fragment_text(&resolved.fragment));
    if let Ok(mut st) = job.state.lock() {
        st.diff_count = tunables::diff(&base, &wanted).len();
        st.config_path = Some(fragment_path.clone());
    }
    for scope in tunables::scopes_touched(&resolved.fragment) {
        let n = resolved
            .fragment
            .iter()
            .filter(|(k, _)| tunables::scope_of(k) == Some(scope))
            .count();
        job.log(&format!(
            "{n} {} change(s), which take effect {}",
            scope.label(),
            scope.when()
        ));
    }
    job.finish(
        "tweaks",
        StageState::Done,
        format!(
            "{} keys requested, {} differ from what is set now",
            resolved.fragment.len(),
            changed.len()
        ),
    );
    bail_if_cancelled(job)?;

    // ---------------------------------------------------------- 5. master
    if shape.xnu {
        let tree = tree.as_deref().expect("xnu shape implies a tree");
        job.begin("master");
        let j = job.clone();
        let handled = xnu::apply_to_tree(tree, target.arch, &resolved.fragment, &mut |l| j.log(l))
            .map_err(|e| {
                job.finish("master", StageState::Failed, "could not edit MASTER");
                e.to_string()
            })?;
        job.finish(
            "master",
            StageState::Done,
            format!("{} option(s) written", handled.len()),
        );
        bail_if_cancelled(job)?;
    }

    // ---------------------------------------------------------- 6. verify
    //
    // Verification reads back only what can be read back. A sysctl we have not
    // applied yet is the recipe's *intent*, not its result, so at this point
    // only the XNU side is checkable; the runtime side is checked after the
    // apply stage, and reported as deferred until then.
    job.begin("verify");
    let mut result = base.clone();
    if shape.xnu {
        if let Some(tree) = tree.as_deref() {
            merge_tree(&mut result, tree, target.arch);
        }
    }
    let deferred_now: Vec<Scope> = if req.config_only || !req.install {
        vec![Scope::Sysctl, Scope::BootArg]
    } else {
        vec![Scope::BootArg]
    };
    let verification = tunables::check(
        &resolved.fragment,
        &result,
        &deferred_now,
        super::catalog::ALIASES,
    );
    report_verification(job, &verification, &resolved.fragment);
    let steps = tunables::steps(&base, &resolved.fragment);
    // Packages a recipe carries are just names here - there are no apps on the
    // Darwin side, because XNU has no options an application needs turned on.
    // The install command is shown, never run, exactly as on Linux.
    let family = crate::system::package_family_for(Platform::Darwin);
    let software_plan = crate::software::plan(&[], &req.packages, family, &|p| {
        crate::software::available(family, p)
    });
    for note in &software_plan.notes {
        job.log(&format!("note: {note}"));
    }
    if let Ok(mut st) = job.state.lock() {
        st.unapplied = verification.unapplied.clone();
        st.deferred = verification.deferred.clone();
        st.steps = steps.clone();
        st.software = software_plan;
        st.advice = advise(&req, &resolved.fragment, sip, shape);
    }
    let advice: Vec<String> = job
        .state
        .lock()
        .map(|s| s.advice.clone())
        .unwrap_or_default();
    for line in &advice {
        job.log(&format!("note: {line}"));
    }
    job.finish(
        "verify",
        StageState::Done,
        if verification.unapplied.is_empty() {
            format!(
                "nothing refused so far, {} change(s) still to take effect",
                verification.deferred.len()
            )
        } else {
            format!(
                "{} of {} requested keys did not stick",
                verification.unapplied.len(),
                resolved.fragment.len()
            )
        },
    );

    if req.config_only {
        if let Ok(mut st) = job.state.lock() {
            st.next_steps = next_steps(&steps, &[], &target, sip);
        }
        return Ok(());
    }
    bail_if_cancelled(job)?;

    // ------------------------------------------------------- 7. XNU build
    let mut artifacts: Vec<(String, u64)> = Vec::new();
    if shape.xnu {
        let tree = tree.as_deref().expect("xnu shape implies a tree");
        let build_dir = req.workdir.join("xnu-build").join(&job.id);
        let roots = Roots::under(&build_dir, tree);
        roots
            .create()
            .map_err(|e| format!("cannot create build directories: {e}"))?;

        job.begin("deps");
        let deps = xnu::find_dependencies(tree);
        if deps.is_empty() {
            job.log(
                "Neither AvailabilityVersions nor dtrace was found next to the tree. XNU links \
                 against ctfconvert from dtrace, so the build will very likely stop there.",
            );
            for (name, repo) in xnu::DEPENDENCIES {
                job.log(&format!("  get {name} from {repo}"));
            }
            job.finish("deps", StageState::Skipped, "not found next to the tree");
        } else {
            let mut built = Vec::new();
            for dir in &deps {
                for cmd in xnu::dependency_commands(dir, &roots, target.arch, &req.make) {
                    job.log(&format!("$ {}", cmd.shell()));
                    run_cmd(job, &cmd)?;
                    built.push(cmd.label);
                }
            }
            job.finish("deps", StageState::Done, built.join(", "));
        }
        bail_if_cancelled(job)?;

        job.begin("build");
        if let Ok(mut st) = job.state.lock() {
            st.phase = "compiling".into();
        }
        for cmd in xnu::build_commands(&roots, &target, req.jobs, &req.make) {
            job.log(&format!("$ {}", cmd.shell()));
            run_cmd(job, &cmd)?;
        }
        let objects = job.state.lock().map(|s| s.objects).unwrap_or(0);
        job.finish(
            "build",
            StageState::Done,
            format!("{objects} objects compiled"),
        );
        bail_if_cancelled(job)?;

        job.begin("collect");
        let found = xnu::collect_artifacts(&roots, &target);
        artifacts = found
            .iter()
            .map(|(p, s)| (p.to_string_lossy().into_owned(), *s))
            .collect();
        let total: u64 = found.iter().map(|(_, s)| s).sum();
        if let Ok(mut st) = job.state.lock() {
            st.artifacts = artifacts.clone();
        }
        job.finish(
            "collect",
            StageState::Done,
            format!(
                "{} file(s), {:.1} MiB",
                artifacts.len(),
                total as f64 / 1048576.0
            ),
        );
    }

    // ----------------------------------------------------------- 8. apply
    if shape.runtime {
        job.begin("apply");
        if !req.install {
            job.log("Not applying anything: the commands are listed below for you to run.");
            job.finish("apply", StageState::Skipped, "not requested");
        } else if !crate::system::is_root() {
            job.log("Not running as root, so nothing was changed.");
            job.finish(
                "apply",
                StageState::Skipped,
                "needs root - run the commands below yourself",
            );
        } else {
            if let Ok(mut st) = job.state.lock() {
                st.phase = "applying".into();
            }
            let applied = apply_runtime(job, &steps)?;
            // Now the sysctls are in place, read them back for real.
            let mut after = Settings::from_host();
            if let Some(tree) = tree.as_deref() {
                merge_tree(&mut after, tree, target.arch);
            }
            let recheck = tunables::check(
                &resolved.fragment,
                &after,
                &[Scope::BootArg],
                super::catalog::ALIASES,
            );
            report_verification(job, &recheck, &resolved.fragment);
            if let Ok(mut st) = job.state.lock() {
                st.unapplied = recheck.unapplied.clone();
                st.deferred = recheck.deferred.clone();
            }
            job.finish(
                "apply",
                StageState::Done,
                format!(
                    "{applied} command(s) run, {} change(s) waiting for a reboot",
                    recheck.deferred.len()
                ),
            );
        }
    }

    if let Ok(mut st) = job.state.lock() {
        st.next_steps = next_steps(&steps, &artifacts, &target, sip);
    }
    if !target.machine.is_empty() {
        // Keep the target on the record: a kernel built for the wrong SoC is
        // the kind of thing that is easier to see here than at boot.
        job.log(&format!(
            "Target was {} ({})",
            target.target_configs(),
            target.config.image_name()
        ));
    }
    Ok(())
}

/// Read what the recipe starts from.
fn read_base(
    req: &Request,
    tree: Option<&Path>,
    arch: xnu::Arch,
) -> Result<(Settings, String), String> {
    match &req.base {
        Base::Running => {
            let mut s = Settings::from_host();
            if s.is_empty() {
                return Err(
                    "could not read anything from this machine - is `sysctl` on the PATH?".into(),
                );
            }
            let description = format!(
                "this machine ({} sysctls, {} boot-args)",
                s.count_in(Scope::Sysctl),
                s.count_in(Scope::BootArg)
            );
            // An XNU option's "before" value has to come from the tree, since
            // the running kernel cannot say what a source tree has set.
            if let Some(tree) = tree {
                merge_tree(&mut s, tree, arch);
            }
            Ok((s, description))
        }
        Base::Defconfig | Base::Tree => {
            let tree = tree.ok_or(
                "starting from the tree's own options needs an XNU source tree to read them from",
            )?;
            let s = xnu::tree_settings(tree, arch);
            if s.is_empty() {
                return Err(format!(
                    "{} has no readable config/MASTER options",
                    tree.display()
                ));
            }
            let description = format!(
                "{}'s own config/MASTER ({} options)",
                tree.display(),
                s.len()
            );
            Ok((s, description))
        }
        Base::File(p) => {
            let text =
                fs::read_to_string(p).map_err(|e| format!("reading {}: {e}", p.display()))?;
            let fragment = tunables::parse_fragment(&text);
            if fragment.is_empty() {
                return Err(format!("{} had no tunables in it", p.display()));
            }
            let mut s = Settings::new();
            s.merge(&fragment);
            Ok((s, format!("{} ({} keys)", p.display(), fragment.len())))
        }
        Base::Text(text) => {
            let fragment = tunables::parse_fragment(text);
            if fragment.is_empty() {
                return Err("the pasted starting point had no tunables in it".into());
            }
            let mut s = Settings::new();
            s.merge(&fragment);
            Ok((s, format!("a pasted snapshot ({} keys)", fragment.len())))
        }
    }
}

fn report_verification(
    job: &Arc<Job>,
    v: &tunables::Verification,
    _fragment: &[(String, tunables::Value)],
) {
    for u in &v.unapplied {
        job.log(&format!(
            "warning: wanted {}, got {}",
            tunables::format_line(&u.symbol, &u.wanted),
            if u.present {
                tunables::format_line(&u.symbol, &u.actual)
            } else {
                format!("{} unavailable on this kernel or in this tree", u.symbol)
            }
        ));
    }
    for key in &v.deferred {
        let when = tunables::scope_of(key).map(|s| s.when()).unwrap_or("later");
        job.log(&format!("{key} takes effect {when}"));
    }
}

/// Run the sysctl steps. Boot-args are written too, but nothing can confirm
/// them until a reboot, so they are reported rather than verified.
fn apply_runtime(job: &Arc<Job>, steps: &[tunables::Step]) -> Result<usize, String> {
    let mut done = 0;
    for step in steps {
        // The `sudo` in the displayed command is for a person to type. We are
        // already root here, so run the tool directly.
        let args: Vec<&str> = step
            .command
            .iter()
            .map(String::as_str)
            .skip_while(|a| *a == "sudo")
            .collect();
        let Some((program, rest)) = args.split_first() else {
            continue;
        };
        job.log(&format!("$ {}", step.shell()));
        let out = std::process::Command::new(program)
            .args(rest)
            .output()
            .map_err(|e| format!("could not run {program}: {e}"))?;
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !out.status.success() {
            // One refused sysctl is not a reason to abandon the rest: the point
            // of this tool is to say which one the kernel would not take.
            job.log(&format!(
                "warning: {} failed{}",
                step.what,
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            ));
            continue;
        }
        done += 1;
    }
    Ok(done)
}

/// Stream one XNU build command's output into the job log.
fn run_cmd(job: &Arc<Job>, cmd: &xnu::Cmd) -> Result<(), String> {
    crate::build::run_streamed(job, &cmd.program, &cmd.args, &cmd.cwd, &cmd.label, false).map_err(
        |e| {
            let tail = job
                .state
                .lock()
                .map(|s| {
                    s.log
                        .iter()
                        .rev()
                        .take(40)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            match xnu::explain_failure(&tail) {
                Some(hint) => {
                    job.log(&format!("note: {hint}"));
                    format!("{e} - {hint}")
                }
                None => e,
            }
        },
    )
}

/// Plain-language observations, the Darwin equivalent of `build::advise`.
fn advise(
    req: &Request,
    fragment: &[(String, tunables::Value)],
    sip: Option<bool>,
    shape: Shape,
) -> Vec<String> {
    let mut out = Vec::new();
    let touches = |scope: Scope| {
        fragment
            .iter()
            .any(|(k, _)| tunables::scope_of(k) == Some(scope))
    };

    if touches(Scope::BootArg) {
        if sip == Some(true) {
            out.push(
                "This recipe changes boot-args, and System Integrity Protection is on, which \
                 refuses most of them. The command is still shown, and it will very likely be \
                 rejected until SIP is turned off from Recovery."
                    .to_string(),
            );
        }
        out.push(
            "Boot-args are a single NVRAM string shared by everything that uses it. kertweaker \
             merges its changes into what is already there rather than replacing it, so \
             anything you set by hand survives."
                .to_string(),
        );
    }
    if touches(Scope::Sysctl) && req.install {
        out.push(format!(
            "A sysctl is gone at the next boot. To make these stick, put them in {} - \
             kertweaker shows the exact lines.",
            tunables::SYSCTL_CONF
        ));
    }
    if shape.xnu {
        out.push(
            "XNU has no dependency solver to ask, so an option that needs another one shows up \
             as a compile error rather than as a warning here. If the build fails in a file you \
             did not touch, that is usually why."
                .to_string(),
        );
    }
    if shape.xnu && !shape.runtime && req.config_only {
        out.push(
            "Nothing was compiled, so the edited config/MASTER is all this run produced. The \
             tree's original files were kept alongside as .kertweaker-orig."
                .to_string(),
        );
    }
    out
}

fn next_steps(
    steps: &[tunables::Step],
    artifacts: &[(String, u64)],
    target: &Target,
    sip: Option<bool>,
) -> Vec<String> {
    let mut out = Vec::new();
    if !steps.is_empty() {
        out.push("To apply the runtime changes yourself:".to_string());
        for step in steps {
            out.push(step.shell());
        }
        if steps.iter().any(|s| s.scope == Scope::Sysctl) {
            out.push(format!(
                "Those sysctls are lost at the next boot. To keep them, add the same \
                 name=value lines to {}.",
                tunables::SYSCTL_CONF
            ));
        }
        if steps.iter().any(|s| s.scope == Scope::BootArg) {
            out.push("Boot-args take effect at the next boot, not now.".to_string());
        }
    }
    if !artifacts.is_empty() {
        let paths: Vec<(PathBuf, u64)> = artifacts
            .iter()
            .map(|(p, s)| (PathBuf::from(p), *s))
            .collect();
        out.extend(xnu::install_steps(&paths, target, sip));
    }
    out
}

/// Overlay an XNU tree's MASTER options onto a settings snapshot.
fn merge_tree(settings: &mut Settings, tree: &Path, arch: xnu::Arch) {
    let master = xnu::tree_settings(tree, arch);
    for key in master.keys().cloned().collect::<Vec<String>>() {
        if let Some(value) = master.raw(&key) {
            settings.set(&key, value.clone());
        }
    }
}

/// A blank Darwin request, for the CLI and for tests.
pub fn request_for(workdir: &Path) -> Request {
    Request {
        platform: Platform::Darwin,
        workdir: workdir.to_path_buf(),
        jobs: crate::system::suggested_jobs(),
        ..Request::default()
    }
}
