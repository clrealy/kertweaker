# kertweaker

Tweak a Linux or Darwin kernel from a GUI, then build it for the machine you are
sitting at.

You pick things in plain terms - "full preemption", "BBR networking", "ready for
Steam", "precise timers", "DTrace" - and kertweaker shows exactly what that
changes, applies or builds it, and tells you about anything that did not stick.

![Picking tweaks: each option shows the config lines it sets](docs/tweaks.png)

- **One small binary, no dependencies.** Pure Rust standard library. The GUI is
  served from the binary to your browser on `127.0.0.1`.
- **Honest about what happened.** Every option you asked for is checked against
  the result. On Linux that means re-reading the config after
  `make olddefconfig`; on Darwin it means reading every `sysctl` back after
  setting it. Anything that did not stick is listed, instead of being
  discovered after a two-hour build or a reboot.
- **`.kernel` files.** Save a whole recipe - which platform, tweaks, extra
  options, software, build settings - to one file. Open it later, on another
  machine, or share it.
- **Never installs behind your back.** It builds, then hands you the exact
  commands. On Linux, installing only happens if you ask *and* run it as root.
  On Darwin it never installs a kernel at all, because doing so means turning
  the machine's security off.

## Two platforms, two quite different jobs

kertweaker handles both kernels, and it is worth being clear that they are not
variations on a theme.

| | Linux | Darwin |
| --- | --- | --- |
| Compile-time options | Kconfig, one `.config` | BSD-style `options` lines in XNU's `config/MASTER*` |
| Dependency resolution | `make olddefconfig` tells you what is possible | nothing to ask; a bad combination is a compile error |
| Runtime tuning | not what this tool does | **most of what you would want**: `sysctl` and `boot-args` |
| Getting a tweak | build a kernel | usually one command, no compiler |
| Booting what you built | keep the old kernel, pick it from the boot menu | needs SIP off, and on Apple silicon, Permissive Security |

So the Darwin side offers two things, and a recipe can use either or both:

1. **Runtime tunables.** `sysctl` values and the NVRAM `boot-args` string, read
   from the machine you are on, changed with commands kertweaker shows you, and
   verified by reading them back. No compiler involved, and a `sysctl` change is
   reversible in a second.
2. **An XNU build.** Apple publishes XNU per OS release. kertweaker can fetch a
   tagged tree, edit its `config/MASTER` options, and compile it with Xcode.

A kernel can only be built on its own platform - kbuild needs a Linux tree and a
GNU toolchain, XNU needs Xcode and an Apple SDK. kertweaker says so up front
rather than letting a build discover it, and you can still put a recipe together
on either machine and save it as a `.kernel` file for the other.

> **On the Darwin side being new:** the Linux side has been exercised against
> real kernel trees. The Darwin side was written from Apple's published XNU
> sources and documentation and is covered by the test suite, but it has not yet
> been run against real hardware. Treat the sysctl and boot-arg values as
> starting points to verify on your own machine - which is exactly what the
> read-back verification is for.

## Quick start

```bash
cargo build --release
```

```bash
./target/release/kertweaker
```

It prints a link such as `http://127.0.0.1:7878/?token=...`. Open it (it opens
by itself when there is a desktop session), then:

1. **Start** - pick the platform at the top (it starts on the one you are
   running), check your machine is ready, pick a profile or open a `.kernel`
   file, choose the source and what to start from.
2. **Tweaks** - adjust anything. Each option shows exactly what it sets.
3. **Apps & packages** - pick the software this kernel should be ready for.
   Linux only; see [Apps & packages](#apps--packages).
4. **Review & build** - see the before/after diff, save a `.kernel` file, then
   build (Linux) or apply (Darwin).

![A real build in progress](docs/building.png)

Check a machine before you start:

```bash
./target/release/kertweaker doctor
```

```bash
./target/release/kertweaker doctor --platform darwin
```

On Linux it lists every build tool and prints the one command that installs
what is missing on Debian/Ubuntu, Fedora/RHEL or Arch. On Darwin it reports the
macOS and XNU versions, the SoC an arm64 build would target, whether System
Integrity Protection is on, and - separately - which of the three kinds of
change you can actually make right now and what is stopping the others.

## What you can tweak

### Linux

42 tweaks in ten groups, plus an "extra options" box for raw config lines:

| Group | Examples |
| --- | --- |
| Latency & scheduling | preemption model, timer frequency, tickless, autogroup |
| CPU & power | default frequency governor, CPU family, suspend/hibernate |
| Memory | transparent huge pages, MGLRU, zswap, zram, KSM |
| Storage & filesystems | I/O schedulers, filesystem sets, NFS/SMB |
| Networking | BBR, fq_codel/CAKE, WireGuard |
| Graphics & hardware | which GPU drivers to build, sound |
| Virtualisation & containers | KVM, virtio guest, container support, VFIO |
| Security & hardening | hardening levels, LSM, module signing, mitigations |
| Build size & speed | debug info, localmodconfig, LTO, compression, modules |
| Naming | version suffix |

Seven built-in profiles: `desktop`, `gaming`, `laptop`, `server`, `vm_guest`,
`fast_build` and `hardened`. The GUI suggests one for your machine.

### Darwin

40 tweaks in eight groups. Every one says which mechanism it uses and when the
change lands, because that difference matters more here than anything else:

| Group | Examples | Mostly |
| --- | --- | --- |
| Latency & scheduling | timer coalescing, server performance mode | `sysctl`, one boot-arg |
| Limits | open files, processes, System V shared memory, ptys | `sysctl` |
| Memory & compression | compressor mode, capping visible RAM or CPUs | `boot-args` |
| Networking | socket buffers, listen backlog, delayed ACK, ECN, forwarding | `sysctl` |
| Storage & I/O | background I/O throttling, core dumps | `sysctl` |
| Security | AMFI code-signing enforcement, kernel ASLR | `boot-args`, all **Risky** |
| Debugging & panics | verbose boot, keep symbols, panic detail, two-machine kdp | `boot-args` |
| XNU build options | kernel configuration, assertions, DTrace, kdp, sanitizers, allocator debugging, scheduler and filesystem features | `config/MASTER` |

Six built-in profiles. Two of them promise something specific and the test
suite enforces it: `mac_desktop` and `low_latency` touch **nothing but
sysctls**, so they need no reboot, no SIP change and no compiler. `mac_server`
and `mac_developer` add a boot-arg or two. `xnu_release` and `xnu_debug` only
touch build options, so they never change the running machine.

### On both

Options are marked **Caution** or **Risky** where they can cost you a bootable
or secure machine, and risky selections need an explicit confirmation. On
Darwin that covers everything that removes code-signing enforcement, kernel
ASLR, the MAC framework or jetsam.

## Apps & packages

**Linux only.** Picking an app works because Linux applications depend on
kernel configuration - Steam needs 32-bit program support, Docker needs its
cgroup options. There is no Darwin equivalent: XNU has no options a macOS
application needs turned on, so on the Darwin side this step does not exist and
`kertweaker apps --platform darwin` says so rather than offering a list that
would do nothing.

Applications are not part of a kernel and cannot be compiled into one. What a
kernel *can* do is carry the features an application depends on. So picking an
app does two things:

1. **Its kernel requirements are added to your config** and verified like any
   tweak. Steam gets 32-bit program support and gamepad drivers; Flatpak gets
   user namespaces, seccomp and FUSE; Docker gets its cgroup and netfilter
   options; Waydroid gets the Android binder driver.
2. **It goes on your install list.** After the build, kertweaker prints the
   command that installs everything with your package manager. It does not run
   it for you.

![Apps and the kernel options each one needs](docs/software.png)

Built in: Flatpak, Steam, Wine, Docker, Podman, QEMU/KVM + virt-manager,
Waydroid, OBS Studio, WireGuard tools, GIMP, VLC, Discord and gurt. Apps that
need nothing special from the kernel (GIMP, VLC, Discord, gurt) only join the
install list.

gurt, the gurt package manager, has no distribution package: it installs with
its own script from `gurtproject.org`. kertweaker has not vetted that script and
never runs it. The plan it prints fetches the script to a file and runs it as a
separate step, so you can read it first:

```bash
curl -fsSL https://gurtproject.org/install.sh -o gurt-install.sh
```

```bash
sh gurt-install.sh
```

![The install plan with gurt: fetch the script, then run it, with a note to read it first](docs/gurt.png)

Any other package name can be added too. kertweaker asks your package manager
whether each name exists: an app whose native package is not in your enabled
repositories falls back to its Flatpak, and a name nothing recognises is
reported and left out, so one typo cannot fail the whole install command.

## `.kernel` files

A `.kernel` file is a saved recipe: which platform, which version, what to start
from, the tweaks, extra options, software and build settings. It is readable
JSON, so it diffs well and can live in version control.

```json
{
  "format": "kertweaker.kernel",
  "version": 1,
  "platform": "linux",
  "name": "gaming-rig",
  "kernel": { "version": "6.12.1" },
  "tweaks": { "preempt": "full", "hz": "1000", "tcp_cc": "bbr" },
  "extra_options": ["CONFIG_USB_SERIAL=m"],
  "software": ["steam", "flatpak"],
  "packages": ["htop"],
  "build": { "output": "deb", "clang": false },
  "base": { "mode": "running" }
}
```

A Darwin recipe is the same shape. `kernel.version` is an XNU tag, the tweak
ids come from the Darwin catalog, `extra_options` lines carry their scope
prefix, and `build.machine` is the SoC an arm64 build targets:

```json
{
  "format": "kertweaker.kernel",
  "version": 1,
  "platform": "darwin",
  "name": "mac-server",
  "kernel": { "version": "xnu-10063.101.15" },
  "tweaks": { "file_limits": "very_high", "serverperfmode": "on", "dtrace": "on" },
  "extra_options": ["sysctl:kern.ipc.somaxconn=1024", "bootarg:keepsyms=1"],
  "software": [],
  "packages": [],
  "build": { "clang": false, "machine": "t8103" },
  "base": { "mode": "running" }
}
```

The `platform` field decides how every other field is read, so it is validated
first. A file without it is a Linux recipe - which is what every file written
before Darwin support existed is, and reading one as Darwin would turn all of
its tweaks into warnings. A Linux version in a Darwin recipe, a Linux tweak id,
a `CONFIG_` line in a Darwin `extra_options`, a `deb` output: each is dropped
with a warning saying why, rather than being quietly reinterpreted.

In the GUI: **Open a .kernel file** on the Start page, **Save .kernel file** on
the Review page. From a terminal:

```bash
kertweaker gaming-rig.kernel
```

```bash
kertweaker show gaming-rig.kernel
```

```bash
kertweaker build --file gaming-rig.kernel
```

```bash
kertweaker export -o gaming-rig.kernel --profile gaming --app steam --kernel 6.12.1
```

By default a recipe starts from whatever the building machine has - on Linux the
config of the running kernel, which keeps that machine's drivers; on Darwin the
sysctls and boot-args it currently has. Tick **Include the full starting
config** (or pass `--embed-config`) to store that starting point inside the
file, so it reproduces the same result anywhere.

Opening a file only fills in the form. Nothing is built, applied or installed
until you review it and press Build. Files are treated as untrusted: unknown
tweaks are dropped with a warning, versions, machine configs and package names
are validated, and a file cannot name a path on your disk to read.

## How it decides what you end up with

### Linux

kertweaker does not reimplement Kconfig's dependency solver. It:

1. Starts from a base config - by default the one your running kernel uses, so
   every driver your hardware needs is already on.
2. Optionally trims to the modules you have loaded (`make localmodconfig`).
3. Applies your tweaks, then what your software needs, then your extra options,
   the way the kernel's own `merge_config.sh` does. When a later layer
   overrides an earlier one, the Review page says so.
4. Runs `make olddefconfig` so kbuild resolves dependencies.
5. Compares the result with what you asked for and reports the differences:
   options that did not take effect, options built in rather than as modules,
   and why when it can tell (for example, module support being switched off).

![The before/after diff, attributed to each tweak](docs/review.png)

### Darwin

There is no `olddefconfig` here and nothing to ask about dependencies, so the
approach is the same in spirit but the verification is different per mechanism:

1. Reads what the machine has now (`sysctl -a`, `nvram boot-args`) and, if a
   source tree is involved, what its `config/MASTER*` files set.
2. Applies your tweaks and then your extra options, reporting every override
   exactly as the Linux side does.
3. Produces the commands that would apply the runtime part - one `sysctl -w`
   per key, so a refusal names itself rather than taking the rest down with it,
   and a single `nvram boot-args=...` with your changes **merged into** what is
   already there. Replacing `boot-args` wholesale is how people lose their
   serial-console or kdp settings.
4. Edits `config/MASTER` in place for the XNU options: a commented-out option
   is uncommented, a live one is commented out, and anything the tree does not
   mention is appended in a marked block. The originals are kept alongside as
   `.kertweaker-orig`, so a tree can always be put back.
5. Reports what came of each request, in three buckets rather than one:
   - **took effect** - the sysctl was read back and matches.
   - **did not stick** - read back and it does not. Usually the kernel clamped
     it (`kern.maxproc` is capped against available memory) or this release
     does not have that key. Those two are reported differently, because they
     mean different things.
   - **not in effect yet** - a boot-arg is in NVRAM and the running kernel knows
     nothing about it; an XNU option means nothing until you boot a kernel built
     from that tree. Calling these failures would be wrong, and calling them
     successes would be worse.

A missing XNU dependency shows up as a compile error, not as a warning here.
The Review page says so before you start, so a failure in a file you did not
touch is not a mystery.

## Command line

Everything the GUI does is scriptable:

```bash
kertweaker profiles
```

```bash
kertweaker tweaks --group latency
```

```bash
kertweaker apps
```

```bash
kertweaker fragment --profile desktop --set hz=300 --app steam
```

```bash
kertweaker build --kernel 6.12.1 --profile desktop --app flatpak --output deb
```

```bash
kertweaker build --tree ~/src/linux --base defconfig --set preempt=full --config-only
```

Every command takes `--platform darwin` (or the shorthand `--darwin`) to work
on the other side. A `.kernel` file names its own platform, so passing one with
`--file` is enough:

```bash
kertweaker doctor --darwin
```

```bash
kertweaker tweaks --darwin --group limits
```

```bash
kertweaker fragment --darwin --profile mac_developer
```

```bash
kertweaker build --darwin --profile mac_desktop --config-only
```

```bash
kertweaker build --darwin --profile mac_desktop --install
```

```bash
kertweaker build --darwin --profile xnu_debug --kernel 10063.101.15 --machine none
```

`kertweaker --help` lists every flag.

- `--config-only` works out and verifies the result without compiling or
  changing anything, which is the quick way to try a selection. On Darwin it is
  also how you see the commands a recipe would run without running them.
- `--install` means two different things, deliberately. On Linux it installs
  the built kernel image. On Darwin it runs the `sysctl` and `nvram` commands
  and reads every sysctl back - it never installs a kernel. Both need root, and
  without it kertweaker prints the commands for you to run instead.
- `--machine` is the SoC an XNU build targets. `none` on Intel; an arm64 build
  needs a real one such as `t8103`, and kertweaker refuses to guess, because
  the wrong SoC is a machine that does not boot. `doctor --darwin` reports the
  one the running kernel was built for.
- A Darwin recipe of nothing but sysctls and boot-args needs no `--tree` or
  `--kernel` at all. One with XNU build options does, and says so.

## Requirements

kertweaker itself needs Linux or macOS and Rust 1.74 or newer, and nothing else.

### To build Linux kernels

- `gcc`, `make`, `flex`, `bison`, `bc`, `openssl`, `tar`, `xz`, `gzip`, `kmod`,
  plus the libelf and ncurses headers. `kertweaker doctor` prints the exact
  install command for your distribution.
- `curl` or `wget` to download kernels from kernel.org. Not needed if you point
  it at a source tree you already have.
- For `.deb` output: `dpkg-dev`, `debhelper` and `rsync`. For `.rpm` output:
  `rpm-build`. kertweaker checks before it starts and tells you what is missing.
- Optional, depending on what you select: `pahole` (BTF), `clang` + `lld`
  (LTO), `zstd`/`lz4` (compression), GCC plugin headers (stack-leak clearing
  and struct randomisation on kernels before 6.17).

Disk and time: a full build uses 2-30 GiB depending mostly on debug info. The
*Fastest possible build* profile is the quickest way to a first kernel.

### To change Darwin tunables

Nothing but macOS. `sysctl` and `nvram` ship with the system, and the commands
kertweaker prints need `sudo`. `boot-args` additionally need System Integrity
Protection off, which is done from Recovery (`csrutil disable`) and is not
something kertweaker can or should do for you - it lowers the machine's
security for everything, not just this. `doctor --darwin` says plainly whether
each kind of change is possible right now, and what is stopping it if not.

### To build XNU

- Xcode, not just the command line tools: the build links against
  `ctfconvert`, which comes from Apple's separate `dtrace` project and is built
  with `xcodebuild`.
- The `AvailabilityVersions` and `dtrace` projects from
  [apple-oss-distributions](https://github.com/apple-oss-distributions),
  checked out next to the XNU tree. kertweaker builds them first when it finds
  them and says so up front when it does not, rather than letting the build
  fail at the link step with nothing to go on.
- Be aware that XNU does not always build against the public SDK. Apple's own
  builds use an internal SDK that is not part of Xcode, and some
  configurations - KASAN variants in particular - want it. The release
  configuration is the one most likely to work, which is why `xnu_release` is
  the profile to try first.

Disk and time: around 10-15 GiB. kertweaker does not build in the tree; XNU
insists on separate object, symbol and destination roots, and kertweaker puts
them under its workdir.

## Installing what you built

kertweaker shows these for you with a copy button; they are listed here so you
know what to expect.

### Linux

Debian packages (recommended on Debian/Ubuntu - it removes cleanly too):

```bash
sudo dpkg -i linux-image-*.deb linux-headers-*.deb
```

Plain image, run from the source tree:

```bash
sudo make modules_install
```

```bash
sudo make install
```

Keep your current kernel installed. If the new one misbehaves, pick the old one
from the boot menu.

**Secure Boot:** a kernel you build yourself is unsigned. With Secure Boot on,
the firmware refuses it unless you sign it with an enrolled key (MOK) or turn
Secure Boot off. `kertweaker doctor` and the GUI both warn when it is on.

### Darwin

Applying a *tunable* is easy and reversible: `sudo sysctl -w ...` takes effect
at once and is gone at the next boot. To keep it, put the same `name=value`
lines in `/etc/sysctl.conf`, which macOS reads at boot and which does not exist
by default; kertweaker shows you the exact lines. A boot-arg takes effect at
the next boot and needs SIP off.

Installing a *kernel* is a different matter, and kertweaker will not do it:

- A kernel you built is unsigned, and macOS will not boot one unless the
  machine's security settings allow it.
- **On an Intel Mac with SIP off**, it means copying the image into
  `/System/Library/Kernels` and rebuilding the boot caches with
  `kmutil install --volume-root / --update-all`. kertweaker prints both
  commands, and you can hold Option at boot to pick another volume if the new
  kernel fails.
- **On Apple silicon**, it means setting the volume's security policy to
  Permissive Security from Recovery and then pointing the boot object at your
  kernel with `kmutil configure-boot`. kertweaker deliberately does not give a
  copy-and-go command for this: get it wrong and the machine does not boot, and
  recovering means a DFU restore.

So the realistic use of the XNU side is building and reading a kernel - working
on XNU, checking that a `config/MASTER` change compiles, producing a
development or KASAN kernel for a machine you can afford to lose - rather than
replacing the kernel on a Mac you depend on.

## Security

The GUI can start builds and change kernel settings, so access to it is
restricted:

- It listens on `127.0.0.1` only.
- Every run generates a random access token. The printed link carries it once;
  it is exchanged for an `HttpOnly`, `SameSite=Strict` cookie and never
  embedded in a page.
- The `Host` header is checked, which defeats DNS rebinding, and cross-origin
  POSTs are refused.
- Kernel versions, XNU tags, machine configs, sysctl names, boot-arg tokens,
  XNU option names, package names and saved names are all validated before they
  reach a command line or a file name. Commands are run without a shell, and a
  value that is not a plain token is refused rather than quoted.
- `.kernel` files are parsed as untrusted input, and package install commands
  are only ever shown, never run.

Run it as your normal user. Only the final install steps - and, on Darwin, the
`sysctl` and `nvram` commands - need root, and you run those yourself unless
you explicitly ask kertweaker to.

Stopping kertweaker stops the build: the whole `make` process tree is torn down
whether you press Cancel, hit Ctrl+C, or the program is killed. That applies to
an XNU build too, which runs under the same watchdog.

## Where things are kept

`~/.local/share/kertweaker` by default (`--workdir` or `KERTWEAKER_HOME` to
change it): downloaded tarballs, extracted sources, the config or tunables
fragment from every run, full build logs, XNU object/symbol/destination roots,
and the kernels you chose to keep.

An XNU tree kertweaker edits keeps its own originals beside the edited files, as
`config/MASTER.kertweaker-orig` and friends, so the tree can be put back
whatever happens to the workdir.

## How the code is laid out

| | Linux | Darwin | Shared |
| --- | --- | --- | --- |
| Config language | `kconfig.rs` | `darwin/tunables.rs` | - |
| Catalog | `catalog.rs` | `darwin/catalog.rs` | the `Tweak`/`Opt` model and the resolver in `catalog.rs` |
| Host facts | `system.rs` | `darwin/system.rs` | tool probing, workdir, disk |
| Source | `sources.rs` | `darwin/xnu.rs` | downloading and unpacking |
| Build engine | `build.rs` | `darwin/build.rs` | the job runner, stages, log streaming and process-group teardown in `build.rs` |

`platform.rs` holds the `Platform` enum and the one rule that applies to both:
a kernel is only buildable on its own platform.

The resolver is shared on purpose. Catalog-order precedence, every override
reported as a conflict, risk rolled up, notes attributed to the option that
raised them - none of that depends on whether a key is a `CONFIG_` symbol or a
sysctl, so `catalog::resolve_in` takes the catalog and the fragment parser as
arguments and each platform supplies its own.

## Development

```bash
cargo test
```

The suite needs no kernel tree, no Mac and no network, and finishes in a few
seconds. It covers:

- An end-to-end run of the Linux build pipeline against a stub kbuild
  (`tests/build_pipeline.rs`).
- The Darwin XNU half for real against a stub tree - parse `config/MASTER`,
  edit it, read it back, put it back (`tests/darwin_pipeline.rs`). This is all
  file manipulation, so it runs anywhere.
- The Darwin runtime half through its parsers and command builders, from
  captured `sysctl -a` and `nvram` output. What cannot be faked off a Mac is
  reading and writing a live kernel, so what is tested there is that it refuses
  to try, clearly, and leaves the tree alone when it does.
- Catalog integrity on both sides: every profile resolves cleanly, no two
  tweaks fight over a symbol, renamed symbols are declared as aliases, every
  Caution or Risky option explains itself, and - on Darwin - no option asks to
  leave a sysctl "unmanaged", which would be a silent no-op.

The catalogs are in `src/catalog.rs` (Linux), `src/software.rs` (apps) and
`src/darwin/catalog.rs`. Before adding an option, confirm it against something
real rather than from documentation:

```bash
kertweaker build --tree /path/to/linux --base defconfig --set TWEAK=OPTION --config-only
```

```bash
kertweaker build --tree /path/to/linux --base defconfig --app APP --config-only
```

```bash
kertweaker build --darwin --set TWEAK=OPTION --config-only
```

```bash
kertweaker build --darwin --tree /path/to/xnu --set TWEAK=OPTION --config-only
```

If verification reports the option did not stick: on Linux it is missing a
dependency; on Darwin the sysctl is either read-only, clamped, or not present on
that release, and the report says which.

## License

MIT
