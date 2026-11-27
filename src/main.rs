//! Command-line entry point: starts the GUI by default, with subcommands for
//! people who would rather script it.

use kertweaker::api::{self, App};
use kertweaker::build::{self, Base, Output, Request, Source, Status};
use kertweaker::http::{self, Reply};
use kertweaker::platform::Platform;
use kertweaker::recipe::{self, Recipe};
use kertweaker::{catalog, darwin, kconfig, software, sources, system};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::time::Duration;

// A tiny wrapper around libc's `signal` for SIGPIPE, so we do not pull in
// the `libc` crate just to end gracefully when a pipe reader walks away.
extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
}

const DEFAULT_PORT: u16 = 7878;

const HELP: &str = "\
kertweaker - tweak a Linux or Darwin kernel, and build it for this machine

USAGE:
    kertweaker [gui] [FILE.kernel] [--port N] [--no-open] [--workdir DIR]
    kertweaker doctor [--platform NAME]
    kertweaker profiles | tweaks [--group ID] | apps [--platform NAME]
    kertweaker fragment [SELECTION]
    kertweaker build (--file FILE.kernel | --tree PATH | --kernel VERSION) [options]
    kertweaker export -o FILE.kernel [SELECTION] [--kernel VERSION] [--name NAME]
    kertweaker show FILE.kernel

COMMANDS:
    gui         Start the local web GUI (the default). Give it a .kernel file
                to open it with that kernel loaded.
    doctor      Check this machine for the tools a kernel build needs
    profiles    List the built-in profiles
    tweaks      List every tweak and its options
    apps        List software kertweaker can prepare a kernel for (Linux)
    fragment    Print the config fragment or tunables a selection produces
    build       Configure and build without the GUI
    export      Write a selection to a .kernel file
    show        Describe a .kernel file without building anything

PLATFORM:
    --platform NAME       linux (default) or darwin. Darwin tweaks are sysctls,
                          boot-args and XNU build options rather than Kconfig
                          symbols, and have their own catalog and profiles.
                          A kernel can only be built on its own platform.

SELECTION (fragment, build, export):
    --file FILE.kernel    Start from a .kernel file
    --profile ID          Start from a built-in profile
    --set TWEAK=OPTION    Set one tweak; repeatable, applied last
    --app ID              Add software and the kernel features it needs; repeatable
    --package NAME        Add a package to install alongside the kernel; repeatable

BUILD OPTIONS:
    --tree PATH           Build a source tree already on disk
    --kernel VERSION      Linux: download this version from kernel.org (6.12.1)
                          Darwin: this XNU tag (xnu-10063.101.15)
    --base WHAT           running (default) | defconfig | tree | /path/to/config
    --output FORMAT       image (default) | deb | rpm      (Linux only)
    --machine SOC         Darwin: the SoC to build XNU for. `none` on Intel;
                          arm64 needs a real one, such as t8103
    -j, --jobs N          Parallel jobs (default: sized to this machine)
    --config-only         Work out and verify the config, build nothing
    --clang               Build with LLVM=1                (Linux only)
    --clean               Run 'make clean' first
    --install             Linux: install the built image (needs root).
                          Darwin: run the sysctl and nvram commands (needs
                          root). A Darwin kernel is never installed for you.
    --yes                 Accept risky options without being asked
    --skip-tool-check     Build even if a required tool looks missing

EXPORT OPTIONS:
    -o, --out FILE        Where to write the .kernel file
    --name NAME           Name stored in the file
    --embed-config        Store the full starting point in the file, so it
                          reproduces the same result on any machine

GENERAL:
    --workdir DIR         Where sources, configs and logs live
                          (default: ~/.local/share/kertweaker)
    -h, --help            Show this help
    -V, --version         Show the version
";

#[derive(Default)]
struct Args {
    command: String,
    /// Which kernel the command is about. Absent means Linux.
    platform: Option<String>,
    /// Darwin: the SoC to build XNU for.
    machine: Option<String>,
    /// A second positional argument: the file for `show`, or for the GUI.
    path: Option<PathBuf>,
    port: Option<u16>,
    no_open: bool,
    workdir: Option<PathBuf>,
    group: Option<String>,
    file: Option<PathBuf>,
    profile: Option<String>,
    sets: Vec<(String, String)>,
    apps: Vec<String>,
    packages: Vec<String>,
    tree: Option<PathBuf>,
    kernel: Option<String>,
    base: Option<String>,
    output: Option<String>,
    jobs: Option<usize>,
    out: Option<PathBuf>,
    name: Option<String>,
    embed_config: bool,
    config_only: bool,
    clang: bool,
    clean: bool,
    install: bool,
    yes: bool,
    skip_tool_check: bool,
}

impl Args {
    fn workdir(&self) -> PathBuf {
        self.workdir.clone().unwrap_or_else(system::default_workdir)
    }

    /// The platform this invocation is about.
    ///
    /// `--platform` wins; otherwise a `.kernel` file's own platform does,
    /// because a Darwin recipe is not a Linux one and reading it as Linux
    /// would turn every tweak in it into a warning. With neither, Linux.
    fn platform(&self) -> Result<Platform, String> {
        if let Some(p) = &self.platform {
            return Platform::parse(p)
                .ok_or_else(|| format!("unknown platform {p:?}: use linux or darwin"));
        }
        if let Some(path) = self.file.as_ref().or(self.path.as_ref()) {
            if is_kernel_file(&path.to_string_lossy()) {
                if let Ok(text) = std::fs::read_to_string(path) {
                    if let Ok((r, _)) = recipe::parse(&text) {
                        return Ok(r.platform);
                    }
                }
            }
        }
        Ok(Platform::Linux)
    }
}

fn is_kernel_file(s: &str) -> bool {
    s.ends_with(&format!(".{}", recipe::EXTENSION))
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        command: "gui".into(),
        ..Args::default()
    };
    let mut it = std::env::args().skip(1);
    let mut seen_command = false;
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "-h" | "--help" | "help" => args.command = "help".into(),
            "-V" | "--version" => args.command = "version".into(),
            "--port" => {
                args.port = Some(
                    value("--port")?
                        .parse()
                        .map_err(|_| "--port needs a number")?,
                )
            }
            "--no-open" => args.no_open = true,
            "--workdir" => args.workdir = Some(PathBuf::from(value("--workdir")?)),
            "--group" => args.group = Some(value("--group")?),
            "--platform" => args.platform = Some(value("--platform")?),
            "--machine" => args.machine = Some(value("--machine")?),
            // Shorthands, because `--platform darwin` on every command gets old.
            "--darwin" | "--macos" => args.platform = Some("darwin".into()),
            "--linux" => args.platform = Some("linux".into()),
            "--file" => args.file = Some(PathBuf::from(value("--file")?)),
            "--profile" => args.profile = Some(value("--profile")?),
            "--set" => {
                let v = value("--set")?;
                let (k, o) = v.split_once('=').ok_or("--set expects TWEAK=OPTION")?;
                args.sets.push((k.to_string(), o.to_string()));
            }
            "--app" => args.apps.push(value("--app")?),
            "--package" => args.packages.push(value("--package")?),
            "--tree" => args.tree = Some(PathBuf::from(value("--tree")?)),
            "--kernel" => args.kernel = Some(value("--kernel")?),
            "--base" => args.base = Some(value("--base")?),
            "--output" => args.output = Some(value("--output")?),
            "-o" | "--out" => args.out = Some(PathBuf::from(value("--out")?)),
            "--name" => args.name = Some(value("--name")?),
            "--embed-config" => args.embed_config = true,
            "-j" | "--jobs" => {
                args.jobs = Some(
                    value("--jobs")?
                        .parse()
                        .map_err(|_| "--jobs needs a number")?,
                )
            }
            "--config-only" => args.config_only = true,
            "--clang" => args.clang = true,
            "--clean" => args.clean = true,
            "--install" => args.install = true,
            "--yes" => args.yes = true,
            "--skip-tool-check" => args.skip_tool_check = true,
            s if s.starts_with("-j") && s[2..].parse::<usize>().is_ok() => {
                args.jobs = s[2..].parse().ok();
            }
            // `kertweaker my.kernel` opens the GUI with that file loaded.
            s if !s.starts_with('-') && !seen_command && is_kernel_file(s) => {
                args.path = Some(PathBuf::from(s));
                seen_command = true;
            }
            s if !s.starts_with('-') && !seen_command => {
                args.command = s.to_string();
                seen_command = true;
            }
            s if !s.starts_with('-') && args.path.is_none() => {
                args.path = Some(PathBuf::from(s));
            }
            other => return Err(format!("unknown argument {other:?} (try --help)")),
        }
    }
    Ok(args)
}

fn main() -> ExitCode {
    // Piping into head, less or grep closes stdout mid-run. Rust's default
    // is to panic on the next print; that is loud and not useful. Treating
    // the reader walking away as a plain exit matches what every other CLI
    // does. SIGPIPE is 13; SIG_DFL is 0.
    // SAFETY: setting a signal handler is a libc call with no preconditions.
    unsafe { signal(13, 0) };

    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let result = match args.command.as_str() {
        "help" => {
            print!("{HELP}");
            Ok(())
        }
        "version" => {
            println!("kertweaker {}", kertweaker::VERSION);
            Ok(())
        }
        "gui" => cmd_gui(&args),
        "doctor" => cmd_doctor(&args),
        "profiles" => cmd_profiles(&args),
        "tweaks" => cmd_tweaks(&args),
        "apps" => cmd_apps(&args),
        "fragment" => cmd_fragment(&args),
        "build" => cmd_build(&args),
        "export" => cmd_export(&args),
        "show" => cmd_show(&args),
        other => Err(format!("unknown command {other:?} (try --help)")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Read and validate a `.kernel` file, printing any warnings to stderr.
fn load_recipe(path: &std::path::Path) -> Result<(Recipe, Vec<String>), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let (r, warnings) = recipe::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    for w in &warnings {
        eprintln!("warning: {w}");
    }
    Ok((r, warnings))
}

// ------------------------------------------------------------------------ gui

fn cmd_gui(args: &Args) -> Result<(), String> {
    let workdir = args.workdir();
    std::fs::create_dir_all(&workdir)
        .map_err(|e| format!("cannot create {}: {e}", workdir.display()))?;

    let preload = match args.path.as_ref().or(args.file.as_ref()) {
        Some(path) => Some(load_recipe(path)?),
        None => None,
    };

    // An explicit --port must be honoured or fail; the default may slide up.
    let candidates: Vec<u16> = match args.port {
        Some(p) => vec![p],
        None => (DEFAULT_PORT..DEFAULT_PORT + 20).collect(),
    };
    let listener = candidates
        .iter()
        .find_map(|p| TcpListener::bind(("127.0.0.1", *p)).ok())
        .ok_or_else(|| match args.port {
            Some(p) => format!("port {p} is already in use"),
            None => "no free port found near 7878 (pass --port)".to_string(),
        })?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();

    let mut app = App::new(workdir.clone(), port);
    if let Some((r, _)) = &preload {
        println!("Loaded {} from the .kernel file.", r.name);
    }
    app.preload = preload;
    let app = Arc::new(app);
    let url = app.url();
    println!("kertweaker {} is running.", kertweaker::VERSION);
    println!();
    println!("  Open:     {url}");
    println!("  Workdir:  {}", workdir.display());
    println!();
    println!("The link carries this run's access token and only works from this machine.");
    println!("Press Ctrl+C to stop.");

    if !args.no_open && open_browser(&url) {
        println!("(opened in your browser)");
    }

    // List the distribution's packages in the background, so the first
    // "is this installable?" check on the Review page does not wait for it.
    std::thread::spawn(software::warm_cache);

    let handler_app = app.clone();
    http::serve(listener, move |req| -> Reply {
        api::handle(&handler_app, req)
    })
    .map_err(|e| e.to_string())
}

/// Best effort: only when there is a desktop session to open a browser in.
fn open_browser(url: &str) -> bool {
    let has_display =
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
    if !has_display || system::which("xdg-open").is_none() {
        return false;
    }
    Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

// --------------------------------------------------------------------- doctor

fn cmd_doctor(args: &Args) -> Result<(), String> {
    match args.platform()? {
        Platform::Linux => cmd_doctor_linux(args),
        Platform::Darwin => cmd_doctor_darwin(args),
    }
}

/// `doctor` for Darwin. Reads the same things the GUI's machine panel does,
/// which on a Mac means `sysctl` and friends rather than `/proc`.
fn cmd_doctor_darwin(args: &Args) -> Result<(), String> {
    let workdir = args.workdir();
    let on_mac = Platform::Darwin.is_host();
    let os = darwin::system::os();
    let kernel = darwin::system::running_kernel();
    let cpu = darwin::system::cpu();

    println!("Machine");
    if !on_mac {
        println!(
            "  NOTE        this is {}, not a Mac. Nothing below was read from a running",
            kertweaker::platform::host().label()
        );
        println!("              Darwin kernel, and XNU cannot be built here.");
    }
    println!("  os          {}", os.pretty());
    println!("  kernel      {}", kernel.release);
    println!(
        "  built from  {}",
        kernel.xnu_tag.as_deref().unwrap_or("unknown")
    );
    println!(
        "  target      {}",
        kernel.target.as_deref().unwrap_or("unknown")
    );
    println!(
        "  machine cfg {}",
        darwin::system::machine_config()
            .unwrap_or_else(|| "unknown - set it with --machine for an arm64 build".into())
    );
    println!("  cpu         {} ({} threads)", cpu.model, cpu.threads);
    println!("  arch        {}", cpu.arch.as_str());
    println!("  memory      {} GiB", darwin::system::memory_gib());
    println!(
        "  free disk   {} GiB at {}",
        system::free_disk_gib(workdir.parent().unwrap_or(&workdir)),
        workdir.display()
    );
    println!(
        "  SIP         {}",
        match darwin::system::sip_enabled() {
            Some(true) => "ON - boot-args and installing a kernel are refused",
            Some(false) => "off - boot-args can be set, and nothing is protecting system files",
            None => "unknown",
        }
    );
    println!("  jobs        {} suggested", system::suggested_jobs());
    println!();

    println!("What can be changed");
    match darwin::system::sysctl_blocker() {
        None => println!("  sysctl      yes, immediately"),
        Some(why) => println!("  sysctl      {why}"),
    }
    match darwin::system::boot_args_blocker() {
        None => println!("  boot-args   yes, taking effect at the next boot"),
        Some(why) => println!("  boot-args   {why}"),
    }
    println!("  XNU options only in a source tree you compile");
    println!();

    println!("Build tools");
    let report = system::tool_report_for(Platform::Darwin);
    print_tool_report(&report);
    let pkgs = system::missing_packages_in(system::package_family_for(Platform::Darwin), &report);
    println!();
    if pkgs.missing_required.is_empty() {
        println!("Ready to build.");
        return Ok(());
    }
    println!("Most of what is missing comes with Xcode rather than a package manager:");
    println!("  xcode-select --install        # the command line tools");
    println!("  # and install Xcode itself for xcodebuild");
    if let Some(cmd) = pkgs.install_command {
        println!("For the rest:\n  {cmd}");
    }
    Err(format!(
        "missing required tools: {}",
        pkgs.missing_required.join(", ")
    ))
}

fn print_tool_report(report: &[system::ToolStatus]) {
    for t in report {
        let mark = if t.found {
            "ok     "
        } else if t.spec.required {
            "MISSING"
        } else {
            "absent "
        };
        println!(
            "  {mark} {:<17} {}{}",
            t.spec.tool,
            t.spec.why,
            match (t.spec.required, t.spec.output) {
                (true, _) => String::new(),
                (false, Some(out)) => format!(" (only for .{out} output)"),
                (false, None) => " (optional)".to_string(),
            }
        );
    }
}

fn cmd_doctor_linux(args: &Args) -> Result<(), String> {
    let workdir = args.workdir();
    let cpu = system::cpu();
    let os = system::os_release();
    println!("Machine");
    println!(
        "  distro      {}",
        os.get("PRETTY_NAME")
            .cloned()
            .unwrap_or_else(|| "unknown".into())
    );
    println!("  kernel      {}", system::uname("-r"));
    println!("  cpu         {} ({} threads)", cpu.model, cpu.threads);
    println!("  memory      {} GiB", system::memory_gib());
    println!(
        "  free disk   {} GiB at {}",
        system::free_disk_gib(workdir.parent().unwrap_or(&workdir)),
        workdir.display()
    );
    println!(
        "  config      {}",
        system::running_config_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "running kernel config not available".into())
    );
    println!(
        "  secure boot {}",
        match system::secure_boot() {
            Some(true) => "ON - an unsigned kernel will not boot",
            Some(false) => "off",
            None => "unknown",
        }
    );
    println!("  jobs        {} suggested", system::suggested_jobs());
    println!();
    println!("Build tools");
    let report = system::tool_report_for(Platform::Linux);
    print_tool_report(&report);
    let pkgs = system::missing_packages_in(system::package_family_for(Platform::Linux), &report);
    println!();
    let native = system::output_tools(pkgs.family, &report);
    if let (false, Some(cmd)) = (native.missing.is_empty(), native.install_command) {
        println!("For .{} package output, also run:\n  {cmd}\n", pkgs.family);
    }
    if pkgs.missing_required.is_empty() {
        println!("Ready to build.");
        Ok(())
    } else {
        if let Some(cmd) = pkgs.install_command {
            println!("Install what is missing with:\n  {cmd}");
        }
        Err(format!(
            "missing required tools: {}",
            pkgs.missing_required.join(", ")
        ))
    }
}

// -------------------------------------------------------------------- listing

fn cmd_profiles(args: &Args) -> Result<(), String> {
    let profiles = match args.platform()? {
        Platform::Linux => catalog::PROFILES,
        Platform::Darwin => darwin::catalog::PROFILES,
    };
    for p in profiles {
        println!("{:<12} {}", p.id, p.title);
        println!("             {}", p.desc);
        println!(
            "             {} tweaks; for: {}",
            p.selections.len(),
            p.recommended_for
        );
        println!();
    }
    Ok(())
}

fn cmd_tweaks(args: &Args) -> Result<(), String> {
    let platform = args.platform()?;
    let (groups, tweaks) = match platform {
        Platform::Linux => (catalog::GROUPS, catalog::tweaks()),
        Platform::Darwin => (darwin::catalog::GROUPS, darwin::catalog::tweaks()),
    };
    if platform == Platform::Darwin {
        println!("Darwin tweaks, by what they change and when it takes effect:");
        for scope in darwin::tunables::SCOPES {
            println!(
                "  {:<8} {:<18} takes effect {}",
                scope.prefix(),
                scope.label(),
                scope.when()
            );
        }
        println!();
    }
    for g in groups {
        if args.group.as_deref().is_some_and(|want| want != g.id) {
            continue;
        }
        println!("== {} ({}) ==", g.title, g.id);
        for t in tweaks.iter().filter(|t| t.group == g.id) {
            println!("  {}  - {}", t.id, t.title);
            match t.kind {
                catalog::Kind::Text | catalog::Kind::Number => {
                    println!("      --set {}=<value>   writes {}", t.id, t.symbol)
                }
                _ => {
                    for o in t.opts.iter().filter(|o| o.id != "keep") {
                        let risk = match o.risk {
                            catalog::Risk::Safe => "",
                            catalog::Risk::Caution => "  [caution]",
                            catalog::Risk::Risky => "  [risky]",
                        };
                        println!("      --set {}={:<16} {}{risk}", t.id, o.id, o.label);
                    }
                }
            }
        }
        println!();
    }
    Ok(())
}

fn cmd_apps(args: &Args) -> Result<(), String> {
    if args.platform()? == Platform::Darwin {
        println!("Software rides along with a Linux kernel only.");
        println!();
        println!("On Linux, picking an app turns on the kernel features it depends on - Steam");
        println!("needs 32-bit support, Docker needs its cgroup options. There is no Darwin");
        println!("equivalent: XNU has no options an application needs turned on, and macOS");
        println!("applications do not depend on kernel configuration the way those do.");
        println!();
        println!("Use your own package manager for software on a Mac.");
        return Ok(());
    }
    cmd_apps_linux();
    Ok(())
}

fn cmd_apps_linux() {
    let family = system::package_family();
    println!("Software kertweaker can prepare a kernel for. Apps cannot be compiled into a");
    println!("kernel; --app turns on the kernel features an app needs and adds it to the");
    println!("list of things to install alongside.");
    println!();
    for a in software::APPS {
        println!("--app {:<16} {}", a.id, a.title);
        println!("      {}", a.desc);
        println!(
            "      kernel options: {}",
            if a.kernel.is_empty() {
                "none needed".to_string()
            } else {
                a.kernel.len().to_string()
            }
        );
        let pkgs = a.packages(family);
        let how = match (pkgs.is_empty(), a.flatpak, a.script) {
            (false, _, _) => pkgs.join(" "),
            (true, Some(id), _) => format!("flatpak {id}"),
            (true, None, Some(url)) => format!("its own script, {url} (read it before running)"),
            (true, None, None) => "no package known for this distribution".to_string(),
        };
        println!("      installs:       {how}");
        println!();
    }
    println!("Anything else: --package NAME adds it to the install list as-is.");
}

// ------------------------------------------------------------------ selection

/// Everything a selection adds up to: a .kernel file, then a profile, then flags.
fn selection(args: &Args) -> Result<Recipe, String> {
    let platform = args.platform()?;
    let mut r = match &args.file {
        Some(path) => {
            let r = load_recipe(path)?.0;
            if args.platform.is_some() && r.platform != platform {
                return Err(format!(
                    "{} is a {} recipe, but --platform says {}",
                    path.display(),
                    r.platform.as_str(),
                    platform.as_str()
                ));
            }
            r
        }
        None => Recipe::for_platform(platform),
    };

    if let Some(id) = &args.profile {
        let profiles = match platform {
            Platform::Linux => catalog::PROFILES,
            Platform::Darwin => darwin::catalog::PROFILES,
        };
        let profile = profiles.iter().find(|p| p.id == id).ok_or_else(|| {
            format!(
                "no {} profile {id:?}; available: {}",
                platform.as_str(),
                profiles.iter().map(|p| p.id).collect::<Vec<_>>().join(", ")
            )
        })?;
        r.selections.extend(catalog::selections_of(profile));
    }
    for (k, v) in &args.sets {
        r.selections.insert(k.clone(), v.clone());
    }
    if !args.apps.is_empty() && platform == Platform::Darwin {
        return Err(
            "--app is for Linux: there are no XNU options an application needs turned on. \
             See 'kertweaker apps --platform darwin'."
                .into(),
        );
    }
    for id in &args.apps {
        if software::app(id).is_none() {
            return Err(format!(
                "{id:?} is not software kertweaker knows (see 'kertweaker apps'); \
                 use --package {id} to add it as a plain package"
            ));
        }
        if !r.software.contains(id) {
            r.software.push(id.clone());
        }
    }
    for name in &args.packages {
        if !software::valid_package(name) {
            return Err(format!("{name:?} is not a valid package name"));
        }
        if !r.packages.contains(name) {
            r.packages.push(name.clone());
        }
    }

    let resolved = resolve_recipe(&r);
    if !resolved.unknown.is_empty() {
        return Err(format!(
            "unknown {} tweak or option: {} (see 'kertweaker tweaks{}')",
            platform.as_str(),
            resolved.unknown.join(", "),
            match platform {
                Platform::Linux => "",
                Platform::Darwin => " --platform darwin",
            }
        ));
    }
    if let Some(v) = &args.kernel {
        match platform {
            Platform::Linux => {
                if !sources::valid_version(v) {
                    return Err(format!("{v:?} is not a valid kernel version"));
                }
                r.kernel_version = Some(v.clone());
            }
            Platform::Darwin => {
                r.kernel_version = Some(darwin::xnu::normalise_tag(v).ok_or_else(|| {
                    format!("{v:?} is not an XNU tag - they look like xnu-10063.101.15")
                })?);
            }
        }
    }
    if let Some(o) = &args.output {
        match (o.as_str(), platform) {
            ("image", _) => r.output = Some("image".into()),
            (f @ ("deb" | "rpm" | "tar"), Platform::Linux) => r.output = Some(f.to_string()),
            (f, Platform::Darwin) => {
                return Err(format!(
                    "--output {f} is for Linux: XNU builds a kernel image and there is no \
                     package format to put it in"
                ))
            }
            (other, _) => return Err(format!("unknown output format {other:?}")),
        }
    }
    if let Some(m) = &args.machine {
        if platform != Platform::Darwin {
            return Err("--machine only means something for an XNU build".into());
        }
        if !darwin::xnu::valid_machine(m) {
            return Err(format!(
                "{m:?} is not a machine config - expected a word such as `none` or `t8103`"
            ));
        }
        r.machine = Some(m.to_ascii_lowercase());
    }
    if args.clang {
        if platform == Platform::Darwin {
            return Err("--clang is for Linux: an XNU build always uses clang".into());
        }
        r.llvm = true;
    }
    if let Some(n) = &args.name {
        r.name = recipe::clean_name(n)
            .ok_or("--name: use letters, digits, spaces, dashes or underscores")?;
    }
    Ok(r)
}

/// Resolve a recipe with its own platform's catalog and parser.
fn resolve_recipe(r: &Recipe) -> catalog::Resolved {
    match r.platform {
        Platform::Linux => software::resolve(&r.selections, &r.software, &r.extra),
        Platform::Darwin => darwin::resolve(&r.selections, &r.extra),
    }
}

/// Render a recipe's fragment the way its platform writes one.
fn recipe_fragment_text(r: &Recipe, fragment: &[(String, kconfig::Value)]) -> String {
    match r.platform {
        Platform::Linux => catalog::fragment_text(fragment),
        Platform::Darwin => darwin::tunables::fragment_text(fragment),
    }
}

fn cmd_fragment(args: &Args) -> Result<(), String> {
    let r = selection(args)?;
    let resolved = resolve_recipe(&r);
    for n in &resolved.notes {
        eprintln!("# {}: {}", n.level, n.text);
    }
    print!("{}", recipe_fragment_text(&r, &resolved.fragment));
    Ok(())
}

// ---------------------------------------------------------------- .kernel files

fn cmd_show(args: &Args) -> Result<(), String> {
    let path = args
        .path
        .as_ref()
        .or(args.file.as_ref())
        .ok_or("which file? usage: kertweaker show FILE.kernel")?;
    let (r, _) = load_recipe(path)?;
    for line in r.summary() {
        println!("{line}");
    }
    let resolved = resolve_recipe(&r);
    println!(
        "  config     {} options set, risk: {}",
        resolved.fragment.len(),
        resolved.risk.as_str()
    );
    if r.platform == Platform::Darwin {
        // What a Darwin recipe asks for is spread over three mechanisms, and
        // which ones it touches is the first thing worth knowing about it.
        for scope in darwin::tunables::scopes_touched(&resolved.fragment) {
            let count = resolved
                .fragment
                .iter()
                .filter(|(k, _)| darwin::tunables::scope_of(k) == Some(scope))
                .count();
            println!(
                "             {count} {} change(s), taking effect {}",
                scope.label(),
                scope.when()
            );
        }
        println!();
        if Platform::Darwin.is_host() {
            let current = darwin::tunables::Settings::from_host();
            let steps = darwin::tunables::steps(&current, &resolved.fragment);
            if steps.is_empty() {
                println!("Nothing in it can be applied without building XNU.");
            } else {
                println!("To apply its runtime part on this machine:");
                for step in &steps {
                    println!("  {}", step.shell());
                }
            }
        } else {
            println!(
                "This is {}, so what this recipe would change here cannot be read.",
                kertweaker::platform::host().label()
            );
        }
        println!();
        println!(
            "Build or apply it with: kertweaker build --file {}",
            path.display()
        );
        return Ok(());
    }
    let family = system::package_family();
    let plan = software::plan(&r.software, &r.packages, family, &|p| {
        software::available(family, p)
    });
    if !plan.commands.is_empty() {
        println!();
        println!("To install its software on this machine:");
        for c in &plan.commands {
            println!("  {c}");
        }
    }
    for n in &plan.notes {
        println!("  note: {n}");
    }
    println!();
    println!(
        "Build it with: kertweaker build --file {}{}",
        path.display(),
        if r.kernel_version.is_some() {
            ""
        } else {
            " --kernel VERSION   (or --tree PATH)"
        }
    );
    Ok(())
}

fn cmd_export(args: &Args) -> Result<(), String> {
    let out = args
        .out
        .as_ref()
        .ok_or("where to? usage: kertweaker export -o FILE.kernel ...")?;
    let mut r = selection(args)?;

    // --base decides what the recipe starts from.
    match args.base.as_deref() {
        None => {}
        Some("running") => r.base = recipe::Base::Running,
        Some("defconfig") => r.base = recipe::Base::Defconfig,
        Some("tree") => return Err("--base tree cannot be exported; pass the config's path".into()),
        Some(path) => r.base = recipe::Base::Embedded(read_base_file(path, r.platform)?),
    }
    if args.embed_config && r.base == recipe::Base::Running {
        r.base = recipe::Base::Embedded(embed_running(r.platform)?);
    }
    if args.name.is_none() {
        // Name the recipe after its file unless told otherwise.
        if let Some(stem) = out.file_stem().and_then(|s| s.to_str()) {
            if let Some(n) = recipe::clean_name(stem) {
                r.name = n;
            }
        }
    }

    std::fs::write(out, r.render()).map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    println!("Wrote {}", out.display());
    for line in r.summary() {
        println!("{line}");
    }
    Ok(())
}

/// Read a file to embed as a recipe's starting point.
fn read_base_file(path: &str, platform: Platform) -> Result<String, String> {
    match platform {
        Platform::Linux => {
            let cfg = kconfig::Config::load(std::path::Path::new(path))
                .map_err(|e| format!("reading {path}: {e}"))?;
            if cfg.is_empty() {
                return Err(format!("{path} has no CONFIG_ options in it"));
            }
            Ok(cfg.render())
        }
        Platform::Darwin => {
            let text = std::fs::read_to_string(path).map_err(|e| format!("reading {path}: {e}"))?;
            let fragment = darwin::tunables::parse_fragment(&text);
            if fragment.is_empty() {
                return Err(format!("{path} has no tunables in it"));
            }
            Ok(darwin::tunables::fragment_text(&fragment))
        }
    }
}

/// Snapshot what this machine has, to embed in a recipe.
fn embed_running(platform: Platform) -> Result<String, String> {
    match platform {
        Platform::Linux => {
            let path = system::running_config_path()
                .ok_or("this machine does not expose its running kernel's config to embed")?;
            let cfg =
                kconfig::Config::load(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(cfg.render())
        }
        Platform::Darwin => {
            if !Platform::Darwin.is_host() {
                return Err(format!(
                    "this is {}, so there are no Darwin tunables here to embed",
                    kertweaker::platform::host().label()
                ));
            }
            let settings = darwin::tunables::Settings::from_host();
            if settings.is_empty() {
                return Err("could not read this machine's tunables".into());
            }
            // Only the runtime scopes: an XNU option belongs to a tree, not to
            // a machine, so embedding one here would be recording a guess.
            let snapshot: Vec<(String, darwin::tunables::Value)> = settings
                .in_scope(darwin::tunables::Scope::Sysctl)
                .into_iter()
                .chain(settings.in_scope(darwin::tunables::Scope::BootArg))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            Ok(darwin::tunables::fragment_text(&snapshot))
        }
    }
}

// ---------------------------------------------------------------------- build

fn cmd_build(args: &Args) -> Result<(), String> {
    let r = selection(args)?;
    if let Some(why) = kertweaker::platform::build_blocker(r.platform) {
        return Err(why);
    }

    // A Darwin recipe of nothing but sysctls and boot-args needs no source at
    // all, which is the common case and should not require a flag.
    let resolved = resolve_recipe(&r);
    let needs_source = match r.platform {
        Platform::Linux => true,
        Platform::Darwin => resolved
            .fragment
            .iter()
            .any(|(k, _)| darwin::tunables::scope_of(k) == Some(darwin::tunables::Scope::Master)),
    };
    let source = match (&args.tree, &r.kernel_version) {
        (Some(p), _) => Source::Local(p.clone()),
        (None, Some(v)) => Source::Download(v.clone()),
        (None, None) if !needs_source => Source::None,
        (None, None) => {
            return Err(match (args.file.is_some(), r.platform) {
                (_, Platform::Darwin) => "this selection includes XNU build options, so it \
                     needs --tree PATH or --kernel xnu-VERSION"
                    .into(),
                (true, _) => "this .kernel file does not pin a kernel version; pass --tree \
                     PATH or --kernel VERSION"
                    .into(),
                (false, _) => "pass --file FILE.kernel, --tree PATH or --kernel VERSION".into(),
            })
        }
    };
    // An explicit --base wins; otherwise the recipe's own starting point.
    let base = match args.base.as_deref() {
        Some("running") => Base::Running,
        Some("defconfig") => Base::Defconfig,
        Some("tree") => Base::Tree,
        Some(path) => Base::File(PathBuf::from(path)),
        None => match &r.base {
            recipe::Base::Running => Base::Running,
            recipe::Base::Defconfig => Base::Defconfig,
            recipe::Base::Embedded(text) => Base::Text(text.clone()),
        },
    };

    for n in &resolved.notes {
        eprintln!("{}: {}", n.level, n.text);
    }
    if resolved.fragment.is_empty() {
        return Err("nothing is selected, so there is nothing to do".into());
    }
    if resolved.risk == catalog::Risk::Risky && !args.yes {
        return Err(
            "this selection includes risky options; re-run with --yes to accept them".into(),
        );
    }

    let workdir = args.workdir();
    let req = Request {
        platform: r.platform,
        source,
        base,
        selections: r.selections.clone(),
        extra: r.extra.clone(),
        software: r.software.clone(),
        packages: r.packages.clone(),
        jobs: args
            .jobs
            .unwrap_or_else(system::suggested_jobs)
            .clamp(1, 256),
        output: Output::parse(r.output.as_deref().unwrap_or("image")),
        llvm: r.llvm,
        clean: args.clean,
        install: args.install,
        config_only: args.config_only,
        skip_tool_check: args.skip_tool_check,
        workdir,
        make: Request::make_cmd(),
        machine: r.machine.clone(),
    };

    let job = build::new_job(format!("cli-{}", std::process::id()), req);
    let runner = job.clone();
    let handle = std::thread::spawn(move || build::run(runner));

    // Mirror the job log to the terminal as it grows.
    let mut cursor = 0usize;
    loop {
        let (lines, finished) = {
            let st = job.state.lock().map_err(|_| "job state poisoned")?;
            let start = cursor.saturating_sub(st.dropped).min(st.log.len());
            let lines = st.log[start..].to_vec();
            cursor = st.dropped + st.log.len();
            (lines, st.status.finished())
        };
        for l in lines {
            println!("{l}");
        }
        if finished {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = handle.join();

    let st = job.state.lock().map_err(|_| "job state poisoned")?;
    println!();
    for s in &st.stages {
        println!(
            "  {:<8} {:<38} {}",
            format!("{:?}", s.state).to_lowercase(),
            s.title,
            s.detail
        );
    }
    if !st.unapplied.is_empty() {
        println!();
        println!(
            "{} requested option(s) did not stick - see the warnings above.",
            st.unapplied.len()
        );
    }
    if !st.artifacts.is_empty() {
        println!();
        println!("Built:");
        for (p, size) in &st.artifacts {
            println!("  {p}  ({:.1} MiB)", *size as f64 / 1048576.0);
        }
    }
    if st.status == Status::Done && !st.next_steps.is_empty() {
        println!();
        println!("Next:");
        for s in &st.next_steps {
            println!("  {s}");
        }
    }
    if st.status == Status::Done && !st.software.commands.is_empty() {
        println!();
        println!("Then install the software that goes with it:");
        for c in &st.software.commands {
            println!("  {c}");
        }
    }
    match st.status {
        Status::Done => Ok(()),
        Status::Cancelled => Err("build cancelled".into()),
        _ => Err(st.error.clone().unwrap_or_else(|| "build failed".into())),
    }
}
