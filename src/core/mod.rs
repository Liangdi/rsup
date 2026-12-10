//! Reading and changing the local Rust installation.
//!
//! Everything here is independent of the UI and blocks on subprocesses and the file system, so
//! it belongs on a background thread. Most of it only reports; what changes the installation
//! says so in its documentation.

pub mod config_toml;
pub mod crate_updates;
pub mod crates_meta;
pub mod env;
pub mod process;
pub mod project;
pub mod recent;
pub mod registry;
pub mod toolchain;

use crate::tr;
use std::path::{Path, PathBuf};

pub use config_toml::{CargoConfig, Choice, RegistrySource, Written};
pub use crate_updates::{CrateUpdate, CrateUpdates};
pub use crates_meta::{CrateSource, InstalledCrate};
pub use env::Dir;
pub use project::{Cargo, Dependency, DependencyUpdate, DependencyUpdates, Project, ToolchainUse};
pub use recent::Recent;
pub use registry::{Credentials, Registry, Token};
pub use toolchain::{Toolchain, ToolchainDetails, ToolchainSet, Update};

/// Everything the read-only views show, taken at one moment.
///
/// Each part carries its own failure, so one that cannot be read does not hide the others.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub paths: env::RustPaths,
    /// Where rustup was looked for: `$CARGO_HOME/bin/rustup`, else on the `PATH`.
    pub rustup_program: PathBuf,
    /// `None` when rustup cannot be found or run.
    pub rustup: Option<env::Version>,
    /// The default toolchain's host, e.g. `aarch64-apple-darwin`; `None` without a toolchain.
    pub host_triple: Option<String>,
    pub toolchains: Result<ToolchainSet, String>,
    pub crates: Result<Vec<InstalledCrate>, String>,
    /// `Ok(None)`: neither `config.toml` nor the legacy `config` exists.
    pub config: Result<Option<CargoConfig>, String>,
    /// The file that holds the tokens of the registries. `Ok(None)`: neither `credentials.toml`
    /// nor the legacy `credentials` exists.
    pub credentials: Result<Option<Credentials>, String>,
}

impl Snapshot {
    /// Collects a snapshot of the installation the process is configured for.
    pub fn load() -> Self {
        let paths = env::RustPaths::detect();
        let rustup_program = env::rustup_program(&paths.cargo_home.path);
        let rustup = env::rustup_version(&rustup_program);

        let toolchains = rustup
            .as_ref()
            .ok_or_else(|| tr!("core.rustup.missing"))
            .and_then(|_| load_toolchains(&paths, &rustup_program));
        let host_triple = toolchain_host(&toolchains);

        Self {
            rustup_program,
            rustup,
            host_triple,
            toolchains,
            crates: crates_meta::load(&paths.cargo_home.path).map_err(|error| error.to_string()),
            config: config_toml::load(&paths.cargo_home.path).map_err(|error| error.to_string()),
            credentials: registry::load(&paths.cargo_home.path).map_err(|error| error.to_string()),
            paths,
        }
    }

    /// The registries that can be logged in to, and the token saved for each.
    pub fn registries(&self) -> Vec<Registry> {
        registry::registries(
            self.credentials
                .as_ref()
                .ok()
                .and_then(|file| file.as_ref())
                .and_then(Credentials::table)
                .as_ref(),
            self.config
                .as_ref()
                .ok()
                .and_then(|file| file.as_ref())
                .and_then(CargoConfig::table)
                .as_ref(),
        )
    }

    /// rustup, wherever it was found.
    pub fn rustup(&self) -> toolchain::Rustup {
        toolchain::Rustup {
            program: self.rustup_program.clone(),
        }
    }

    /// The `cargo` of the default toolchain, which works without rustup's proxies; `None` when no
    /// toolchain has one.
    pub fn cargo(&self) -> Option<PathBuf> {
        let toolchain = self.toolchains.as_ref().ok()?.primary()?;
        let cargo = toolchain
            .path
            .join("bin")
            .join(process::executable("cargo"));
        cargo.is_file().then_some(cargo)
    }

    /// Why there is no cargo to do what `cannot` names, e.g. `state.cannot.read_project`: there is
    /// no rustup,
    /// no toolchain is installed, or none that is has a cargo.
    pub fn no_cargo(&self, cannot: &str) -> String {
        if self.rustup.is_none() {
            return tr!("core.no_cargo.rustup", cannot = tr!(cannot));
        }
        let installed =
            matches!(&self.toolchains, Ok(toolchains) if !toolchains.toolchains.is_empty());
        if !installed {
            return tr!("core.no_cargo.toolchain", cannot = tr!(cannot));
        }
        tr!("core.no_cargo.cargo", cannot = tr!(cannot))
    }
}

/// rustup creates `RUSTUP_HOME` when it is asked about a directory that does not exist, so an
/// installation without one is reported from here instead of being queried.
fn load_toolchains(paths: &env::RustPaths, rustup_program: &Path) -> Result<ToolchainSet, String> {
    if !paths.rustup_home.path.is_dir() {
        return Err(tr!("core.rustup_home.missing"));
    }
    toolchain::Rustup {
        program: rustup_program.to_path_buf(),
    }
    .toolchains()
    .map_err(|error| error.to_string())
}

fn toolchain_host(toolchains: &Result<ToolchainSet, String>) -> Option<String> {
    toolchains
        .as_ref()
        .ok()?
        .primary()?
        .compiler
        .as_ref()
        .map(|compiler| compiler.host.clone())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn cargo_is_the_default_toolchain_s_and_only_once_it_exists() {
        let toolchain = |path: PathBuf| Toolchain {
            name: "stable".into(),
            path,
            compiler: None,
            is_default: true,
            overrides: vec![],
        };
        let snapshot = |toolchains: Vec<Toolchain>| Snapshot {
            paths: env::RustPaths::resolve(None, None, None),
            rustup_program: PathBuf::new(),
            rustup: None,
            host_triple: None,
            toolchains: Ok(ToolchainSet { toolchains }),
            crates: Ok(Vec::new()),
            config: Ok(None),
            credentials: Ok(None),
        };

        assert_eq!(snapshot(Vec::new()).cargo(), None);
        assert_eq!(
            snapshot(vec![toolchain(PathBuf::from(
                "/nonexistent/rsup-toolchain"
            ))])
            .cargo(),
            None
        );

        let root = std::env::temp_dir().join(format!("rsup-cargo-program-{}", std::process::id()));
        let cargo = root.join("bin").join(process::executable("cargo"));
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(&cargo, "").unwrap();
        assert_eq!(snapshot(vec![toolchain(root.clone())]).cargo(), Some(cargo));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn without_a_rustup_home_nothing_is_asked_of_rustup() {
        // The program does not exist, so reaching it would fail the test instead of passing it.
        let paths = env::RustPaths::resolve(None, None, None);

        let error = load_toolchains(&paths, Path::new("/nonexistent/rsup-no-rustup")).unwrap_err();

        assert!(error.contains("RUSTUP_HOME"));
    }

    #[test]
    fn a_rustup_that_cannot_be_run_has_no_version() {
        assert_eq!(
            env::rustup_version(Path::new("/nonexistent/rsup-no-rustup")),
            None
        );
    }

    #[test]
    fn without_a_cargo_what_is_missing_is_named() {
        let without_toolchains = || ToolchainSet {
            toolchains: Vec::new(),
        };
        let snapshot = |rustup: Option<&str>, toolchains| Snapshot {
            paths: env::RustPaths::resolve(None, None, None),
            rustup_program: PathBuf::new(),
            rustup: rustup.and_then(env::parse_version_line),
            host_triple: None,
            toolchains,
            crates: Ok(Vec::new()),
            config: Ok(None),
            credentials: Ok(None),
        };

        // A machine without rustup is told how to get it, and so is one with rustup but no
        // toolchain, whether rustup says so or cannot be asked.
        assert_eq!(
            snapshot(None, Err("找不到可用的 rustup".into())).no_cargo("state.cannot.read_project"),
            "找不到可用的 rustup，无法读取项目。先按“概览”页的命令安装 rustup，再点右上角的按钮刷新"
        );
        let no_toolchain = "还没有安装 Rust 工具链，无法读取项目。先在“工具链”页安装一个";
        assert_eq!(
            snapshot(
                Some("rustup 1.29.3 (unknown 2026-11-02)"),
                Err("RUSTUP_HOME 目录不存在，rustup 尚未初始化".into())
            )
            .no_cargo("state.cannot.read_project"),
            no_toolchain
        );
        assert_eq!(
            snapshot(
                Some("rustup 1.29.3 (unknown 2026-11-02)"),
                Ok(without_toolchains())
            )
            .no_cargo("state.cannot.read_project"),
            no_toolchain
        );

        // Toolchains that are there but have no cargo say that.
        let with_toolchain = ToolchainSet {
            toolchains: vec![Toolchain {
                name: "stable".into(),
                path: PathBuf::from("/nonexistent/rsup-toolchain"),
                compiler: None,
                is_default: true,
                overrides: vec![],
            }],
        };
        assert_eq!(
            snapshot(
                Some("rustup 1.29.3 (unknown 2026-11-02)"),
                Ok(with_toolchain)
            )
            .no_cargo("state.cannot.update_crates"),
            "没有找到 cargo：已安装的工具链都不带 cargo，无法更新全局包"
        );
    }

    #[test]
    fn the_host_comes_from_the_primary_toolchain_s_compiler() {
        let with_compiler = |host: Option<&str>| {
            Ok(ToolchainSet {
                toolchains: vec![Toolchain {
                    name: "stable".into(),
                    path: PathBuf::new(),
                    compiler: host.map(|host| env::Compiler {
                        version: env::Version {
                            release: "1.100.0".into(),
                            short_hash: None,
                            commit_date: None,
                        },
                        host: host.to_string(),
                    }),
                    is_default: true,
                    overrides: vec![],
                }],
            })
        };

        assert_eq!(
            toolchain_host(&with_compiler(Some("aarch64-apple-darwin"))).as_deref(),
            Some("aarch64-apple-darwin")
        );
        assert_eq!(toolchain_host(&with_compiler(None)), None);
        assert_eq!(toolchain_host(&Err("nope".into())), None);
    }
}
