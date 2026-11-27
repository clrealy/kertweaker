//! Running the build: stages, streamed logs, cancellation and verification.
//!
//! One [`Job`] owns a sequence of stages. Everything a caller needs to render
//! progress lives behind a single mutex, and the SSE endpoint just reads new
//! log lines from a cursor, so a slow client can never stall the build.

use crate::catalog;
use crate::json::Json;
use crate::kconfig::{self, Config};
use crate::platform::Platform;
use crate::sources;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Keep this many log lines in memory; the full log always goes to disk.
const LOG_MEMORY_LINES: usize = 4000;

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

// ------------------------------------------------------------------- request

#[derive(Debug, Clone)]
pub enum Source {
    /// A kernel tree already on disk.
    Local(PathBuf),
    /// Download and extract this version: a kernel.org release on Linux, an
    /// XNU tag on Darwin.
    Download(String),
    /// No source at all. Only meaningful on Darwin, where a recipe of nothing
    /// but `sysctl` and `boot-args` changes needs no tree and no compiler.
    None,
}

#[derive(Debug, Clone)]
pub enum Base {
    /// The config of the running kernel (`/proc/config.gz` or `/boot/config-*`).
    Running,
    /// A `.config` file on disk.
    File(PathBuf),
    /// `make defconfig`.
    Defconfig,
    /// Whatever `.config` the tree already has.
    Tree,
    /// A pasted `.config`.
    Text(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// bzImage + modules, installed with `make modules_install install`.
    Image,
    /// `make bindeb-pkg` - .deb files you install with dpkg.
    Deb,
    /// `make binrpm-pkg`.
    Rpm,
    /// `make tarbz2-pkg`-style tarball.
    Tar,
}

impl Output {
    pub fn parse(s: &str) -> Output {
        match s {
            "deb" => Output::Deb,
            "rpm" => Output::Rpm,
            "tar" => Output::Tar,
            _ => Output::Image,
        }
    }
    pub fn make_target(self) -> &'static str {
        match self {
            Output::Image => "all",
            Output::Deb => "bindeb-pkg",
            Output::Rpm => "binrpm-pkg",
            Output::Tar => "tarxz-pkg",
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Output::Image => "image",
            Output::Deb => "deb",
            Output::Rpm => "rpm",
            Output::Tar => "tar",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Request {
    /// Which kernel this builds. Decides the catalog, the config language and
    /// which engine runs.
    pub platform: Platform,
    pub source: Source,
    pub base: Base,
    pub selections: BTreeMap<String, String>,
    pub extra: String,
    /// Apps whose kernel requirements are layered in (see [`crate::software`]).
    pub software: Vec<String>,
    /// Extra package names to install alongside the kernel.
    pub packages: Vec<String>,
    pub jobs: usize,
    pub output: Output,
    pub llvm: bool,
    pub clean: bool,
    /// Install the built kernel. Only honoured when running as root.
    pub install: bool,
    /// Stop after the config is resolved and verified; build nothing.
    pub config_only: bool,
    /// Build even though a required tool looks missing. For the rare case
    /// where a toolchain is installed under a name `which` does not find.
    pub skip_tool_check: bool,
    pub workdir: PathBuf,
    /// The `make` to invoke. Overridable so tests can drive a stub kbuild.
    pub make: String,
    /// Darwin only: the SoC to build XNU for (`none` on Intel).
    pub machine: Option<String>,
}

impl Default for Request {
    fn default() -> Request {
        Request {
            platform: Platform::Linux,
            source: Source::None,
            base: Base::Running,
            selections: BTreeMap::new(),
            extra: String::new(),
            software: Vec::new(),
            packages: Vec::new(),
            jobs: 1,
            output: Output::Image,
            llvm: false,
            clean: false,
            install: false,
            config_only: false,
            skip_tool_check: false,
            workdir: PathBuf::new(),
            make: Request::make_cmd(),
            machine: None,
        }
    }
}

impl Request {
    pub fn make_cmd() -> String {
        std::env::var("KERTWEAKER_MAKE").unwrap_or_else(|_| "make".to_string())
    }
}

// --------------------------------------------------------------------- stages

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageState {
    Pending,
    Running,
    Done,
    Failed,
    Skipped,
}

impl StageState {
    fn as_str(self) -> &'static str {
        match self {
            StageState::Pending => "pending",
            StageState::Running => "running",
            StageState::Done => "done",
            StageState::Failed => "failed",
            StageState::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Stage {
    pub id: &'static str,
    pub title: &'static str,
    pub state: StageState,
    pub detail: String,
    pub started: Option<f64>,
    pub ended: Option<f64>,
}

impl Stage {
    pub(crate) fn new(id: &'static str, title: &'static str) -> Stage {
        Stage {
            id,
            title,
            state: StageState::Pending,
            detail: String::new(),
            started: None,
            ended: None,
        }
    }
    fn to_json(&self) -> Json {
        Json::obj(vec![
            ("id", Json::s(self.id)),
            ("title", Json::s(self.title)),
            ("state", Json::s(self.state.as_str())),
            ("detail", Json::s(self.detail.clone())),
            (
                "seconds",
                match (self.started, self.ended) {
                    (Some(s), Some(e)) => Json::n(e - s),
                    (Some(s), None) => Json::n(now_secs() - s),
                    _ => Json::Null,
                },
            ),
        ])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    Done,
    Failed,
    Cancelled,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Cancelled => "cancelled",
        }
    }
    pub fn finished(self) -> bool {
        !matches!(self, Status::Running)
    }
}

/// Everything about a job that changes while it runs.
pub struct JobState {
    pub status: Status,
    pub stages: Vec<Stage>,
    pub log: Vec<String>,
    /// Lines dropped from the front of `log`, so cursors stay meaningful.
    pub dropped: usize,
    pub started: f64,
    pub ended: Option<f64>,
    pub error: Option<String>,
    pub artifacts: Vec<(String, u64)>,
    pub next_steps: Vec<String>,
    pub unapplied: Vec<kconfig::Unapplied>,
    /// Requested as modules, built in instead.
    pub builtin_instead: Vec<String>,
    /// Requests that were written but cannot be read back yet, because they
    /// only take effect at the next boot or in a kernel you compile. Darwin
    /// only; on Linux everything is verifiable before the build starts.
    pub deferred: Vec<String>,
    /// Darwin only: the commands that would apply the runtime part of this
    /// recipe. Shown, not run, unless the job was asked to apply them.
    pub steps: Vec<crate::darwin::tunables::Step>,
    /// Plain-language observations about the resolved config.
    pub advice: Vec<String>,
    /// How to install the software that goes with this kernel.
    pub software: crate::software::Plan,
    pub diff_count: usize,
    pub config_path: Option<PathBuf>,
    pub tree: Option<PathBuf>,
    pub objects: u64,
    pub objects_expected: Option<u64>,
    pub phase: String,
}

impl JobState {
    fn push_log(&mut self, line: &str) {
        self.log.push(line.to_string());
        if self.log.len() > LOG_MEMORY_LINES {
            let overflow = self.log.len() - LOG_MEMORY_LINES;
            self.log.drain(..overflow);
            self.dropped += overflow;
        }
    }
    fn stage_mut(&mut self, id: &str) -> Option<&mut Stage> {
        self.stages.iter_mut().find(|s| s.id == id)
    }
}

pub struct Job {
    pub id: String,
    pub request: Request,
    pub state: Mutex<JobState>,
    pub cancel: Arc<AtomicBool>,
    /// Whether make runs with LLVM=1: requested, or forced by an LTO option.
    pub llvm: AtomicBool,
    pub child: Mutex<Option<Child>>,
    pub log_path: PathBuf,
    /// Monotonically bumped on every change, so clients can poll cheaply.
    pub revision: AtomicU64,
}

impl Job {
    pub(crate) fn log(&self, line: &str) {
        if let Ok(mut st) = self.state.lock() {
            st.push_log(line);
        }
        let _ = append_line(&self.log_path, line);
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn begin(&self, id: &str) {
        if let Ok(mut st) = self.state.lock() {
            let mut title = None;
            if let Some(s) = st.stage_mut(id) {
                s.state = StageState::Running;
                s.started = Some(now_secs());
                title = Some(s.title);
            }
            if let Some(title) = title {
                st.phase = title.to_lowercase();
            }
        }
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn finish(&self, id: &str, state: StageState, detail: impl Into<String>) {
        if let Ok(mut st) = self.state.lock() {
            if let Some(s) = st.stage_mut(id) {
                s.state = state;
                s.detail = detail.into();
                s.ended = Some(now_secs());
                if s.started.is_none() {
                    s.started = s.ended;
                }
            }
        }
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Ask the job to stop, killing the running `make` and everything it spawned.
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        let pid = self
            .child
            .lock()
            .ok()
            .and_then(|c| c.as_ref().map(|c| c.id()));
        if let Some(pid) = pid {
            // The child leads its own process group, so a negative pid reaches
            // every compiler it started. Ask nicely, then insist.
            kill_group(pid, "TERM");
            let id = self.id.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(3));
                kill_group(pid, "KILL");
                let _ = &id;
            });
        }
        if let Ok(mut child) = self.child.lock() {
            if let Some(c) = child.as_mut() {
                let _ = c.kill();
            }
        }
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    pub fn to_json(&self, log_from: Option<usize>) -> Json {
        let st = self.state.lock().expect("job state poisoned");
        // The two platforms write a requested line differently, so the
        // "wanted / actual" columns have to be rendered with the right one.
        let format_line: crate::catalog::LineFormat = match self.request.platform {
            Platform::Linux => kconfig::format_line,
            Platform::Darwin => crate::darwin::tunables::format_line,
        };
        let unavailable: &str = match self.request.platform {
            Platform::Linux => "unavailable: not in this kernel version, or a dependency is off",
            Platform::Darwin => "unavailable: this kernel or tree does not have it",
        };
        let mut pairs = vec![
            ("id", Json::s(self.id.clone())),
            ("platform", Json::s(self.request.platform.as_str())),
            ("status", Json::s(st.status.as_str())),
            ("phase", Json::s(st.phase.clone())),
            ("started", Json::n(st.started)),
            (
                "elapsed",
                Json::n(st.ended.unwrap_or_else(now_secs) - st.started),
            ),
            ("error", Json::opt_s(st.error.clone())),
            ("output", Json::s(self.request.output.as_str())),
            ("jobs", Json::u(self.request.jobs)),
            ("llvm", Json::b(self.llvm.load(Ordering::Relaxed))),
            ("objects", Json::n(st.objects as f64)),
            (
                "objects_expected",
                match st.objects_expected {
                    Some(n) => Json::n(n as f64),
                    None => Json::Null,
                },
            ),
            ("diff_count", Json::u(st.diff_count)),
            (
                "tree",
                Json::opt_s(st.tree.as_ref().map(|p| p.to_string_lossy().into_owned())),
            ),
            (
                "config_path",
                Json::opt_s(
                    st.config_path
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned()),
                ),
            ),
            ("log_path", Json::s(self.log_path.to_string_lossy())),
            (
                "stages",
                Json::arr(st.stages.iter().map(Stage::to_json).collect()),
            ),
            (
                "artifacts",
                Json::arr(
                    st.artifacts
                        .iter()
                        .map(|(p, size)| {
                            Json::obj(vec![
                                ("path", Json::s(p.clone())),
                                ("bytes", Json::n(*size as f64)),
                            ])
                        })
                        .collect(),
                ),
            ),
            ("next_steps", Json::strs(st.next_steps.clone())),
            (
                "unapplied",
                Json::arr(
                    st.unapplied
                        .iter()
                        .map(|u| {
                            Json::obj(vec![
                                ("symbol", Json::s(u.symbol.clone())),
                                ("wanted", Json::s(format_line(&u.symbol, &u.wanted))),
                                (
                                    "actual",
                                    Json::s(if u.present {
                                        format_line(&u.symbol, &u.actual)
                                    } else {
                                        unavailable.to_string()
                                    }),
                                ),
                            ])
                        })
                        .collect(),
                ),
            ),
            ("builtin_instead", Json::strs(st.builtin_instead.clone())),
            ("deferred", Json::strs(st.deferred.clone())),
            (
                "steps",
                Json::arr(
                    st.steps
                        .iter()
                        .map(crate::darwin::tunables::Step::to_json)
                        .collect(),
                ),
            ),
            ("advice", Json::strs(st.advice.clone())),
            ("software", st.software.to_json()),
            ("log_dropped", Json::u(st.dropped)),
            ("log_total", Json::u(st.dropped + st.log.len())),
        ];
        if let Some(from) = log_from {
            let start = from.saturating_sub(st.dropped).min(st.log.len());
            pairs.push(("log", Json::strs(st.log[start..].to_vec())));
        }
        Json::Obj(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }
}

/// Signal a whole process group. Shelling out to `kill` avoids a libc
/// dependency for the one syscall this program needs.
fn kill_group(pid: u32, signal: &str) {
    let _ = Command::new("kill")
        .arg(format!("-{signal}"))
        .arg("--")
        .arg(format!("-{pid}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{line}")
}

fn plan(req: &Request) -> Vec<Stage> {
    if req.platform == Platform::Darwin {
        return crate::darwin::build::plan(req);
    }
    let mut stages = vec![
        Stage::new("source", "Kernel source"),
        Stage::new("deps", "Build tools"),
        Stage::new("base", "Starting config"),
    ];
    stages.push(Stage::new("trim", "Trim to loaded modules"));
    stages.push(Stage::new("tweaks", "Apply your tweaks"));
    stages.push(Stage::new("resolve", "Resolve dependencies (olddefconfig)"));
    stages.push(Stage::new("verify", "Verify the result"));
    if !req.config_only {
        if req.clean {
            stages.push(Stage::new("clean", "Clean tree"));
        }
        stages.push(Stage::new("build", "Compile"));
        stages.push(Stage::new("collect", "Collect artifacts"));
        stages.push(Stage::new("install", "Install"));
    }
    stages
}

pub fn new_job(id: String, req: Request) -> Arc<Job> {
    let log_path = req.workdir.join("logs").join(format!("{id}.log"));
    let _ = fs::create_dir_all(log_path.parent().unwrap_or(&req.workdir));
    Arc::new(Job {
        log_path,
        state: Mutex::new(JobState {
            status: Status::Running,
            stages: plan(&req),
            log: Vec::new(),
            dropped: 0,
            started: now_secs(),
            ended: None,
            error: None,
            artifacts: Vec::new(),
            next_steps: Vec::new(),
            unapplied: Vec::new(),
            builtin_instead: Vec::new(),
            deferred: Vec::new(),
            steps: Vec::new(),
            advice: Vec::new(),
            software: crate::software::Plan::default(),
            diff_count: 0,
            config_path: None,
            tree: None,
            objects: 0,
            objects_expected: load_expected_objects(&req.workdir),
            phase: "starting".into(),
        }),
        cancel: Arc::new(AtomicBool::new(false)),
        llvm: AtomicBool::new(req.llvm),
        child: Mutex::new(None),
        revision: AtomicU64::new(0),
        id,
        request: req,
    })
}

/// Run a job to completion. Intended to be called on its own thread.
pub fn run(job: Arc<Job>) {
    let result = run_inner(&job);
    let mut st = job.state.lock().expect("job state poisoned");
    st.ended = Some(now_secs());
    match result {
        Ok(()) => {
            st.status = if job.cancel.load(Ordering::Relaxed) {
                Status::Cancelled
            } else {
                Status::Done
            };
            st.phase = "finished".into();
        }
        Err(e) => {
            if job.cancel.load(Ordering::Relaxed) {
                st.status = Status::Cancelled;
                st.phase = "cancelled".into();
            } else {
                st.status = Status::Failed;
                st.error = Some(e);
                st.phase = "failed".into();
            }
        }
    }
    // The stage that was still running is the one that failed; everything
    // after it never got its turn. Leaving either as "running" would spin the
    // UI forever.
    let failed = st.status == Status::Failed;
    let detail = st.error.clone().unwrap_or_default();
    let mut blamed = false;
    for s in st.stages.iter_mut() {
        match s.state {
            StageState::Running if failed && !blamed => {
                s.state = StageState::Failed;
                if s.detail.is_empty() {
                    s.detail = detail.clone();
                }
                s.ended = Some(now_secs());
                blamed = true;
            }
            StageState::Pending | StageState::Running => {
                if s.state == StageState::Running && s.detail.is_empty() {
                    s.detail = "cancelled".to_string();
                }
                s.state = StageState::Skipped;
                if s.ended.is_none() && s.started.is_some() {
                    s.ended = Some(now_secs());
                }
            }
            _ => {}
        }
    }
    drop(st);
    job.revision.fetch_add(1, Ordering::Relaxed);
}

fn run_inner(job: &Arc<Job>) -> Result<(), String> {
    if job.request.platform == Platform::Darwin {
        return crate::darwin::build::run(job);
    }
    run_linux(job)
}

/// The kbuild pipeline: fetch a tree, lay down a base config, merge the
/// fragment, let `olddefconfig` resolve it, verify, compile.
fn run_linux(job: &Arc<Job>) -> Result<(), String> {
    let req = job.request.clone();
    fs::create_dir_all(&req.workdir).map_err(|e| format!("cannot create workdir: {e}"))?;

    // ---------------------------------------------------------- 1. source
    job.begin("source");
    let tree = match &req.source {
        Source::Local(p) => {
            if !sources::is_kernel_tree(p) {
                job.finish("source", StageState::Failed, "not a kernel tree");
                return Err(format!("{} is not a Linux kernel source tree", p.display()));
            }
            p.clone()
        }
        Source::None => {
            job.finish("source", StageState::Failed, "no source");
            return Err("a Linux kernel build needs a source tree or a version to download".into());
        }
        Source::Download(version) => {
            if !sources::valid_version(version) {
                job.finish("source", StageState::Failed, "bad version");
                return Err(format!("{version:?} is not a valid kernel version"));
            }
            let url = sources::tarball_url(version);
            let tarball = {
                let j = job.clone();
                sources::download(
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
            sources::extract(&tarball, &req.workdir.join("sources"), &mut |l| j.log(l)).map_err(
                |e| {
                    job.finish("source", StageState::Failed, "extract failed");
                    e.to_string()
                },
            )?
        }
    };
    let version = sources::tree_version(&tree).unwrap_or_else(|| "unknown".into());
    {
        let mut st = job.state.lock().map_err(|_| "state poisoned")?;
        st.tree = Some(tree.clone());
    }
    job.log(&format!("Kernel {} at {}", version, tree.display()));
    job.finish("source", StageState::Done, format!("Linux {version}"));
    bail_if_cancelled(job)?;

    // ------------------------------------------------------------ 2. deps
    job.begin("deps");
    let report = crate::system::tool_report();
    let missing: Vec<&str> = report
        .iter()
        .filter(|t| t.spec.required && !t.found)
        .map(|t| t.spec.tool)
        .collect();
    if !missing.is_empty() && !req.config_only && !req.skip_tool_check {
        let pkgs = crate::system::missing_packages(&report);
        if let Some(cmd) = &pkgs.install_command {
            job.log(&format!("Install them with: {cmd}"));
        }
        job.finish("deps", StageState::Failed, missing.join(", "));
        return Err(format!("missing build tools: {}", missing.join(", ")));
    }
    if !req.config_only && !req.skip_tool_check {
        let need = crate::system::output_tools(req.output.as_str(), &report);
        if !need.missing.is_empty() {
            if let Some(cmd) = &need.install_command {
                job.log(&format!("Install them with: {cmd}"));
            }
            job.finish("deps", StageState::Failed, need.missing.join(", "));
            return Err(format!(
                "{} output needs tools that are not installed: {}",
                req.output.as_str(),
                need.missing.join(", ")
            ));
        }
    }
    let resolved = crate::software::resolve(&req.selections, &req.software, &req.extra);
    if resolved.needs_clang() && !req.llvm {
        job.log("Link-time optimisation is clang-only, so this build uses LLVM=1.");
        job.llvm.store(true, Ordering::Relaxed);
    }
    if job.llvm.load(Ordering::Relaxed) && crate::system::which("clang").is_none() {
        job.finish("deps", StageState::Failed, "clang not installed");
        return Err("this build needs clang (LLVM=1), but clang is not installed".into());
    }
    for note in resolved.missing_tool_notes(|tool| crate::system::which(tool).is_some()) {
        job.log(&format!("warning: {}", note.text));
    }
    job.finish(
        "deps",
        StageState::Done,
        if missing.is_empty() {
            "all present".to_string()
        } else {
            format!("missing {} (continuing anyway)", missing.join(", "))
        },
    );

    // ------------------------------------------------------------ 3. base
    job.begin("base");
    let dot_config = tree.join(".config");
    let base_desc = match &req.base {
        Base::Running => {
            let path = crate::system::running_config_path()
                .ok_or("cannot find the running kernel's config on this machine")?;
            let cfg =
                Config::load(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
            if cfg.is_empty() {
                return Err(format!("{} contained no config symbols", path.display()));
            }
            cfg.save(&dot_config).map_err(|e| e.to_string())?;
            format!("{} ({} symbols)", path.display(), cfg.len())
        }
        Base::File(p) => {
            let cfg = Config::load(p).map_err(|e| format!("reading {}: {e}", p.display()))?;
            cfg.save(&dot_config).map_err(|e| e.to_string())?;
            format!("{} ({} symbols)", p.display(), cfg.len())
        }
        Base::Text(text) => {
            let cfg = Config::parse(text);
            if cfg.is_empty() {
                return Err("the pasted config contained no CONFIG_ symbols".into());
            }
            cfg.save(&dot_config).map_err(|e| e.to_string())?;
            format!("pasted config ({} symbols)", cfg.len())
        }
        Base::Tree => {
            if !dot_config.is_file() {
                return Err(format!(
                    "{} has no .config to start from - pick another starting point",
                    tree.display()
                ));
            }
            format!("existing {}", dot_config.display())
        }
        Base::Defconfig => {
            make(job, &tree, &["defconfig"], 1)?;
            "make defconfig".to_string()
        }
    };
    let base_config = Config::load(&dot_config).map_err(|e| e.to_string())?;
    job.log(&format!("Starting config: {base_desc}"));
    job.finish("base", StageState::Done, base_desc);
    bail_if_cancelled(job)?;

    // ------------------------------------------------------------ 4. trim
    if resolved.localmodconfig {
        job.begin("trim");
        // localmodconfig runs an interactive oldconfig for any symbol the base
        // does not mention. Bring the config up to date for this tree first so
        // there is nothing left to ask, and answer "default" to anything that
        // slips through.
        make(job, &tree, &["olddefconfig"], 1)?;
        job.log("Scanning loaded modules (make localmodconfig)...");
        make_answering_defaults(job, &tree, &["localmodconfig"], 1)?;
        let after = Config::load(&dot_config).map_err(|e| e.to_string())?;
        job.finish(
            "trim",
            StageState::Done,
            format!("{} modules kept", after.module_count()),
        );
    } else {
        job.finish("trim", StageState::Skipped, "not requested");
    }
    bail_if_cancelled(job)?;

    // ---------------------------------------------------------- 5. tweaks
    job.begin("tweaks");
    let mut cfg = Config::load(&dot_config).map_err(|e| e.to_string())?;
    let changed = cfg.merge(&resolved.fragment);
    cfg.save(&dot_config).map_err(|e| e.to_string())?;
    let fragment_path = req
        .workdir
        .join("configs")
        .join(format!("{}.fragment", job.id));
    let _ = fs::create_dir_all(fragment_path.parent().unwrap());
    let _ = fs::write(&fragment_path, catalog::fragment_text(&resolved.fragment));
    for c in &resolved.conflicts {
        job.log(&format!(
            "note: {} set {}={} after {} set it to {}",
            c.winning_tweak, c.symbol, c.winning_value, c.previous_tweak, c.previous_value
        ));
    }
    job.finish(
        "tweaks",
        StageState::Done,
        format!(
            "{} symbols requested, {} differed from the base",
            resolved.fragment.len(),
            changed.len()
        ),
    );
    bail_if_cancelled(job)?;

    // --------------------------------------------------------- 6. resolve
    job.begin("resolve");
    make(job, &tree, &["olddefconfig"], 1)?;
    let final_config = Config::load(&dot_config).map_err(|e| e.to_string())?;
    let changes = kconfig::diff(&base_config, &final_config);
    let saved = req
        .workdir
        .join("configs")
        .join(format!("{}.config", job.id));
    let _ = final_config.save(&saved);
    {
        let mut st = job.state.lock().map_err(|_| "state poisoned")?;
        st.diff_count = changes.len();
        st.config_path = Some(saved.clone());
    }
    job.finish(
        "resolve",
        StageState::Done,
        format!(
            "{} symbols changed vs the base config, {} enabled in total",
            changes.len(),
            final_config.enabled_count()
        ),
    );

    // ---------------------------------------------------------- 7. verify
    job.begin("verify");
    let verification = kconfig::check(&resolved.fragment, &final_config, catalog::ALIASES);
    let unapplied = verification.unapplied.clone();
    for u in &unapplied {
        job.log(&format!(
            "warning: wanted {}, got {}",
            kconfig::format_line(&u.symbol, &u.wanted),
            if u.present {
                kconfig::format_line(&u.symbol, &u.actual)
            } else {
                format!(
                    "{} unavailable (not in this kernel version, or a dependency is off)",
                    u.symbol
                )
            }
        ));
    }
    let advice = advise(&final_config, &verification);
    for line in &advice {
        job.log(&format!("note: {line}"));
    }
    // Work out how the accompanying software gets installed. Nothing is
    // installed here: the plan is shown to the user to run themselves.
    let family = crate::system::package_family();
    let plan = crate::software::plan(&req.software, &req.packages, family, &|p| {
        crate::software::available(family, p)
    });
    for note in &plan.notes {
        job.log(&format!("note: {note}"));
    }
    {
        let mut st = job.state.lock().map_err(|_| "state poisoned")?;
        st.unapplied = unapplied.clone();
        st.builtin_instead = verification.builtin_instead.clone();
        st.advice = advice;
        st.software = plan;
    }
    job.finish(
        "verify",
        StageState::Done,
        if unapplied.is_empty() {
            "every requested option took effect".to_string()
        } else {
            format!(
                "{} of {} requested options did not stick",
                unapplied.len(),
                resolved.fragment.len()
            )
        },
    );
    if req.config_only {
        let mut st = job.state.lock().map_err(|_| "state poisoned")?;
        st.next_steps = vec![format!("Config written to {}", saved.display())];
        return Ok(());
    }
    bail_if_cancelled(job)?;

    // ----------------------------------------------------------- 8. clean
    if req.clean {
        job.begin("clean");
        make(job, &tree, &["clean"], 1)?;
        job.finish("clean", StageState::Done, "tree cleaned");
    }
    bail_if_cancelled(job)?;

    // ----------------------------------------------------------- 9. build
    job.begin("build");
    {
        let mut st = job.state.lock().map_err(|_| "state poisoned")?;
        st.phase = "compiling".into();
    }
    let target = req.output.make_target();
    // A little slack for filesystems with coarse timestamps.
    let build_started = SystemTime::now() - Duration::from_secs(2);
    job.log(&format!(
        "Building with {} parallel jobs (target: {target})",
        req.jobs
    ));
    make(job, &tree, &[target], req.jobs)?;
    let objects = job.state.lock().map(|s| s.objects).unwrap_or(0);
    save_expected_objects(&req.workdir, objects);
    job.finish(
        "build",
        StageState::Done,
        format!("{objects} objects compiled"),
    );
    bail_if_cancelled(job)?;

    // --------------------------------------------------------- 10. collect
    job.begin("collect");
    let artifacts = collect_artifacts(
        &tree,
        req.output,
        &crate::system::kernel_arch(),
        build_started,
    );
    let total: u64 = artifacts.iter().map(|(_, s)| s).sum();
    {
        let mut st = job.state.lock().map_err(|_| "state poisoned")?;
        st.artifacts = artifacts.clone();
    }
    job.finish(
        "collect",
        StageState::Done,
        format!(
            "{} files, {:.1} MiB",
            artifacts.len(),
            total as f64 / 1048576.0
        ),
    );

    // --------------------------------------------------------- 11. install
    let release = kernel_release(job, &tree);
    let has_modules = final_config.enabled("CONFIG_MODULES");
    let steps = install_steps(&Built {
        tree: &tree,
        output: req.output,
        artifacts: &artifacts,
        release: &release,
        modules: has_modules,
        family: crate::system::package_family(),
    });
    if !release.is_empty() {
        job.log(&format!("Built kernel release {release}"));
    }
    if req.install {
        if crate::system::is_root() {
            job.begin("install");
            {
                let mut st = job.state.lock().map_err(|_| "state poisoned")?;
                st.phase = "installing".into();
            }
            if req.output == Output::Image {
                // kbuild refuses modules_install on a config without modules.
                if has_modules {
                    make(job, &tree, &["modules_install"], req.jobs)?;
                }
                make(job, &tree, &["install"], 1)?;
                job.finish("install", StageState::Done, "installed to /boot");
            } else {
                // Packages are deliberately not force-installed: handing them
                // to dpkg/rpm is the user's call, and their package manager
                // should own the files.
                job.finish(
                    "install",
                    StageState::Skipped,
                    "install the package yourself with the command below",
                );
            }
        } else {
            job.log("Not running as root, so nothing was installed.");
            job.finish(
                "install",
                StageState::Skipped,
                "needs root - run the commands below yourself",
            );
        }
    } else {
        job.finish("install", StageState::Skipped, "not requested");
    }

    {
        let mut st = job.state.lock().map_err(|_| "state poisoned")?;
        st.next_steps = steps;
    }
    Ok(())
}

/// Explain the resolved config in plain language where the raw lists would
/// leave someone guessing at the cause.
fn advise(config: &Config, v: &kconfig::Verification) -> Vec<String> {
    let mut out = Vec::new();
    let modules_off = !config.enabled("CONFIG_MODULES");
    if !v.builtin_instead.is_empty() {
        out.push(if modules_off {
            format!(
                "This config has loadable modules switched off (CONFIG_MODULES), so {} option(s) \
                 you asked for as modules are built into the kernel image instead.",
                v.builtin_instead.len()
            )
        } else {
            format!(
                "{} option(s) you asked for as modules are built in instead, because something \
                 built in depends on them.",
                v.builtin_instead.len()
            )
        });
    }
    if modules_off && !v.unapplied.is_empty() {
        out.push(
            "Loadable modules are off, and some options (kprobes, the BPF JIT, module signing \
             and compression) depend on module support. Turn on 'Loadable module support' under \
             Build size & speed if you want them."
                .to_string(),
        );
    }
    out
}

pub(crate) fn bail_if_cancelled(job: &Arc<Job>) -> Result<(), String> {
    if job.cancelled() {
        Err("cancelled".into())
    } else {
        Ok(())
    }
}

/// Runs a command as the leader of its own process group, with a watchdog
/// that tears the whole group down if this process goes away.
///
/// The group is what makes cancelling a parallel build atomic: one signal to
/// the group reaches make and every compiler it spawned. But a separate group
/// also means a terminal Ctrl+C never reaches the build, so without the
/// watchdog, interrupting kertweaker would leave `make -j` running unseen.
///
/// The watchdog holds the read end of a pipe whose write end only we hold. When
/// we exit for any reason - Ctrl+C, a crash, SIGKILL - the pipe closes, the
/// watchdog wakes and signals its own group. No signal handling on our side,
/// so no libc dependency.
const GUARD_SCRIPT: &str = r#"
exec 3<&0
( trap '' TERM; exec >/dev/null 2>&1; cat <&3; kill -TERM 0; sleep 2; kill -KILL 0 ) &
if [ -n "$KT_FEED_NEWLINES" ]; then
  yes '' | "$@" 3<&-
else
  "$@" </dev/null 3<&-
fi
"#;

/// A guarded child. Dropping `lifeline` tells the watchdog to kill the group.
pub struct Guarded {
    pub child: Child,
    pub lifeline: Option<std::process::ChildStdin>,
}

/// Spawn `program args...` under [`GUARD_SCRIPT`]. Arguments are passed as
/// positional parameters, never interpolated into the script.
pub fn spawn_guarded(
    program: &str,
    args: &[String],
    dir: &Path,
    feed_newlines: bool,
) -> std::io::Result<Guarded> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(GUARD_SCRIPT)
        .arg("kertweaker-build")
        .arg(program)
        .args(args)
        .process_group(0)
        .current_dir(dir)
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if feed_newlines {
        cmd.env("KT_FEED_NEWLINES", "1");
    }
    let mut child = cmd.spawn()?;
    let lifeline = child.stdin.take();
    Ok(Guarded { child, lifeline })
}

/// Run `make` in the tree, streaming every line into the job log.
fn make(job: &Arc<Job>, tree: &Path, args: &[&str], jobs: usize) -> Result<(), String> {
    run_make(job, tree, args, jobs, false)
}

/// As [`make`], answering "default" to any question kbuild asks on stdin.
fn make_answering_defaults(
    job: &Arc<Job>,
    tree: &Path,
    args: &[&str],
    jobs: usize,
) -> Result<(), String> {
    run_make(job, tree, args, jobs, true)
}

fn run_make(
    job: &Arc<Job>,
    tree: &Path,
    args: &[&str],
    jobs: usize,
    feed_newlines: bool,
) -> Result<(), String> {
    let req = &job.request;
    let llvm = job.llvm.load(Ordering::Relaxed);
    let mut argv: Vec<String> = vec![format!("-j{}", jobs.max(1))];
    argv.extend(args.iter().map(|a| a.to_string()));
    if llvm {
        argv.push("LLVM=1".to_string());
    }
    let make = req.make.clone();
    job.log(&format!("$ {} {}", make, argv.join(" ")));
    run_streamed(
        job,
        &make,
        &argv,
        tree,
        &format!("make {}", args.join(" ")),
        feed_newlines,
    )
}

/// Run a command under the watchdog, streaming every line into the job log.
///
/// Shared by both engines, because the hard parts are the same whatever is
/// being compiled: a build that outlives kertweaker is a build nobody can
/// stop, so the whole process group is torn down together, and a slow reader
/// must never be able to stall the compiler.
pub(crate) fn run_streamed(
    job: &Arc<Job>,
    program: &str,
    args: &[String],
    cwd: &Path,
    label: &str,
    feed_newlines: bool,
) -> Result<(), String> {
    let Guarded {
        mut child,
        lifeline,
    } = spawn_guarded(program, args, cwd, feed_newlines)
        .map_err(|e| format!("cannot run {program}: {e}"))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    *job.child.lock().map_err(|_| "child lock poisoned")? = Some(child);

    let err_thread = stderr.map(|s| {
        let j = job.clone();
        thread::spawn(move || {
            for line in BufReader::new(s).lines().map_while(Result::ok) {
                j.log(&line);
            }
        })
    });

    if let Some(out) = stdout {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            note_progress(job, &line);
            job.log(&line);
        }
    }
    if let Some(t) = err_thread {
        let _ = t.join();
    }

    let status = {
        let mut slot = job.child.lock().map_err(|_| "child lock poisoned")?;
        match slot.as_mut() {
            Some(c) => c.wait().map_err(|e| e.to_string())?,
            None => return Err("build process vanished".into()),
        }
    };
    *job.child.lock().map_err(|_| "child lock poisoned")? = None;
    // Only now release the watchdog: the build is over, so it has nothing to kill.
    drop(lifeline);

    if job.cancelled() {
        return Err("cancelled".into());
    }
    if !status.success() {
        return Err(format!(
            "{label} failed ({}). See the log for the first error.",
            status
                .code()
                .map(|c| format!("exit {c}"))
                .unwrap_or_else(|| "killed".into())
        ));
    }
    Ok(())
}

/// What a line of kbuild output says about progress: whether it is a compiled
/// object, and which phase the build is in.
///
/// kbuild prints `LD` for every directory's partial link, so "linking" only
/// means something when the target is the kernel image itself.
pub fn classify(line: &str) -> (bool, Option<&'static str>) {
    let mut words = line.split_whitespace();
    let verb = words.next().unwrap_or("");
    let target = words.next().unwrap_or("");
    let target = if target == "[M]" {
        words.next().unwrap_or("")
    } else {
        target
    };
    match verb {
        "CC" | "AS" | "CC_FPIC" | "CC_NOSTDINC" | "RUSTC" => (true, Some("compiling")),
        "LD" if target.starts_with("vmlinux") || target.starts_with(".tmp_vmlinux") => {
            (false, Some("linking the kernel image"))
        }
        "KSYMS" | "NM" | "SORTTAB" | "SYSMAP" => (false, Some("linking the kernel image")),
        "MODPOST" => (false, Some("checking modules")),
        "BTF" | "BTFIDS" => (false, Some("generating BTF")),
        "ZSTD22" | "ZSTD" | "GZIP" | "XZ_KERN" | "LZ4" | "BZIP2" | "LZMA" | "LZO"
            if target.contains("/boot/") =>
        {
            (false, Some("compressing the image"))
        }
        "SIGN" => (false, Some("signing modules")),
        "INSTALL" => (false, Some("installing")),
        "DPKG-DEB" | "RPM" | "TAR" => (false, Some("packaging")),
        _ => (false, None),
    }
}

/// Count compiled objects and track the current phase, for the progress bar.
fn note_progress(job: &Arc<Job>, line: &str) {
    let (counts, phase) = classify(line);
    if !counts && phase.is_none() {
        return;
    }
    if let Ok(mut st) = job.state.lock() {
        if counts {
            st.objects += 1;
        }
        if let Some(p) = phase {
            if st.phase != p {
                st.phase = p.to_string();
            }
        }
    }
}

/// Find what the build produced.
///
/// Package targets write into the tree's parent directory, which usually still
/// holds packages from earlier builds. Only files written since `since` count,
/// or the install command would name stale packages alongside the new one.
pub fn collect_artifacts(
    tree: &Path,
    output: Output,
    arch: &str,
    since: SystemTime,
) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let mut add = |p: PathBuf, must_be_fresh: bool| {
        if let Ok(meta) = fs::metadata(&p) {
            let fresh = meta.modified().map(|m| m >= since).unwrap_or(true);
            if meta.is_file() && (fresh || !must_be_fresh) {
                out.push((p.to_string_lossy().into_owned(), meta.len()));
            }
        }
    };
    match output {
        Output::Image => {
            for rel in [
                format!("arch/{arch}/boot/bzImage"),
                format!("arch/{arch}/boot/Image"),
                format!("arch/{arch}/boot/Image.gz"),
                format!("arch/{arch}/boot/zImage"),
                "vmlinux".to_string(),
                "System.map".to_string(),
                ".config".to_string(),
            ] {
                add(tree.join(rel), false);
            }
        }
        Output::Deb | Output::Rpm | Output::Tar => {
            // Package targets drop their output in the parent directory.
            let wanted: &[&str] = match output {
                Output::Deb => &[".deb"],
                Output::Rpm => &[".rpm"],
                _ => &[".tar", ".tar.xz", ".tar.gz"],
            };
            if let Some(parent) = tree.parent() {
                if let Ok(entries) = fs::read_dir(parent) {
                    let mut paths: Vec<PathBuf> = entries
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            let name = p.file_name().unwrap_or_default().to_string_lossy();
                            wanted.iter().any(|ext| name.ends_with(ext))
                        })
                        .collect();
                    paths.sort();
                    for p in paths {
                        add(p, true);
                    }
                }
            }
            if output == Output::Rpm {
                for sub in ["rpmbuild/RPMS/x86_64", "rpmbuild/RPMS/noarch"] {
                    if let Some(home) = std::env::var_os("HOME") {
                        let dir = PathBuf::from(&home).join(sub);
                        if let Ok(entries) = fs::read_dir(&dir) {
                            let mut paths: Vec<PathBuf> =
                                entries.flatten().map(|e| e.path()).collect();
                            paths.sort();
                            for p in paths {
                                add(p, true);
                            }
                        }
                    }
                }
            }
            add(tree.join(".config"), false);
        }
    }
    out
}

/// What the build produced, as far as installing it is concerned.
pub struct Built<'a> {
    pub tree: &'a Path,
    pub output: Output,
    pub artifacts: &'a [(String, u64)],
    /// `make kernelrelease`, e.g. `6.12.1-kertweaker`.
    pub release: &'a str,
    /// Whether the config has loadable-module support.
    pub modules: bool,
    /// `deb`, `rpm`, `arch` or `unknown`.
    pub family: &'a str,
}

/// The commands to install what was just built, in order. Lines starting with
/// `sudo` are commands; anything else is a sentence of explanation.
pub fn install_steps(b: &Built) -> Vec<String> {
    let dir = b.tree.display();
    let ver = if b.release.is_empty() {
        "<version>"
    } else {
        b.release
    };
    match b.output {
        Output::Image => {
            let mut steps = Vec::new();
            if b.modules {
                steps.push(format!("sudo make -C {dir} modules_install"));
            }
            steps.push(format!("sudo make -C {dir} install"));
            match b.family {
                "deb" => {
                    steps.push(
                        "On Debian and Ubuntu that also builds the initramfs and updates GRUB. \
                         If the new kernel is missing from the boot menu, run these too:"
                            .to_string(),
                    );
                    steps.push(format!("sudo update-initramfs -c -k {ver}"));
                    steps.push("sudo update-grub".to_string());
                }
                "rpm" => {
                    steps.push(
                        "On Fedora and RHEL that also builds the initramfs and adds a boot entry. \
                         If the new kernel is missing from the boot menu, run these too:"
                            .to_string(),
                    );
                    steps.push(format!("sudo dracut --force --kver {ver}"));
                    steps.push("sudo grub2-mkconfig -o /boot/grub2/grub.cfg".to_string());
                }
                "arch" => {
                    steps.push("Then build an initramfs and refresh the boot menu:".to_string());
                    steps.push(format!(
                        "sudo mkinitcpio -k {ver} -g /boot/initramfs-{ver}.img"
                    ));
                    steps.push("sudo grub-mkconfig -o /boot/grub/grub.cfg".to_string());
                }
                _ => steps.push(
                    "Then build an initramfs for this kernel and refresh your bootloader's menu, \
                     the way your distribution does it."
                        .to_string(),
                ),
            }
            steps
        }
        Output::Deb => {
            let debs: Vec<String> = b
                .artifacts
                .iter()
                .map(|(p, _)| p.clone())
                .filter(|p| p.ends_with(".deb") && !p.contains("-dbg") && !p.contains("libc-dev"))
                .collect();
            if debs.is_empty() {
                vec!["sudo dpkg -i ../linux-image-*.deb ../linux-headers-*.deb".to_string()]
            } else {
                vec![format!("sudo dpkg -i {}", debs.join(" "))]
            }
        }
        Output::Rpm => {
            let rpms: Vec<String> = b
                .artifacts
                .iter()
                .map(|(p, _)| p.clone())
                .filter(|p| p.ends_with(".rpm") && !p.ends_with(".src.rpm"))
                .collect();
            if rpms.is_empty() {
                vec!["sudo rpm -ivh <the kernel .rpm files this build produced>".to_string()]
            } else {
                vec![format!("sudo rpm -ivh {}", rpms.join(" "))]
            }
        }
        Output::Tar => vec![
            "sudo tar -xf <the tarball above> -C /".to_string(),
            format!("sudo depmod -a {ver}"),
        ],
    }
}

/// Ask kbuild what this kernel will call itself.
fn kernel_release(job: &Arc<Job>, tree: &Path) -> String {
    let mut cmd = Command::new(&job.request.make);
    cmd.current_dir(tree).args(["-s", "kernelrelease"]);
    if job.llvm.load(Ordering::Relaxed) {
        cmd.arg("LLVM=1");
    }
    cmd.output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        // kbuild can print warnings before the version; the last line is it.
        .and_then(|s| s.lines().last().map(str::to_string))
        .filter(|s| !s.is_empty() && !s.contains(char::is_whitespace))
        .unwrap_or_default()
}

/// Remember how many objects the last successful build compiled, so the next
/// build can show a real percentage instead of a spinner.
fn stats_path(workdir: &Path) -> PathBuf {
    workdir.join("build-stats.json")
}

fn load_expected_objects(workdir: &Path) -> Option<u64> {
    let text = fs::read_to_string(stats_path(workdir)).ok()?;
    crate::json::parse(&text)
        .ok()?
        .get("objects")?
        .as_f64()
        .map(|n| n as u64)
}

fn save_expected_objects(workdir: &Path, objects: u64) {
    if objects < 100 {
        return; // a stub or a no-op rebuild; not a useful estimate
    }
    let j = Json::obj(vec![
        ("objects", Json::n(objects as f64)),
        ("saved_at", Json::n(now_secs())),
    ]);
    let _ = fs::write(stats_path(workdir), j.to_string());
}

// -------------------------------------------------------------------- registry

/// All jobs this process has run, newest last.
#[derive(Default)]
pub struct Registry {
    jobs: Mutex<Vec<Arc<Job>>>,
    counter: AtomicU64,
}

impl Registry {
    pub fn new() -> Registry {
        Registry::default()
    }

    pub fn next_id(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        format!("build-{:03}-{}", n, (now_secs() as u64) % 100000)
    }

    pub fn start(&self, req: Request) -> Arc<Job> {
        let job = new_job(self.next_id(), req);
        self.jobs
            .lock()
            .expect("registry poisoned")
            .push(job.clone());
        let runner = job.clone();
        thread::spawn(move || run(runner));
        job
    }

    pub fn get(&self, id: &str) -> Option<Arc<Job>> {
        self.jobs.lock().ok()?.iter().find(|j| j.id == id).cloned()
    }

    pub fn all(&self) -> Vec<Arc<Job>> {
        self.jobs.lock().map(|j| j.clone()).unwrap_or_default()
    }

    /// True while any job is still running.
    pub fn busy(&self) -> bool {
        self.all().iter().any(|j| {
            j.state
                .lock()
                .map(|s| !s.status.finished())
                .unwrap_or(false)
        })
    }
}

/// Block until the job finishes (used by the CLI and by tests).
pub fn wait(job: &Arc<Job>, timeout: Duration) -> Status {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Ok(st) = job.state.lock() {
            if st.status.finished() {
                return st.status;
            }
        }
        if std::time::Instant::now() > deadline {
            job.request_cancel();
            return Status::Cancelled;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::{classify, install_steps, Built, Output};
    use std::path::Path;

    fn built<'a>(
        output: Output,
        artifacts: &'a [(String, u64)],
        modules: bool,
        family: &'a str,
    ) -> Built<'a> {
        Built {
            tree: Path::new("/src/linux"),
            output,
            artifacts,
            release: "6.12.1-mine",
            modules,
            family,
        }
    }

    #[test]
    fn image_install_steps_name_the_real_version() {
        let steps = install_steps(&built(Output::Image, &[], true, "deb"));
        assert_eq!(steps[0], "sudo make -C /src/linux modules_install");
        assert_eq!(steps[1], "sudo make -C /src/linux install");
        assert!(steps.contains(&"sudo update-initramfs -c -k 6.12.1-mine".to_string()));
        assert!(!steps.iter().any(|s| s.contains("<version>")));

        let fedora = install_steps(&built(Output::Image, &[], true, "rpm"));
        assert!(fedora.contains(&"sudo dracut --force --kver 6.12.1-mine".to_string()));
        let arch = install_steps(&built(Output::Image, &[], true, "arch"));
        assert!(arch
            .iter()
            .any(|s| s.starts_with("sudo mkinitcpio -k 6.12.1-mine")));
    }

    #[test]
    fn a_monolithic_kernel_has_no_modules_to_install() {
        let steps = install_steps(&built(Output::Image, &[], false, "deb"));
        assert!(
            !steps.iter().any(|s| s.contains("modules_install")),
            "{steps:?}"
        );
        assert_eq!(steps[0], "sudo make -C /src/linux install");
    }

    #[test]
    fn stale_packages_from_earlier_builds_are_ignored() {
        use std::time::{Duration, SystemTime};
        let root = std::env::temp_dir().join(format!("kt-art-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let tree = root.join("linux");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join(".config"), "CONFIG_A=y\n").unwrap();
        std::fs::write(root.join("linux-image-old_amd64.deb"), "old").unwrap();

        // Everything above predates this "build".
        std::thread::sleep(Duration::from_millis(30));
        let since = SystemTime::now();
        std::thread::sleep(Duration::from_millis(30));
        std::fs::write(root.join("linux-image-new_amd64.deb"), "new").unwrap();

        let found = super::collect_artifacts(&tree, Output::Deb, "x86_64", since);
        let names: Vec<&str> = found.iter().map(|(p, _)| p.as_str()).collect();
        assert!(
            names
                .iter()
                .any(|p| p.ends_with("linux-image-new_amd64.deb")),
            "{names:?}"
        );
        assert!(!names.iter().any(|p| p.contains("-old_")), "{names:?}");
        // The config is always reported, however old.
        assert!(names.iter().any(|p| p.ends_with(".config")), "{names:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn package_steps_list_the_files_that_were_built() {
        let debs = vec![
            ("/out/linux-image-6.12.1-mine_amd64.deb".to_string(), 1),
            ("/out/linux-image-6.12.1-mine-dbg_amd64.deb".to_string(), 1),
            ("/out/linux-headers-6.12.1-mine_amd64.deb".to_string(), 1),
            ("/out/linux-libc-dev_6.12.1_amd64.deb".to_string(), 1),
            ("/src/linux/.config".to_string(), 1),
        ];
        let steps = install_steps(&built(Output::Deb, &debs, true, "deb"));
        assert_eq!(
            steps,
            vec!["sudo dpkg -i /out/linux-image-6.12.1-mine_amd64.deb /out/linux-headers-6.12.1-mine_amd64.deb"],
            "debug symbols and libc-dev are not part of installing a kernel"
        );
    }

    #[test]
    fn real_kbuild_lines_are_classified() {
        // Compiled objects count, including modules.
        assert_eq!(
            classify("  CC      kernel/sched/core.o"),
            (true, Some("compiling"))
        );
        assert_eq!(
            classify("  CC [M]  fs/btrfs/inode.o"),
            (true, Some("compiling"))
        );
        assert_eq!(
            classify("  AS      arch/x86/entry/entry_64.o"),
            (true, Some("compiling"))
        );

        // A per-directory partial link is not "linking the kernel".
        assert_eq!(
            classify("  LD      drivers/gpu/drm/built-in.a"),
            (false, None)
        );
        assert_eq!(classify("  LD [M]  fs/xfs/xfs.o"), (false, None));
        assert_eq!(classify("  AR      kernel/built-in.a"), (false, None));

        // The real final link, and what follows it.
        assert_eq!(
            classify("  LD      vmlinux.o"),
            (false, Some("linking the kernel image"))
        );
        assert_eq!(
            classify("  LD      .tmp_vmlinux.kallsyms1"),
            (false, Some("linking the kernel image"))
        );
        assert_eq!(
            classify("  MODPOST Module.symvers"),
            (false, Some("checking modules"))
        );
        assert_eq!(
            classify("  ZSTD22  arch/x86/boot/compressed/vmlinux.bin.zst"),
            (false, Some("compressing the image"))
        );
        assert_eq!(
            classify("  BTF     .btf.vmlinux.bin.o"),
            (false, Some("generating BTF"))
        );

        // Anything else is just log output.
        assert_eq!(classify("make[2]: Entering directory '/x'"), (false, None));
        assert_eq!(classify(""), (false, None));
        assert_eq!(classify("  HOSTCC  scripts/basic/fixdep"), (false, None));
    }
}
