//! kertweaker: pick kernel options in a GUI, then build or apply them on the
//! machine you are sitting at.
//!
//! Two platforms, which are not variations on a theme. On **Linux** every
//! tweak is a compile-time Kconfig decision, and the only way to get one is to
//! build a kernel. On **Darwin** most of the useful knobs are runtime state -
//! `sysctl` values and the NVRAM `boot-args` string - and the compile-time
//! ones live in XNU's BSD-style `config/MASTER*` files with no dependency
//! solver to ask. So each platform gets its own config language
//! ([`kconfig`] / [`darwin::tunables`]), its own catalog, and its own build
//! engine; what they share is the tweak model, the resolver, `.kernel` files,
//! the job runner and the GUI. [`platform`] holds the distinction.
//!
//! The crate is deliberately dependency-free. Anything that genuinely needs a
//! big implementation is delegated to a tool the build already requires:
//! `make` for kbuild and for XNU, `tar` for archives, `gzip` for
//! `/proc/config.gz`, `sysctl` and `nvram` for Darwin's runtime state, and
//! `curl`/`wget` for downloads.

pub mod api;
pub mod build;
pub mod catalog;
pub mod darwin;
pub mod http;
pub mod json;
pub mod kconfig;
pub mod platform;
pub mod recipe;
pub mod software;
pub mod sources;
pub mod system;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
