//! The catalog of Darwin tweaks, and the profiles made from them.
//!
//! Three kinds of knob live side by side here, and the difference matters more
//! than it does on Linux, so every option says which it is through its key
//! prefix (see [`super::tunables`]):
//!
//! - `sysctl:` changes the kernel that is running, now. Reversible, verifiable,
//!   and gone at the next boot unless it is written to `/etc/sysctl.conf`.
//! - `bootarg:` changes the `boot-args` string in NVRAM, which the kernel reads
//!   at boot. Nothing happens until you reboot, and on a Mac with System
//!   Integrity Protection on, most of these cannot be set at all.
//! - `xnu:` changes a compile-time option in an XNU source tree. It means
//!   nothing unless you build that tree and boot the result.
//!
//! The values are the ones Apple's own defaults, `sysctl` documentation and
//! XNU's `config/MASTER` use. Where a knob is known to be refused on some
//! releases (`kern.maxproc` is capped, `kern.sysv.shmmax` has a ceiling), the
//! option says so rather than letting verification be the first hint.

use crate::catalog::{opt, Group, Profile, Risk, Tweak, OFF, Y};
use std::sync::OnceLock;

/// `OFF` means "not managed" on Darwin, which for a sysctl means "leave it".
/// Re-exported under a clearer name because that reads wrong at a glance.
pub const UNMANAGED: Option<&str> = OFF;

pub const GROUPS: &[Group] = &[
    Group { id: "latency", title: "Latency & scheduling",
        blurb: "How eagerly the kernel wakes up and how hard it batches work. Audio and games want less batching; battery life wants more." },
    Group { id: "limits", title: "Limits",
        blurb: "File descriptors, processes and System V IPC. The usual reason a Mac says 'too many open files'." },
    Group { id: "memory", title: "Memory & compression",
        blurb: "The compressor and swap, and capping what the kernel sees. These are boot-args, so they need a reboot." },
    Group { id: "network", title: "Networking",
        blurb: "Socket buffers, listen backlog, ack delay and forwarding. All runtime sysctls." },
    Group { id: "storage", title: "Storage & I/O",
        blurb: "Background I/O throttling and core dumps." },
    Group { id: "security", title: "Security",
        blurb: "Code-signing enforcement and kernel ASLR. Everything here makes the machine less safe, needs SIP off, and is a boot-arg." },
    Group { id: "debug", title: "Debugging & panics",
        blurb: "Verbose boot, panic detail, symbol retention and two-machine kernel debugging." },
    Group { id: "build", title: "XNU build options",
        blurb: "Compile-time options in config/MASTER, and which kernel configuration to build. These only matter if you build XNU." },
];

/// `xnu:` options that XNU renamed between releases. Verification treats the
/// group as satisfied when any spelling took, so building an older tree does
/// not produce a warning for an option that simply did not exist yet.
pub const ALIASES: &[&[&str]] = &[
    // MONOTONIC became the more general CPU counters config, so a tree from
    // either era has one spelling and not the other.
    &["xnu:MONOTONIC", "xnu:CONFIG_CPU_COUNTERS"],
];

/// The tweak whose selection chooses the XNU kernel configuration. It sets no
/// symbols: like `localmodconfig` on Linux it is an instruction to the build,
/// not a line in a config file.
pub const KERNEL_CONFIG_TWEAK: &str = "xnu_config";

static CATALOG: OnceLock<Vec<Tweak>> = OnceLock::new();

pub fn tweaks() -> &'static [Tweak] {
    CATALOG.get_or_init(build_catalog)
}

pub fn tweak(id: &str) -> Option<&'static Tweak> {
    tweaks().iter().find(|t| t.id == id)
}

fn build_catalog() -> Vec<Tweak> {
    vec![
        // ----------------------------------------------------------- latency
        Tweak::new("timer_coalescing", "latency", "Timer coalescing",
            "Darwin nudges timers that are due at about the same time into one wakeup. It saves a lot of power and costs timing precision.")
            .toggle()
            .keep_text("Leave coalescing as Apple set it.")
            .opt(opt("off", "Off - precise timers",
                "Every timer fires when it asked to. Noticeably better for audio and anything sampling at a fixed rate, and noticeably worse for battery.",
                &[("sysctl:kern.timer.coalescing_enabled", Some("0"))])
                .risk(Risk::Caution)
                .note("Costs battery life on a laptop. Harmless to try: it is a runtime sysctl and reverts on reboot."))
            .opt(opt("on", "On - Apple's default",
                "Batch timers that are due together.",
                &[("sysctl:kern.timer.coalescing_enabled", Some("1"))])),

        Tweak::new("serverperfmode", "latency", "Server performance mode",
            "A single boot-arg that tells the kernel this machine is a server: it raises a batch of internal limits (processes, file descriptors, mbufs, kernel memory) past their desktop defaults.")
            .toggle()
            .keep_text("Leave it off, as it is on a normal install.")
            .opt(opt("on", "On",
                "What Apple used to enable on macOS Server. Worth having on a machine doing real work for other machines; pointless on a laptop.",
                &[("bootarg:serverperfmode", Some("1"))])
                .risk(Risk::Caution)
                .note("Takes effect at the next boot, and raises kernel memory use.")),

        // ------------------------------------------------------------ limits
        Tweak::new("file_limits", "limits", "Open file limit",
            "How many files the whole system, and any one process, may have open. The default is the usual cause of 'Too many open files' in build tools and servers.")
            .keep_text("Leave the system defaults.")
            .opt(opt("high", "High - 131072 / 65536",
                "Comfortable for large builds, databases and anything watching a big source tree.",
                &[
                    ("sysctl:kern.maxfiles", Some("131072")),
                    ("sysctl:kern.maxfilesperproc", Some("65536")),
                ]))
            .opt(opt("very_high", "Very high - 524288 / 262144",
                "For a machine serving a lot of connections. Each descriptor costs kernel memory.",
                &[
                    ("sysctl:kern.maxfiles", Some("524288")),
                    ("sysctl:kern.maxfilesperproc", Some("262144")),
                ])
                .risk(Risk::Caution)
                .note("Also raise the launchd limit, or per-process soft limits will still bite: `sudo launchctl limit maxfiles 262144 524288`."))
            .opt(opt("default", "Apple's defaults",
                "Put the limits back where a stock install has them.",
                &[
                    ("sysctl:kern.maxfiles", Some("49152")),
                    ("sysctl:kern.maxfilesperproc", Some("24576")),
                ])),

        Tweak::new("process_limits", "limits", "Process limit",
            "How many processes may exist, in total and per user.")
            .keep_text("Leave the system defaults.")
            .opt(opt("high", "High - 4096 / 2048",
                "Headroom for parallel builds and container-style workloads.",
                &[
                    ("sysctl:kern.maxproc", Some("4096")),
                    ("sysctl:kern.maxprocperuid", Some("2048")),
                ])
                .risk(Risk::Caution)
                .note("The kernel caps maxproc against available memory and will clamp a value it considers too high. Verification reports the number it actually took."))
            .opt(opt("default", "Apple's defaults",
                "Back to a stock install's limits.",
                &[
                    ("sysctl:kern.maxproc", Some("2048")),
                    ("sysctl:kern.maxprocperuid", Some("1024")),
                ])),

        Tweak::new("sysv_ipc", "limits", "System V shared memory",
            "The SysV IPC limits. PostgreSQL, Oracle and a few scientific packages need these raised and say so on startup.")
            .keep_text("Leave the (very small) defaults.")
            .opt(opt("database", "Database - 2 GiB segment",
                "A 2 GiB maximum segment with room for a few dozen of them, which is what a PostgreSQL install asks for.",
                &[
                    ("sysctl:kern.sysv.shmmax", Some("2147483648")),
                    ("sysctl:kern.sysv.shmall", Some("524288")),
                    ("sysctl:kern.sysv.shmseg", Some("48")),
                    ("sysctl:kern.sysv.shmmni", Some("128")),
                ])
                .risk(Risk::Caution)
                .note("shmall is counted in 4 KiB pages, so it has to be at least shmmax/4096 or the segment cannot be allocated. Some releases refuse an shmmax above 4 GiB.")),

        Tweak::new("ptys", "limits", "Pseudo-terminals",
            "How many ptys exist. Each terminal tab, ssh session and terminal multiplexer pane uses one.")
            .keep_text("Leave the default of 511.")
            .opt(opt("high", "999",
                "Enough for a machine with a lot of sessions open.",
                &[("sysctl:kern.tty.ptmx_max", Some("999"))])),

        // ------------------------------------------------------------ memory
        Tweak::new("compressor", "memory", "Memory compressor",
            "What Darwin does when memory runs short: compress pages in RAM, write them to a swap file, or both. Both is the default and almost always right.")
            .keep_text("Leave the default (compress, then swap).")
            .opt(opt("compress_only", "Compress, never swap",
                "Keeps everything in RAM. On a machine with plenty of memory and a disk you would rather not write to, this avoids swap files entirely - and means the kernel starts killing processes once compression is not enough.",
                &[("bootarg:vm_compressor", Some("2"))])
                .risk(Risk::Caution)
                .note("Under real memory pressure apps get killed instead of swapped. Takes effect at the next boot."))
            .opt(opt("default", "Compress and swap - Apple's default",
                "Compress first, swap what compression cannot save.",
                &[("bootarg:vm_compressor", Some("4"))])),

        Tweak::new("max_memory", "memory", "Cap visible memory",
            "Tell the kernel to use only this much RAM, in megabytes. For reproducing a low-memory bug on a machine that has plenty.")
            .number("bootarg:maxmem", "4096")
            .risk(Risk::Caution)
            .keep_text("Use all the memory in the machine."),

        Tweak::new("max_cpus", "memory", "Cap visible CPUs",
            "Boot with only this many logical CPUs. For reproducing a concurrency bug, or measuring how something scales.")
            .number("bootarg:cpus", "4")
            .risk(Risk::Caution)
            .keep_text("Use every CPU in the machine."),

        // ----------------------------------------------------------- network
        Tweak::new("socket_buffers", "network", "Socket buffers",
            "How much the kernel will buffer per socket, and the ceiling autotuning may grow to. The defaults are sized for a laptop on wifi.")
            .keep_text("Leave the default buffer sizes.")
            .opt(opt("throughput", "Throughput - 1 MiB, 8 MiB ceiling",
                "For moving large files over a fast link, or a long fat pipe where the default window never opens up.",
                &[
                    ("sysctl:kern.ipc.maxsockbuf", Some("8388608")),
                    ("sysctl:net.inet.tcp.sendspace", Some("1048576")),
                    ("sysctl:net.inet.tcp.recvspace", Some("1048576")),
                    ("sysctl:net.inet.tcp.autosndbufmax", Some("8388608")),
                    ("sysctl:net.inet.tcp.autorcvbufmax", Some("8388608")),
                ]))
            .opt(opt("high_throughput", "High throughput - 4 MiB, 16 MiB ceiling",
                "10-gigabit and up. Costs kernel memory per socket, so it is a poor trade on a machine with many idle connections.",
                &[
                    ("sysctl:kern.ipc.maxsockbuf", Some("16777216")),
                    ("sysctl:net.inet.tcp.sendspace", Some("4194304")),
                    ("sysctl:net.inet.tcp.recvspace", Some("4194304")),
                    ("sysctl:net.inet.tcp.autosndbufmax", Some("16777216")),
                    ("sysctl:net.inet.tcp.autorcvbufmax", Some("16777216")),
                ])
                .risk(Risk::Caution)),

        Tweak::new("listen_backlog", "network", "Listen backlog",
            "How many connections may wait to be accepted. A server under a burst drops connections when this is too small.")
            .keep_text("Leave the default of 128.")
            .opt(opt("server", "1024", "Sensible for anything accepting connections in earnest.",
                &[("sysctl:kern.ipc.somaxconn", Some("1024"))]))
            .opt(opt("high", "2048", "For a front-end taking a lot of short-lived connections.",
                &[("sysctl:kern.ipc.somaxconn", Some("2048"))])),

        Tweak::new("delayed_ack", "network", "Delayed ACK",
            "Darwin holds an ACK back briefly hoping to piggyback it on a reply. It saves packets and adds latency to request/response traffic.")
            .keep_text("Leave Apple's default (3).")
            .opt(opt("off", "Off - acknowledge immediately",
                "Measurably better for chatty protocols on a local network. More packets on the wire.",
                &[("sysctl:net.inet.tcp.delayed_ack", Some("0"))]))
            .opt(opt("moderate", "Moderate (1)",
                "Delay only when it is clearly useful.",
                &[("sysctl:net.inet.tcp.delayed_ack", Some("1"))]))
            .opt(opt("default", "Apple's default (3)",
                "Automatic, based on what the connection looks like.",
                &[("sysctl:net.inet.tcp.delayed_ack", Some("3"))])),

        Tweak::new("tcp_ecn", "network", "Explicit congestion notification",
            "Let routers signal congestion by marking packets instead of dropping them.")
            .toggle()
            .keep_text("Leave ECN as configured.")
            .opt(opt("on", "On, both directions",
                "Negotiate ECN on connections this machine makes and accepts.",
                &[
                    ("sysctl:net.inet.tcp.ecn_initiate_out", Some("1")),
                    ("sysctl:net.inet.tcp.ecn_negotiate_in", Some("1")),
                ]))
            .opt(opt("off", "Off",
                "No ECN. A handful of old middleboxes still break connections that try.",
                &[
                    ("sysctl:net.inet.tcp.ecn_initiate_out", Some("0")),
                    ("sysctl:net.inet.tcp.ecn_negotiate_in", Some("0")),
                ])),

        Tweak::new("ip_forwarding", "network", "IP forwarding",
            "Route packets between interfaces. Needed to turn the machine into a router or to share a VPN; off on a normal Mac.")
            .toggle()
            .keep_text("Leave forwarding off.")
            .opt(opt("on", "On, IPv4 and IPv6",
                "The machine will forward packets between its interfaces.",
                &[
                    ("sysctl:net.inet.ip.forwarding", Some("1")),
                    ("sysctl:net.inet6.ip6.forwarding", Some("1")),
                ])
                .risk(Risk::Caution)
                .note("A forwarding host on an untrusted network is a route into whatever is behind it. Pair it with pf rules.")),

        Tweak::new("icmp_limit", "network", "ICMP response rate limit",
            "How many ICMP error responses a second the kernel will send. Raising it makes traceroute behave; lowering it is a tiny bit of hardening.")
            .number("sysctl:net.inet.icmp.icmplim", "250")
            .keep_text("Leave the default."),

        // ----------------------------------------------------------- storage
        Tweak::new("io_throttle", "storage", "Background I/O throttling",
            "Darwin throttles I/O from low-priority work (Spotlight, Time Machine, backups) so the foreground stays responsive.")
            .toggle()
            .keep_text("Leave throttling on.")
            .opt(opt("off", "Off",
                "Background jobs run at full speed. Useful when the background job *is* the work - a large rsync or an indexing run you are waiting on.",
                &[("sysctl:debug.lowpri_throttle_enabled", Some("0"))])
                .risk(Risk::Caution)
                .note("Interactive responsiveness suffers while anything is doing bulk I/O."))
            .opt(opt("on", "On - Apple's default",
                "Throttle low-priority I/O.",
                &[("sysctl:debug.lowpri_throttle_enabled", Some("1"))])),

        Tweak::new("coredumps", "storage", "Kernel-written core dumps",
            "Whether a crashing process leaves a core file. Off by default, because cores are large and contain whatever was in memory.")
            .toggle()
            .keep_text("Leave core dumps off.")
            .opt(opt("on", "On, in /cores",
                "Write cores to /cores, named after the process and pid.",
                &[
                    ("sysctl:kern.coredump", Some("1")),
                    ("sysctl:kern.corefile", Some("/cores/core.%P")),
                ])
                .risk(Risk::Caution)
                .note("A core holds everything the process had in memory, keys included, and is readable by anyone who can read /cores. Create it with restrictive permissions first.")),

        // ---------------------------------------------------------- security
        Tweak::new("amfi", "security", "Code-signing enforcement (AMFI)",
            "AppleMobileFileIntegrity is what refuses to run unsigned or tampered code. Turning it off is how you load an unsigned kext or inject into a signed process - and it is also what every piece of malware would like you to do.")
            .toggle()
            .keep_text("Leave code-signing enforcement on.")
            .opt(opt("off", "Off - run unsigned code",
                "Disables AMFI entirely for the next boot onwards.",
                &[("bootarg:amfi_get_out_of_my_way", Some("1"))])
                .risk(Risk::Risky)
                .note("Needs SIP off, and leaves the machine with no code-signing enforcement at all. Set it on a machine you are testing with, not one you use.")),

        Tweak::new("kaslr", "security", "Kernel address space randomisation",
            "The kernel is loaded at a randomised offset so an attacker cannot predict addresses. Turning it off makes kernel debugging far easier and exploitation far easier too.")
            .toggle()
            .keep_text("Leave kernel ASLR on.")
            .opt(opt("off", "Off - fixed kernel slide",
                "The kernel loads at the same address every boot, so symbols from one session are valid in the next.",
                &[("bootarg:slide", Some("0"))])
                .risk(Risk::Risky)
                .note("Needs SIP off. Only worth it on a dedicated debug machine.")),

        // ------------------------------------------------------------- debug
        Tweak::new("verbose_boot", "debug", "Verbose boot",
            "Show the kernel log while booting instead of the Apple logo. The quickest way to see where a boot is hanging.")
            .toggle()
            .keep_text("Boot normally.")
            .opt(opt("on", "On",
                "Every boot shows kernel messages.",
                &[("bootarg:-v", Some(""))])),

        Tweak::new("keepsyms", "debug", "Keep kernel symbols",
            "Keep the symbol table in memory so a panic log has function names in it instead of raw addresses.")
            .toggle()
            .keep_text("Leave it as the default.")
            .opt(opt("on", "On",
                "Costs a little memory and makes every panic report readable. Worth it on anything you are debugging.",
                &[("bootarg:keepsyms", Some("1"))])),

        Tweak::new("panic_detail", "debug", "Panic reporting",
            "How much the kernel says when it panics, and whether the power button can force an NMI.")
            .keep_text("Leave the default panic behaviour.")
            .opt(opt("on_screen", "Panic info on screen",
                "Draw the panic log on the display, and enable NMI so a wedged machine can be made to panic rather than just reset.",
                &[("bootarg:debug", Some("0x144"))])
                .risk(Risk::Caution))
            .opt(opt("remote", "Two-machine kernel debugging",
                "The classic kdp setup: panic info on screen, NMI, kernel printf over the debug link. Needs a second machine running lldb and an interface named below.",
                &[("bootarg:debug", Some("0x14e"))])
                .risk(Risk::Caution)
                .note("Without a debugger attached a machine in this mode waits at a panic instead of rebooting.")),

        Tweak::new("kdp_interface", "debug", "Debug interface",
            "Which network interface kdp listens on for two-machine debugging, e.g. `en0`.")
            .text("bootarg:kdp_match_name", "en0")
            .keep_text("Let the kernel choose."),

        Tweak::new("watchdog", "debug", "Hardware watchdog",
            "The watchdog resets a machine that stops responding. While single-stepping a kernel in a debugger, that is exactly the wrong behaviour.")
            .toggle()
            .keep_text("Leave the watchdog enabled.")
            .opt(opt("off", "Off",
                "The machine will hang rather than reset.",
                &[("bootarg:wdt", Some("-1"))])
                .risk(Risk::Risky)
                .note("A hung machine stays hung. Only for a machine you are debugging, with a debugger attached.")),

        // ------------------------------------------------------------- build
        Tweak::new(KERNEL_CONFIG_TWEAK, "build", "Kernel configuration",
            "Which of XNU's four configurations to build. This is not a size/speed dial: development and debug kernels enable assertions and extra checking throughout the kernel, and are what Apple's own debug kernels are.")
            .keep_text("Release - what ships.")
            .opt(opt("release", "Release",
                "No assertions, no extra checking. The configuration most likely to build against the public SDK.",
                &[]))
            .opt(opt("development", "Development",
                "Assertions on, plus the kernel's own test machinery. The usual choice for working on XNU.",
                &[])
                .risk(Risk::Caution))
            .opt(opt("debug", "Debug",
                "Everything development has, plus no optimisation in places and far more checking. Slow.",
                &[])
                .risk(Risk::Caution))
            .opt(opt("kasan", "KASAN",
                "The kernel address sanitizer. Finds memory errors, costs a lot of performance and memory.",
                &[])
                .risk(Risk::Caution)
                .note("Some KASAN variants only build against Apple's internal SDK, which is not part of Xcode.")),

        Tweak::new("assertions", "build", "Kernel assertions",
            "MACH_ASSERT turns the kernel's own internal consistency checks into panics instead of silence.")
            .toggle()
            .keep_text("Leave it as the configuration sets it.")
            .opt(opt("on", "On", "Assertions compiled in.", &[("xnu:MACH_ASSERT", Y)])
                .risk(Risk::Caution)
                .note("An assertion that fires panics the machine. That is the point, and it is not what you want on a machine you rely on."))
            .opt(opt("off", "Off", "No assertions.", &[("xnu:MACH_ASSERT", UNMANAGED)])),

        Tweak::new("dtrace", "build", "DTrace",
            "The kernel side of DTrace, which is what `dtrace`, `iosnoop` and Instruments' deeper traces need.")
            .toggle()
            .keep_text("Leave DTrace as the tree has it.")
            .opt(opt("on", "On", "Build DTrace probes into the kernel.", &[("xnu:CONFIG_DTRACE", Y)]))
            .opt(opt("off", "Off",
                "Drops DTrace. Smaller and slightly faster, and breaks every DTrace-based tool.",
                &[("xnu:CONFIG_DTRACE", UNMANAGED)])
                .risk(Risk::Caution)),

        Tweak::new("kdp_build", "build", "Kernel debugger (kdp)",
            "Compile in the kernel debugging protocol, without which a kernel cannot be debugged from another machine at all.")
            .toggle()
            .keep_text("Leave kdp as the tree has it.")
            .opt(opt("on", "On, interactive",
                "kdp plus interactive debugging, so lldb can stop and inspect the kernel rather than only read a panic dump.",
                &[
                    ("xnu:MACH_KDP", Y),
                    ("xnu:CONFIG_KDP_INTERACTIVE_DEBUGGING", Y),
                ]))
            .opt(opt("dump_only", "Dump only",
                "kdp can send a core after a panic, but nothing can attach to a running kernel.",
                &[
                    ("xnu:MACH_KDP", Y),
                    ("xnu:CONFIG_KDP_INTERACTIVE_DEBUGGING", UNMANAGED),
                ]))
            .opt(opt("off", "Off", "No kernel debugging.", &[("xnu:MACH_KDP", UNMANAGED)])
                .risk(Risk::Caution)),

        Tweak::new("xnupost", "build", "Kernel self-tests",
            "CONFIG_XNUPOST builds XNU's in-kernel test suite, which runs at boot and reports through sysctl.")
            .toggle()
            .keep_text("Leave the self-tests out.")
            .opt(opt("on", "On", "Run the kernel's own tests at boot.", &[("xnu:CONFIG_XNUPOST", Y)])
                .risk(Risk::Caution)
                .note("A failing test can panic at boot. That is what it is for.")),

        Tweak::new("zone_debug", "build", "Allocator debugging",
            "Extra checking in the zone allocator, which is where most kernel memory comes from and where most kernel memory bugs show up.")
            .keep_text("No extra allocator checking.")
            .opt(opt("leaks", "Leak detection",
                "Track allocations so a leak can be attributed to a call site.",
                &[("xnu:CONFIG_ZLEAKS", Y)])
                .risk(Risk::Caution))
            .opt(opt("guard", "Guarded allocations (gzalloc)",
                "Every allocation gets its own page with guard pages around it, so an overrun faults immediately instead of corrupting a neighbour. Uses a great deal of memory.",
                &[("xnu:CONFIG_GZALLOC", Y), ("xnu:CONFIG_ZLEAKS", Y)])
                .risk(Risk::Risky)
                .note("gzalloc needs a lot of RAM and makes the kernel much slower. It is a debugging tool, not a hardening option.")),

        Tweak::new("sanitizers", "build", "Sanitizers",
            "Compiler-assisted checking inside the kernel. Each of these finds a different class of bug and costs real performance.")
            .keep_text("No sanitizers.")
            .opt(opt("ubsan", "UBSan - undefined behaviour",
                "Traps signed overflow, bad shifts, misaligned access and friends.",
                &[("xnu:CONFIG_UBSAN", Y)])
                .risk(Risk::Caution))
            .opt(opt("kasan", "KASAN - memory errors",
                "Finds use-after-free and out-of-bounds access. Pair it with the KASAN kernel configuration.",
                &[("xnu:CONFIG_KASAN", Y)])
                .risk(Risk::Risky)
                .note("KASAN roughly halves performance and wants the `kasan` kernel configuration, not `release`."))
            .opt(opt("ksancov", "Coverage (ksancov)",
                "Edge coverage, for fuzzing the kernel.",
                &[("xnu:CONFIG_KSANCOV", Y)])
                .risk(Risk::Caution)),

        Tweak::new("iotracking", "build", "IOKit allocation tracking",
            "IOTRACKING records where IOKit allocations came from, which is how an IOKit leak gets found.")
            .toggle()
            .keep_text("Leave IOKit tracking out.")
            .opt(opt("on", "On", "Track IOKit allocations.",
                &[("xnu:IOTRACKING", Y), ("xnu:IOKITSTATS", Y)])
                .risk(Risk::Caution)),

        Tweak::new("counters", "build", "Performance counters",
            "The kernel side of CPU performance counters, which Instruments and `perf`-style tools read.")
            .toggle()
            .keep_text("Leave the counters as the tree has them.")
            .opt(opt("on", "On",
                "kpc and kperf, plus the CPU counter subsystem under both the names XNU has used for it.",
                &[
                    ("xnu:KPC", Y),
                    ("xnu:KPERF", Y),
                    ("xnu:MONOTONIC", Y),
                    ("xnu:CONFIG_CPU_COUNTERS", Y),
                ]))
            .opt(opt("off", "Off", "No counter support.",
                &[("xnu:KPC", UNMANAGED), ("xnu:KPERF", UNMANAGED)])
                .risk(Risk::Caution)),

        Tweak::new("telemetry", "build", "Kernel telemetry",
            "CONFIG_TELEMETRY is the periodic stack sampling the system uses for its own performance reports.")
            .toggle()
            .keep_text("Leave telemetry as the tree has it.")
            .opt(opt("off", "Off", "Drop the sampling machinery.",
                &[("xnu:CONFIG_TELEMETRY", UNMANAGED)])
                .risk(Risk::Caution)
                .note("Some userspace performance tooling stops working."))
            .opt(opt("on", "On", "Keep it.", &[("xnu:CONFIG_TELEMETRY", Y)])),

        Tweak::new("memorystatus", "build", "Memory pressure and jetsam",
            "The subsystem that notices memory pressure and kills processes to recover - which on a Mac is how the system stays alive under load.")
            .keep_text("Leave it exactly as the tree has it.")
            .opt(opt("on", "On, with freezing",
                "Pressure notifications, jetsam and process freezing.",
                &[
                    ("xnu:CONFIG_MEMORYSTATUS", Y),
                    ("xnu:CONFIG_JETSAM", Y),
                    ("xnu:CONFIG_FREEZE", Y),
                    ("xnu:VM_PRESSURE_EVENTS", Y),
                ]))
            .opt(opt("no_jetsam", "Pressure notifications without jetsam",
                "The kernel reports pressure but does not kill anything. For investigating what a process does under pressure.",
                &[
                    ("xnu:CONFIG_MEMORYSTATUS", Y),
                    ("xnu:CONFIG_JETSAM", UNMANAGED),
                ])
                .risk(Risk::Risky)
                .note("Without jetsam, running out of memory wedges the machine instead of losing one process.")),

        Tweak::new("macf", "build", "Mandatory access control (MACF)",
            "The hook layer every sandbox, SIP check and entitlement check on the system is built on.")
            .toggle()
            .keep_text("Leave MACF on, which is the only sensible choice.")
            .opt(opt("off", "Off",
                "Removes the MAC framework.",
                &[("xnu:CONFIG_MACF", UNMANAGED)])
                .risk(Risk::Risky)
                .note("The App Sandbox, SIP's file protections and entitlement enforcement all go with it. A kernel built this way should not be booted on a machine you care about."))
            .opt(opt("on", "On", "Keep MACF.", &[("xnu:CONFIG_MACF", Y)])),

        Tweak::new("audit", "build", "BSM audit",
            "The BSD audit subsystem behind `auditd` and `praudit`.")
            .toggle()
            .keep_text("Leave auditing as the tree has it.")
            .opt(opt("on", "On", "Keep audit support.", &[("xnu:CONFIG_AUDIT", Y)]))
            .opt(opt("off", "Off", "Drop it. Smaller kernel, no audit trail.",
                &[("xnu:CONFIG_AUDIT", UNMANAGED)])
                .risk(Risk::Caution)),

        Tweak::new("net_build", "build", "Networking features",
            "Which of XNU's optional networking pieces get compiled in.")
            .keep_text("Leave the tree's own selection.")
            .opt(opt("full", "Everything",
                "Multipath TCP, IPsec, the packet filter with logging, and dummynet for shaping.",
                &[
                    ("xnu:MULTIPATH", Y),
                    ("xnu:MPTCP", Y),
                    ("xnu:IPSEC", Y),
                    ("xnu:PF", Y),
                    ("xnu:PFLOG", Y),
                    ("xnu:DUMMYNET", Y),
                ]))
            .opt(opt("minimal", "Filtering only",
                "pf, and nothing else optional. Drops MPTCP, IPsec and dummynet.",
                &[
                    ("xnu:PF", Y),
                    ("xnu:MULTIPATH", UNMANAGED),
                    ("xnu:MPTCP", UNMANAGED),
                    ("xnu:DUMMYNET", UNMANAGED),
                ])
                .risk(Risk::Caution)
                .note("Dropping IPsec breaks the built-in VPN types.")),

        Tweak::new("fs_build", "build", "Filesystem features",
            "The optional filesystem layers: disk quotas, named streams, AppleDouble handling, file-system events and transparent compression.")
            .keep_text("Leave the tree's own selection.")
            .opt(opt("full", "Everything",
                "All of them. This is close to what ships.",
                &[
                    ("xnu:QUOTA", Y),
                    ("xnu:NAMEDSTREAMS", Y),
                    ("xnu:CONFIG_APPLEDOUBLE", Y),
                    ("xnu:CONFIG_FSE", Y),
                    ("xnu:FS_COMPRESSION", Y),
                ]))
            .opt(opt("lean", "Without quotas",
                "Drops disk quota support, which almost nothing on a Mac uses.",
                &[
                    ("xnu:QUOTA", UNMANAGED),
                    ("xnu:NAMEDSTREAMS", Y),
                    ("xnu:CONFIG_FSE", Y),
                    ("xnu:FS_COMPRESSION", Y),
                ])
                .risk(Risk::Caution)
                .note("Keep CONFIG_FSE: Spotlight and anything using FSEvents depend on it.")),

        Tweak::new("sysv_build", "build", "System V IPC",
            "SysV semaphores, message queues and shared memory, compiled in.")
            .toggle()
            .keep_text("Leave SysV IPC as the tree has it.")
            .opt(opt("on", "On",
                "Keep all three. Needed by PostgreSQL and a lot of ported Unix software.",
                &[("xnu:SYSV_SEM", Y), ("xnu:SYSV_MSG", Y), ("xnu:SYSV_SHM", Y)]))
            .opt(opt("off", "Off", "Drop them.",
                &[
                    ("xnu:SYSV_SEM", UNMANAGED),
                    ("xnu:SYSV_MSG", UNMANAGED),
                    ("xnu:SYSV_SHM", UNMANAGED),
                ])
                .risk(Risk::Risky)
                .note("Software that expects SysV IPC fails at startup, and the sysctls under kern.sysv disappear.")),
    ]
}

// -------------------------------------------------------------------- profiles

pub const PROFILES: &[Profile] = &[
    Profile {
        id: "mac_desktop",
        title: "Responsive Mac",
        desc: "Runtime sysctls only, so nothing here needs a reboot or SIP off: precise timers, immediate ACKs, bigger socket buffers and a high open-file limit.",
        recommended_for: "A Mac you use, where you would rather not touch NVRAM",
        selections: &[
            ("timer_coalescing", "off"),
            ("delayed_ack", "off"),
            ("socket_buffers", "throughput"),
            ("file_limits", "high"),
            ("ptys", "high"),
            ("tcp_ecn", "on"),
        ],
    },
    Profile {
        id: "mac_server",
        title: "Mac as a server",
        desc: "Server performance mode, large socket buffers, a deep listen backlog and raised process and descriptor limits. Needs one reboot for the boot-arg.",
        recommended_for: "A Mac serving other machines",
        selections: &[
            ("serverperfmode", "on"),
            ("file_limits", "very_high"),
            ("process_limits", "high"),
            ("socket_buffers", "high_throughput"),
            ("listen_backlog", "high"),
            ("delayed_ack", "default"),
            ("tcp_ecn", "on"),
            ("keepsyms", "on"),
        ],
    },
    Profile {
        id: "mac_developer",
        title: "Developer machine",
        desc: "Sized for big builds and a lot of open files, with core dumps and readable panic logs turned on. No boot-args that weaken security.",
        recommended_for: "A machine that compiles things all day",
        selections: &[
            ("file_limits", "high"),
            ("process_limits", "high"),
            ("ptys", "high"),
            ("io_throttle", "off"),
            ("coredumps", "on"),
            ("keepsyms", "on"),
            ("sysv_ipc", "database"),
        ],
    },
    Profile {
        id: "low_latency",
        title: "Low latency",
        desc: "Everything that trades power and throughput for timing: no timer coalescing, no delayed ACKs, no background I/O throttling.",
        recommended_for: "Audio work, instrument control, anything sampling at a fixed rate",
        selections: &[
            ("timer_coalescing", "off"),
            ("delayed_ack", "off"),
            ("io_throttle", "off"),
            ("socket_buffers", "throughput"),
        ],
    },
    Profile {
        id: "xnu_release",
        title: "Build XNU: release",
        desc: "A plain release kernel with nothing exotic selected. The configuration most likely to build against the public SDK, and the one to try first.",
        recommended_for: "A first XNU build",
        selections: &[
            ("xnu_config", "release"),
            ("dtrace", "on"),
            ("kdp_build", "dump_only"),
            ("macf", "on"),
            ("audit", "on"),
            ("sysv_build", "on"),
        ],
    },
    Profile {
        id: "xnu_debug",
        title: "Build XNU: for debugging",
        desc: "A development kernel with assertions, interactive kdp, the kernel self-tests, allocator leak detection and IOKit tracking. Boots slower, panics louder, tells you far more.",
        recommended_for: "Working on the kernel itself, on a machine you can afford to lose",
        selections: &[
            ("xnu_config", "development"),
            ("assertions", "on"),
            ("dtrace", "on"),
            ("kdp_build", "on"),
            ("xnupost", "on"),
            ("zone_debug", "leaks"),
            ("iotracking", "on"),
            ("counters", "on"),
            ("keepsyms", "on"),
            ("panic_detail", "on_screen"),
        ],
    },
];

pub fn profile(id: &str) -> Option<&'static Profile> {
    PROFILES.iter().find(|p| p.id == id)
}

/// Which profile suits the machine, for pre-selecting one in the GUI.
pub fn profile_hint(threads: usize, is_laptop: bool) -> &'static str {
    if is_laptop {
        "mac_desktop"
    } else if threads >= 12 {
        "mac_developer"
    } else {
        "mac_desktop"
    }
}

pub fn to_json() -> crate::json::Json {
    crate::catalog::catalog_json(GROUPS, tweaks(), PROFILES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Kind;
    use crate::darwin::tunables::{self, Scope};
    use std::collections::BTreeMap;

    fn sel(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn every_tweak_is_wellformed() {
        let mut ids = Vec::new();
        for t in tweaks() {
            assert!(!t.id.is_empty(), "a tweak has no id");
            assert!(!ids.contains(&t.id), "duplicate tweak id {}", t.id);
            ids.push(t.id);
            assert!(
                GROUPS.iter().any(|g| g.id == t.group),
                "{} is in group {:?}, which does not exist",
                t.id,
                t.group
            );
            assert!(!t.title.is_empty(), "{} has no title", t.id);
            assert!(!t.desc.is_empty(), "{} has no description", t.id);

            match t.kind {
                Kind::Text | Kind::Number => {
                    // A free-form tweak writes straight to one key, so that
                    // key has to be a real, writable one.
                    assert!(
                        tunables::valid_key(t.symbol),
                        "{} writes to {:?}, which is not a valid key",
                        t.id,
                        t.symbol
                    );
                    assert!(!t.placeholder.is_empty(), "{} has no placeholder", t.id);
                }
                _ => {
                    assert!(t.opts.len() >= 2, "{} offers nothing to choose", t.id);
                    assert_eq!(t.opts[0].id, "keep", "{} must start with 'keep'", t.id);
                    let mut opt_ids = Vec::new();
                    for o in &t.opts {
                        assert!(
                            !opt_ids.contains(&o.id),
                            "{}: duplicate option {}",
                            t.id,
                            o.id
                        );
                        opt_ids.push(o.id);
                        assert!(!o.label.is_empty(), "{}/{} has no label", t.id, o.id);
                        assert!(!o.desc.is_empty(), "{}/{} has no description", t.id, o.id);
                        for (key, value) in &o.sets {
                            assert!(
                                tunables::valid_key(key),
                                "{}/{} sets {:?}, which is not a valid key",
                                t.id,
                                o.id,
                                key
                            );
                            if let Some(v) = value {
                                assert!(
                                    tunables::valid_value(v),
                                    "{}/{} sets {key}={v:?}, which is not a valid value",
                                    t.id,
                                    o.id
                                );
                            }
                        }
                    }
                    // Only `keep` and the build-configuration tweak set
                    // nothing: everything else must actually do something.
                    if t.id != KERNEL_CONFIG_TWEAK {
                        assert!(
                            t.opts.iter().skip(1).all(|o| !o.sets.is_empty()),
                            "{} has an option that changes nothing",
                            t.id
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_sysctl_option_never_asks_for_not_managed() {
        // `None` means "leave it alone", and a sysctl cannot be unset. An
        // option meaning to turn a sysctl off has to write `0`, so a `None`
        // here would be a silent no-op.
        for t in tweaks() {
            for o in &t.opts {
                for (key, value) in &o.sets {
                    if tunables::scope_of(key) == Some(Scope::Sysctl) {
                        assert!(
                            value.is_some(),
                            "{}/{} leaves {key} unmanaged; write an explicit value instead",
                            t.id,
                            o.id
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn catalog_options_never_disagree_with_each_other() {
        // Two options inside one tweak are alternatives, so they may differ.
        // Two options in *different* tweaks fighting over one key means a
        // selection whose result depends on catalog order - which is a bug
        // here, not something to report to the user at runtime.
        let mut owner: BTreeMap<&str, (&str, &Option<&str>)> = BTreeMap::new();
        for t in tweaks() {
            for o in &t.opts {
                for (key, value) in &o.sets {
                    match owner.get(key) {
                        Some((other, prior)) if *other != t.id => {
                            assert_eq!(
                                *prior, value,
                                "{} and {other} both set {key}, to different values",
                                t.id
                            );
                        }
                        _ => {
                            owner.insert(key, (t.id, value));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn every_profile_reference_resolves() {
        let mut ids = Vec::new();
        for p in PROFILES {
            assert!(!ids.contains(&p.id), "duplicate profile {}", p.id);
            ids.push(p.id);
            assert!(!p.title.is_empty() && !p.desc.is_empty(), "{}", p.id);
            assert!(!p.recommended_for.is_empty(), "{}", p.id);
            assert!(!p.selections.is_empty(), "{} selects nothing", p.id);
            for (tweak_id, option_id) in p.selections {
                let t = tweak(tweak_id)
                    .unwrap_or_else(|| panic!("profile {} names unknown tweak {tweak_id}", p.id));
                if matches!(t.kind, Kind::Text | Kind::Number) {
                    continue;
                }
                assert!(
                    t.option(option_id).is_some(),
                    "profile {} sets {tweak_id}={option_id}, which is not an option",
                    p.id
                );
            }
            // Resolving must be clean: a profile that produced warnings or
            // conflicts would be shipping a known-bad selection.
            let r = super::super::resolve(&selections_map(p.selections), "");
            assert!(r.unknown.is_empty(), "{}: {:?}", p.id, r.unknown);
            assert!(r.conflicts.is_empty(), "{}: {:?}", p.id, r.conflicts);
            assert!(!r.fragment.is_empty(), "{} resolves to nothing", p.id);
        }
        // And the profile the GUI suggests is always a real one.
        for hint in [
            profile_hint(4, true),
            profile_hint(16, false),
            profile_hint(1, false),
        ] {
            assert!(profile(hint).is_some(), "{hint} is not a profile");
        }
    }

    fn selections_map(pairs: &[(&'static str, &'static str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn aliases_only_name_options_the_catalog_uses() {
        for group in ALIASES {
            assert!(group.len() >= 2, "an alias group needs at least two names");
            for name in *group {
                assert!(
                    tunables::scope_of(name) == Some(Scope::Master),
                    "{name} is in an alias group but is not an XNU option"
                );
                assert!(
                    tweaks()
                        .iter()
                        .flat_map(|t| &t.opts)
                        .flat_map(|o| &o.sets)
                        .any(|(k, _)| k == name),
                    "{name} is declared as an alias but no option sets it"
                );
            }
        }
    }

    #[test]
    fn resolving_produces_the_keys_each_scope_expects() {
        let r = super::super::resolve(
            &sel(&[
                ("file_limits", "high"),
                ("keepsyms", "on"),
                ("dtrace", "on"),
                ("verbose_boot", "on"),
            ]),
            "",
        );
        let find = |k: &str| r.fragment.iter().find(|(key, _)| key == k).map(|(_, v)| v);
        assert_eq!(
            find("sysctl:kern.maxfiles"),
            Some(&Some("131072".to_string()))
        );
        assert_eq!(find("bootarg:keepsyms"), Some(&Some("1".to_string())));
        assert_eq!(find("xnu:CONFIG_DTRACE"), Some(&Some("y".to_string())));
        // A bare boot-arg flag carries no value, and is not the same as off.
        assert_eq!(find("bootarg:-v"), Some(&Some(String::new())));
        assert_eq!(
            tunables::scopes_touched(&r.fragment),
            vec![Scope::Sysctl, Scope::BootArg, Scope::Master]
        );
    }

    #[test]
    fn a_free_form_value_is_written_unquoted() {
        // Kconfig strings are quoted; a boot-arg token is not, and a stray
        // quote would end up in NVRAM.
        let r = super::super::resolve(&sel(&[("kdp_interface", "en0")]), "");
        assert_eq!(
            r.fragment,
            vec![(
                "bootarg:kdp_match_name".to_string(),
                Some("en0".to_string())
            )]
        );
        let text = tunables::fragment_text(&r.fragment);
        assert_eq!(text, "bootarg:kdp_match_name=en0\n");
        assert!(!text.contains('"'));
    }

    #[test]
    fn a_number_tweak_rejects_what_is_not_a_number() {
        let r = super::super::resolve(&sel(&[("max_memory", "4096")]), "");
        assert_eq!(
            r.fragment,
            vec![("bootarg:maxmem".to_string(), Some("4096".to_string()))]
        );
        let bad = super::super::resolve(&sel(&[("max_memory", "lots; reboot")]), "");
        assert!(bad.fragment.is_empty());
        assert!(bad.notes.iter().any(|n| n.level == "error"));
    }

    #[test]
    fn the_users_own_lines_win_and_the_override_is_reported() {
        let r = super::super::resolve(
            &sel(&[("file_limits", "high")]),
            "sysctl:kern.maxfiles=999999\n",
        );
        let value = r
            .fragment
            .iter()
            .find(|(k, _)| k == "sysctl:kern.maxfiles")
            .map(|(_, v)| v.clone())
            .unwrap();
        assert_eq!(value, Some("999999".to_string()));
        assert_eq!(r.conflicts.len(), 1);
        assert_eq!(r.conflicts[0].winning_tweak, crate::catalog::EXTRA);
        assert_eq!(r.conflicts[0].previous_value, "131072");
    }

    #[test]
    fn the_build_configuration_is_an_instruction_not_a_key() {
        // Like localmodconfig on Linux: it tells the build what to do, and
        // there is no config line for it.
        for id in ["release", "development", "debug", "kasan"] {
            let selections = sel(&[(KERNEL_CONFIG_TWEAK, id)]);
            let r = super::super::resolve(&selections, "");
            assert!(r.fragment.is_empty(), "{id} wrote a key: {:?}", r.fragment);
            assert!(r.unknown.is_empty());
            assert_eq!(
                super::super::kernel_config(&selections),
                crate::darwin::xnu::KernelConfig::parse(id).unwrap()
            );
        }
        // Nothing selected means release, which is what ships.
        assert_eq!(
            super::super::kernel_config(&BTreeMap::new()),
            crate::darwin::xnu::KernelConfig::Release
        );
    }

    #[test]
    fn risky_options_are_the_ones_that_deserve_it() {
        // Anything that removes code-signing enforcement, kernel ASLR, the MAC
        // framework or jetsam has to be marked Risky, or the GUI will not ask
        // for an explicit confirmation before applying it.
        for (tweak_id, option_id) in [
            ("amfi", "off"),
            ("kaslr", "off"),
            ("macf", "off"),
            ("memorystatus", "no_jetsam"),
            ("watchdog", "off"),
            ("sysv_build", "off"),
        ] {
            let o = tweak(tweak_id)
                .unwrap_or_else(|| panic!("no tweak {tweak_id}"))
                .option(option_id)
                .unwrap_or_else(|| panic!("no option {tweak_id}={option_id}"));
            assert_eq!(
                o.risk,
                Risk::Risky,
                "{tweak_id}={option_id} should be marked risky"
            );
            assert!(!o.note.is_empty(), "{tweak_id}={option_id} needs a note");
        }
        let r = super::super::resolve(&sel(&[("file_limits", "high"), ("amfi", "off")]), "");
        assert_eq!(r.risk, Risk::Risky);
    }

    #[test]
    fn every_risky_or_caution_option_explains_itself() {
        for t in tweaks() {
            for o in &t.opts {
                if o.risk != Risk::Safe {
                    assert!(
                        !o.note.is_empty() || !o.desc.is_empty(),
                        "{}/{} is {} with nothing said about why",
                        t.id,
                        o.id,
                        o.risk.as_str()
                    );
                }
            }
        }
    }

    #[test]
    fn catalog_json_is_parseable_and_complete() {
        let doc = to_json();
        let groups = doc
            .get("groups")
            .and_then(crate::json::Json::as_array)
            .unwrap();
        assert_eq!(groups.len(), GROUPS.len());
        let json_tweaks = doc
            .get("tweaks")
            .and_then(crate::json::Json::as_array)
            .unwrap();
        assert_eq!(json_tweaks.len(), tweaks().len());
        let profiles = doc
            .get("profiles")
            .and_then(crate::json::Json::as_array)
            .unwrap();
        assert_eq!(profiles.len(), PROFILES.len());
        // Round-trips through the JSON writer, so the GUI can read it.
        assert!(crate::json::parse(&doc.to_string()).is_ok());
    }

    #[test]
    fn the_runtime_only_profiles_really_are_runtime_only() {
        // The point of these is that they need no reboot, no SIP change and no
        // compiler. If one quietly grew a boot-arg, that promise would be
        // broken and the Start page's advice would be wrong.
        for id in ["mac_desktop", "low_latency"] {
            let p = profile(id).unwrap();
            let r = super::super::resolve(&selections_map(p.selections), "");
            assert_eq!(
                tunables::scopes_touched(&r.fragment),
                vec![Scope::Sysctl],
                "{id} should only touch sysctls"
            );
            assert_ne!(r.risk, Risk::Risky, "{id} should not need a confirmation");
        }
        // And a pure XNU profile only touches build options, so it never needs
        // root and never changes the running machine.
        let p = profile("xnu_release").unwrap();
        let r = super::super::resolve(&selections_map(p.selections), "");
        assert_eq!(
            tunables::scopes_touched(&r.fragment),
            vec![Scope::Master],
            "xnu_release should only touch XNU options"
        );
    }

    #[test]
    fn groups_are_distinct_and_all_used() {
        let mut ids = Vec::new();
        for g in GROUPS {
            assert!(!ids.contains(&g.id), "duplicate group {}", g.id);
            ids.push(g.id);
            assert!(!g.title.is_empty() && !g.blurb.is_empty(), "{}", g.id);
            assert!(
                tweaks().iter().any(|t| t.group == g.id),
                "group {} has no tweaks",
                g.id
            );
        }
    }
}
