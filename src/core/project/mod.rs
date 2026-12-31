//! A Cargo project that is open: the toolchain it is built with, what its packages depend on, and
//! what its lock file holds.
//!
//! Reading a project leaves it as it is. Cargo is asked with `--no-deps` and `--locked`, so a
//! project without a lock file, or with one its manifests moved past, is reported rather than
//! written: the commands that update dependencies are the only ones that change its files.

pub mod lockfile;
pub mod manifest;
pub mod metadata;
pub mod tree;
pub mod updates;

use std::{
    cmp::Ordering,
    path::{Path, PathBuf},
    time::Duration,
};

use crate::tr;
use semver::Version;
use toml::Value;
use url::Url;

use super::{
    Snapshot, Toolchain, ToolchainSet, crate_updates,
    process::{self, Invocation},
};
pub use lockfile::LockFile;
pub use metadata::Package;
pub use tree::Tree;
pub use updates::{DependencyUpdate, DependencyUpdates};

/// How long `cargo metadata` may take: it reads the manifests of the workspace and nothing else.
const TIMEOUT: Duration = Duration::from_secs(15);

/// How a package uses one of its dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// To build, or to run.
    Normal,
    /// To build its build script.
    Build,
    /// To develop, to test or to document it.
    Dev,
}

impl Kind {
    pub fn label(self) -> String {
        match self {
            Self::Normal => tr!("core.kind.normal"),
            Self::Build => tr!("core.kind.build"),
            Self::Dev => tr!("core.kind.dev"),
        }
    }
}

/// Where a dependency comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// crates.io, whichever index the configuration puts in its place.
    CratesIo,
    /// Another registry, by the source cargo names it: `sparse+…` where its index can be asked.
    Registry { source: String },
    /// A git repository.
    Git(String),
    /// A local directory.
    Path,
}

impl Origin {
    /// What it is called in a list: `crates.io`, `git`, `path`, or the registry's host.
    pub fn label(&self) -> String {
        match self {
            Self::CratesIo => "crates.io".to_string(),
            Self::Registry { source } => {
                let address = source
                    .split_once('+')
                    .map_or(source.as_str(), |(_, address)| address);
                Url::parse(address)
                    .ok()
                    .and_then(|url| url.host_str().map(str::to_string))
                    .unwrap_or_else(|| address.to_string())
            }
            Self::Git(_) => "git".to_string(),
            Self::Path => "path".to_string(),
        }
    }

    /// Where it lives, beyond what it is called: a repository, or a registry's address.
    pub fn location(&self) -> Option<String> {
        match self {
            Self::CratesIo | Self::Path => None,
            Self::Registry { source } | Self::Git(source) => Some(source.clone()),
        }
    }
}

/// One dependency of the project, asked for under one requirement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub name: String,
    /// What the manifest asks for, as cargo spells it: `^1.0`, `*`.
    pub requirement: String,
    /// The ways it is used, each once.
    pub kinds: Vec<Kind>,
    pub origin: Origin,
    /// The names of the packages that depend on it, each once.
    pub members: Vec<String>,
    /// The version the lock file holds for it; `None` when it holds none.
    pub locked: Option<String>,
}

impl Dependency {
    /// A name for this row that tells it from another row of the same crate: a workspace can ask
    /// for one crate in several ways, and each way has a row of its own.
    pub fn id(&self) -> String {
        format!("{} {} {:?}", self.name, self.requirement, self.origin)
    }

    /// Whether `chosen` picks this row: by its whole identity, or by its name when `alone` says
    /// no other row carries that name.
    pub fn picked(&self, chosen: &[String], alone: bool) -> bool {
        let id = self.id();
        chosen
            .iter()
            .any(|name| *name == id || (alone && *name == self.name))
    }
}

/// Which resolver cargo resolves the workspace's dependencies with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Resolver {
    One,
    Two,
    Three,
}

impl Resolver {
    /// Whether cargo keeps to the `rust-version` of the workspace's packages when it picks a
    /// version. The third resolver does; the second, which the 2021 edition brings with it, does
    /// not, however a release says what rustc it needs.
    pub fn keeps_msrv(self) -> bool {
        self >= Self::Three
    }
}

/// An open project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    /// The directory that was opened, which holds the `Cargo.toml` the project was found by.
    pub root: PathBuf,
    /// The directory of the workspace's own `Cargo.toml`: `root`, or one above it.
    pub workspace_root: PathBuf,
    /// The package whose manifest was opened; `None` when it only defines a workspace.
    pub package: Option<Package>,
    /// Every package of the workspace, whose dependencies are the project's.
    pub members: Vec<Package>,
    /// What the members depend on directly, by name: one entry for each way a dependency is asked
    /// for.
    pub dependencies: Vec<Dependency>,
    /// The workspace's lock file, once it has one.
    pub lock: Option<LockFile>,
    /// The oldest rustc the members say they build with, of those that say.
    pub msrv: Option<Version>,
    /// Which resolver cargo uses for the workspace.
    pub resolver: Resolver,
}

impl Project {
    /// Reads the project in `root` with the toolchain's `cargo`.
    pub fn load(root: &Path, cargo: &Cargo) -> Result<Self, String> {
        let invocation = cargo.invocation(metadata::ARGS).in_directory(root);
        let output =
            process::run_within(&invocation, TIMEOUT).map_err(|error| error.to_string())?;
        if !output.success {
            return Err(failure(&output.stderr));
        }
        Self::read(root, &output.stdout)
    }

    /// The project in `root` as cargo's answer to [`metadata::ARGS`] describes it.
    pub fn read(root: &Path, output: &str) -> Result<Self, String> {
        let workspace = metadata::parse(output)?;
        let lockfile = workspace.root.join("Cargo.lock");
        let lock = if lockfile.is_file() {
            Some(LockFile::read(&lockfile)?)
        } else {
            None
        };
        // Every package of the workspace is the project's, whatever manifest was opened: the
        // dependencies of a crate under `crates/` are as much the project's as the root package's.
        let root_manifest = workspace.root.join("Cargo.toml");
        let package = workspace
            .packages
            .iter()
            .find(|member| member.package.manifest == root_manifest);
        let members: Vec<metadata::Member> = workspace.packages.clone();
        Ok(Self {
            package: package.map(|member| member.package.clone()),
            dependencies: merged(&members, lock.as_ref()),
            msrv: oldest_supported(&members),
            resolver: resolver_of(&workspace.root, &members),
            root: root.to_path_buf(),
            workspace_root: workspace.root,
            members: members.into_iter().map(|member| member.package).collect(),
            lock,
        })
    }

    /// Every version of `dependency` the lock file holds for the packages that depend on it,
    /// oldest first.
    pub fn locked_versions(&self, dependency: &Dependency) -> Vec<String> {
        let mut versions: Vec<String> = self
            .members
            .iter()
            .filter(|member| dependency.members.contains(&member.name))
            .flat_map(|member| {
                self.lock
                    .as_ref()
                    .map(|lock| lock.locked_all(&member.name, &member.version, dependency))
                    .unwrap_or_default()
            })
            .collect();
        versions.sort_by(|a, b| newer_first(a, b).unwrap_or(Ordering::Equal));
        versions.dedup();
        versions
    }

    /// The tree of the project, with or without what the packages are developed with.
    pub fn tree(&self, cargo: &Cargo, with_dev: bool) -> Result<Tree, String> {
        tree::read(cargo, &self.root, with_dev)
    }
}

/// What the members depend on, each dependency once per requirement, with the packages that
/// depend on it and the version the lock file holds for it.
fn merged(members: &[metadata::Member], lock: Option<&LockFile>) -> Vec<Dependency> {
    let mut dependencies: Vec<Dependency> = Vec::new();
    for member in members {
        for written in &member.dependencies {
            let row = match dependencies.iter_mut().find(|row| {
                row.name == written.name
                    && row.requirement == written.requirement
                    && row.origin == written.origin
            }) {
                Some(row) => row,
                None => {
                    dependencies.push(written.clone());
                    dependencies.last_mut().expect("just pushed")
                }
            };
            row.kinds.extend(written.kinds.iter().copied());
            row.kinds.sort_unstable();
            row.kinds.dedup();
            if !row.members.contains(&member.package.name) {
                row.members.push(member.package.name.clone());
            }
            let locked = lock
                .and_then(|lock| lock.locked(&member.package.name, &member.package.version, row));
            // Members asking for the same thing share a version, as a rule; where they do not,
            // the newest is what an update starts from.
            if let Some(locked) = locked
                && row
                    .locked
                    .as_ref()
                    .is_none_or(|held| newer_first(&locked, held) == Some(Ordering::Greater))
            {
                row.locked = Some(locked);
            }
        }
    }
    dependencies.sort_by(|a, b| a.name.cmp(&b.name).then(a.requirement.cmp(&b.requirement)));
    dependencies
}

/// The resolver the workspace is under: the one its manifest writes down, in `[workspace]` or in
/// `[package]`, and otherwise the one the edition of its packages brings: the 2024 edition the
/// third, the 2021 one the second. The third is the one that keeps to the packages' `rust-version`.
fn resolver_of(root: &Path, members: &[metadata::Member]) -> Resolver {
    let written = std::fs::read_to_string(root.join("Cargo.toml"))
        .ok()
        .and_then(|text| toml::from_str::<toml::Table>(&text).ok())
        .and_then(|doc| {
            let workspace = doc
                .get("workspace")
                .and_then(|workspace| workspace.get("resolver"));
            let package = doc
                .get("package")
                .and_then(|package| package.get("resolver"));
            workspace
                .or(package)
                .and_then(toml::Value::as_str)
                .map(str::to_string)
        });
    if let Some(written) = written {
        return match written.as_str() {
            "3" => Resolver::Three,
            "2" => Resolver::Two,
            _ => Resolver::One,
        };
    }
    match members
        .iter()
        .map(|member| member.package.edition.as_str())
        .max()
    {
        Some("2024") => Resolver::Three,
        Some("2021") => Resolver::Two,
        _ => Resolver::One,
    }
}

/// The oldest rustc the members say they build with: the lowest of those that say. A member that
/// says nothing is left out, so that one silent crate does not take the version of them all away.
fn oldest_supported(members: &[metadata::Member]) -> Option<Version> {
    members
        .iter()
        .filter_map(|member| member.package.rust_version.as_deref())
        .filter_map(crate_updates::rust_version)
        .min()
}

/// Whether `a` is newer than `b`, as versions go; `None` when either is not a version.
fn newer_first(a: &str, b: &str) -> Option<Ordering> {
    Some(
        Version::parse(a)
            .ok()?
            .cmp_precedence(&Version::parse(b).ok()?),
    )
}

/// The `cargo` of a toolchain, with the rustc it is to run.
///
/// Run by its path, cargo still looks for `rustc` on the `PATH`, which is rustup's proxy: that
/// goes by the directory again, and asked for a toolchain that is not installed it starts
/// downloading it. So cargo is told which rustc to run: the one beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cargo {
    pub program: PathBuf,
    /// `None` when the toolchain has no rustc of its own.
    pub rustc: Option<PathBuf>,
}

impl Cargo {
    /// The command that runs this cargo with `args`.
    pub fn invocation(&self, args: &[&str]) -> Invocation {
        let mut invocation = Invocation::new(&self.program, args);
        if let Some(rustc) = &self.rustc {
            invocation = invocation.with_env("RUSTC", rustc);
        }
        invocation
    }
}

/// The toolchain a project is built with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolchainUse {
    /// Its rustup name, e.g. `stable-aarch64-apple-darwin`.
    pub name: String,
    /// What it is called without the host it is for: `stable` in `stable-aarch64-apple-darwin`.
    pub channel: String,
    /// The rustc it holds, e.g. `1.100.0`.
    pub rustc: Option<String>,
    /// The `rust-toolchain` file that chooses it, when one does.
    pub chosen_by: Option<PathBuf>,
    /// Whether it is installed; when it is not, cargo is the default toolchain's.
    pub installed: bool,
    /// `None` when no installed toolchain has a cargo.
    pub cargo: Option<Cargo>,
}

/// The toolchain a project in `root` is built with, by the rules rustup applies: what the nearest
/// `rust-toolchain` file names, else the override of the directory nearest it, else the default.
///
/// rustup itself is not asked: asked about a toolchain that is not installed, it starts
/// downloading it.
pub fn toolchain_of(root: &Path, snapshot: &Snapshot) -> ToolchainUse {
    let chosen = std::env::var("RUSTUP_TOOLCHAIN")
        .ok()
        .filter(|name| !name.is_empty());
    toolchain_of_with(root, snapshot, chosen.as_deref())
}

/// The same, with `RUSTUP_TOOLCHAIN` given as `env`: rustup lets it stand before both an
/// override of the directory and a toolchain file.
fn toolchain_of_with(root: &Path, snapshot: &Snapshot, env: Option<&str>) -> ToolchainUse {
    let toolchains = snapshot.toolchains.as_ref().ok();
    let by_name = |name: &str| toolchains.and_then(|toolchains| toolchains.get(name));
    // A channel goes without the host in its name, where rustup adds it.
    let by_channel = |channel: &str| {
        snapshot
            .host_triple
            .as_deref()
            .and_then(|host| by_name(&format!("{channel}-{host}")))
            .or_else(|| by_name(channel))
    };
    let (mut name, mut chosen_by) = (None, None);
    let mut toolchain = match env {
        Some(channel) => {
            name = Some(channel.to_string());
            by_channel(channel)
        }
        None => match pinned_channel(root) {
            Some((channel, file)) => {
                let toolchain = by_channel(&channel);
                name = Some(channel);
                chosen_by = Some(file);
                toolchain
            }
            None => toolchains.and_then(|toolchains| {
                // rustup records the directories of its overrides as real paths, so a project
                // reached through a symlink (or `/tmp` on macOS) has to be resolved first, or a
                // prefix that does cover it is not seen to.
                let real = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
                toolchains
                    .toolchains
                    .iter()
                    .filter_map(|toolchain| {
                        let nearest = toolchain
                            .overrides
                            .iter()
                            .filter_map(|dir| {
                                let dir =
                                    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone());
                                real.starts_with(&dir).then_some(dir.as_os_str().len())
                            })
                            .max()?;
                        Some((nearest, toolchain))
                    })
                    // The override of the directory nearest the project is the one that counts.
                    .max_by_key(|(nearest, _)| *nearest)
                    .map(|(_, toolchain)| toolchain)
            }),
        },
    };
    // Only a toolchain file naming one that is not installed leaves the project without the
    // toolchain it asks for; then the default one is taken.
    let not_installed = name.is_some() && toolchain.is_none();
    toolchain = toolchain.or_else(|| toolchains.and_then(ToolchainSet::primary));
    let installed = toolchain.is_some() && !not_installed;
    let name = name.unwrap_or_else(|| {
        toolchain
            .map(|toolchain| toolchain.name.clone())
            .unwrap_or_default()
    });
    // A channel goes without the host in its name, where rustup adds it to an installed one.
    let host = snapshot
        .host_triple
        .as_deref()
        .map(|host| format!("-{host}"));
    let channel = host
        .as_deref()
        .and_then(|host| name.strip_suffix(host))
        .unwrap_or(&name)
        .to_string();
    ToolchainUse {
        name,
        channel,
        rustc: toolchain
            .and_then(|toolchain| toolchain.compiler.as_ref())
            .map(|compiler| compiler.version.release.clone()),
        chosen_by,
        installed,
        cargo: toolchain.and_then(cargo_of),
    }
}

/// The `cargo` of an installed toolchain, which works without rustup's proxies; `None` when the
/// toolchain has none.
fn cargo_of(toolchain: &Toolchain) -> Option<Cargo> {
    let bin = toolchain.path.join("bin");
    let program = bin.join(process::executable("cargo"));
    if !program.is_file() {
        return None;
    }
    let rustc = bin.join(process::executable("rustc"));
    Some(Cargo {
        program,
        rustc: rustc.is_file().then_some(rustc),
    })
}

/// The channel the nearest `rust-toolchain` file from `dir` up names, and that file.
pub fn pinned_channel(dir: &Path) -> Option<(String, PathBuf)> {
    let mut at = Some(dir);
    while let Some(dir) = at {
        for name in ["rust-toolchain.toml", "rust-toolchain"] {
            let file = dir.join(name);
            let Ok(content) = std::fs::read_to_string(&file) else {
                continue;
            };
            // A file rustup cannot make out is passed over, as rustup passes over it.
            let channel = if name == "rust-toolchain.toml" {
                let Ok(file) = content.parse::<toml::Table>() else {
                    continue;
                };
                let Some(channel) = file
                    .get("toolchain")
                    .and_then(|table| table.get("channel"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                Some(channel.to_string())
            } else {
                content.lines().next().map(str::trim).map(str::to_string)
            };
            if let Some(channel) = channel.filter(|channel| !channel.is_empty()) {
                return Some((channel, file));
            }
        }
        at = dir.parent();
    }
    None
}

/// What was read of an open project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    pub project: Result<Project, String>,
    pub toolchain: ToolchainUse,
}

/// Reads the project in `root`, as the installation in `snapshot` builds it.
pub fn describe(root: &Path, snapshot: &Snapshot) -> Info {
    let toolchain = toolchain_of(root, snapshot);
    let project = match &toolchain.cargo {
        Some(cargo) => Project::load(root, cargo),
        None => Err(snapshot.no_cargo("state.cannot.read_project")),
    };
    Info { project, toolchain }
}

/// The Cargo configuration a project is built with: the installation's own, under whatever
/// `.cargo/config.toml` (or the older `.cargo/config`) lies between the project and the root of
/// the file system.
pub fn configuration(root: &Path, global: Option<&toml::Table>) -> Option<toml::Table> {
    let mut config = global.cloned();
    let mut dirs: Vec<&Path> = root.ancestors().collect();
    dirs.reverse();
    for dir in dirs {
        let cargo = dir.join(".cargo");
        let Ok(content) = std::fs::read_to_string(cargo.join("config.toml"))
            .or_else(|_| std::fs::read_to_string(cargo.join("config")))
        else {
            continue;
        };
        let Ok(table) = content.parse::<toml::Table>() else {
            continue;
        };
        overlay(config.get_or_insert_with(toml::Table::new), &table);
    }
    config
}

/// Puts what `top` says over `base`: what it names takes the place of what was there, unless both
/// are tables, which are laid over each other in turn.
fn overlay(base: &mut toml::Table, top: &toml::Table) {
    for (key, value) in top {
        match (base.get_mut(key), value) {
            (Some(Value::Table(under)), Value::Table(over)) => overlay(under, over),
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Why cargo refused, in one line.
pub fn failure(stderr: &str) -> String {
    // `--locked` is rsup's choice, and not one to explain away.
    if stderr.contains("because --locked was passed") {
        return tr!("project.lock.note");
    }
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("help:"))
        .collect();
    // Cargo sums up last: `failed to load manifest …` comes after, or over, what went wrong.
    let errors: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("error"))
        .map(|(at, _)| at)
        .collect();
    let Some(&summary) = errors.last() else {
        return lines
            .last()
            .map_or_else(|| tr!("state.failed.unknown"), |line| line.to_string());
    };
    // What went wrong is the diagnostic cargo printed before its summary, or else the cause at
    // the bottom of the chain it lists under it.
    let cause = match errors.first() {
        Some(&first) if first != summary => {
            lines[first].strip_prefix("error: ").unwrap_or(lines[first])
        }
        _ => lines
            .iter()
            .rposition(|line| *line == "Caused by:")
            .and_then(|at| lines.get(at + 1))
            .copied()
            .unwrap_or(lines[summary]),
    };
    if cause == lines[summary] {
        lines[summary].to_string()
    } else {
        format!("{}：{cause}", lines[summary])
    }
}

/// The directory of the project to open as rsup starts: `directory` when one was named on the
/// command line, else the one rsup was started in; `None` when neither is in a Cargo project.
pub fn at_start(directory: Option<PathBuf>) -> Option<PathBuf> {
    let start = directory.or_else(|| std::env::current_dir().ok())?;
    find(&start)
}

/// The nearest directory from `start` up, itself among them, that holds a `Cargo.toml`.
pub fn find(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|dir| dir.join("Cargo.toml").is_file())
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        Snapshot, config_toml,
        env::{self as rust, Compiler, RustPaths},
    };
    use std::fs;

    /// A directory of one's own for a test, among the temporary ones.
    fn scratch(tag: &str) -> PathBuf {
        static MADE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rsup-project-{tag}-{}-{}",
            std::process::id(),
            MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("to make the directory of the test");
        dir
    }

    #[test]
    fn a_project_is_found_from_where_rsup_is_pointed_upwards() {
        let home = scratch("find");
        let project = home.join("tools").join("rg");
        fs::create_dir_all(&project).unwrap();
        assert_eq!(find(&project), None);

        fs::write(project.join("Cargo.toml"), "").unwrap();
        assert_eq!(find(&project), Some(project.clone()));
        let within = project.join("src");
        fs::create_dir_all(&within).unwrap();
        assert_eq!(find(&within), Some(project.clone()));
        assert_eq!(find(&home), None);

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_named_directory_is_where_the_project_is_looked_for() {
        let home = scratch("at-start");
        let project = home.join("app");
        let within = project.join("src");
        fs::create_dir_all(&within).unwrap();
        fs::write(project.join("Cargo.toml"), "").unwrap();

        assert_eq!(at_start(Some(within)), Some(project.clone()));
        assert_eq!(at_start(Some(home.clone())), None);
        assert_eq!(at_start(Some(home.join("missing"))), None);

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_toolchain_file_that_counts_is_the_nearest_one_that_names_a_channel() {
        let home = scratch("pin");
        let project = home.join("ws").join("crates").join("app");
        fs::create_dir_all(&project).unwrap();
        assert_eq!(pinned_channel(&project), None);

        fs::write(
            home.join("ws").join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.85.0\"\ncomponents = [\"rustfmt\"]\n",
        )
        .unwrap();
        assert_eq!(
            pinned_channel(&project),
            Some(("1.85.0".into(), home.join("ws").join("rust-toolchain.toml")))
        );

        // The old single-line file counts the same, and the nearest file wins.
        fs::write(project.join("rust-toolchain"), "nightly\n").unwrap();
        assert_eq!(
            pinned_channel(&project),
            Some(("nightly".into(), project.join("rust-toolchain")))
        );

        // One that names no channel, or that is not TOML, is passed over.
        fs::remove_file(project.join("rust-toolchain")).unwrap();
        for content in [
            "[toolchain]\ncomponents = [\"rustfmt\"]\n",
            "[toolchain]\npath = \"/toolchains/mine\"\n",
            "[toolchain\n",
            "",
        ] {
            fs::write(project.join("rust-toolchain.toml"), content).unwrap();
            assert_eq!(
                pinned_channel(&project).map(|(channel, _)| channel),
                Some("1.85.0".into()),
                "{content:?}"
            );
        }

        fs::remove_dir_all(home).unwrap();
    }

    fn toolchain(name: &str, rustc: &str, is_default: bool, overrides: &[PathBuf]) -> Toolchain {
        Toolchain {
            name: name.into(),
            path: PathBuf::from(format!("/toolchains/{name}")),
            compiler: Some(Compiler {
                version: rust::Version {
                    release: rustc.into(),
                    short_hash: None,
                    commit_date: None,
                },
                host: "aarch64-apple-darwin".into(),
            }),
            is_default,
            overrides: overrides.to_vec(),
        }
    }

    fn snapshot(toolchains: Vec<Toolchain>) -> Snapshot {
        Snapshot {
            paths: RustPaths::resolve(None, None, None),
            rustup_program: PathBuf::new(),
            rustup: None,
            host_triple: Some("aarch64-apple-darwin".into()),
            toolchains: Ok(ToolchainSet { toolchains }),
            crates: Ok(Vec::new()),
            config: Ok(None),
            credentials: Ok(None),
        }
    }

    /// Where `toolchain` keeps its cargo, once a file is put there; with a rustc beside it
    /// when `rustc` says so.
    fn with_cargo(toolchain: &Toolchain, home: &Path, rustc: bool) -> Toolchain {
        let mut toolchain = toolchain.clone();
        toolchain.path = home.join(&toolchain.name);
        let bin = toolchain.path.join("bin");
        fs::create_dir_all(&bin).expect("to make the directory of the fake toolchain");
        fs::write(bin.join("cargo"), "").expect("to write the fake cargo");
        if rustc {
            fs::write(bin.join("rustc"), "").expect("to write the fake rustc");
        }
        toolchain
    }

    /// The toolchains of the installation the tests look at: stable with a cargo and a rustc,
    /// nightly without either.
    fn installed(home: &Path) -> Vec<Toolchain> {
        vec![
            with_cargo(
                &toolchain("stable-aarch64-apple-darwin", "1.100.0", true, &[]),
                home,
                true,
            ),
            toolchain("nightly-aarch64-apple-darwin", "1.93.0-nightly", false, &[]),
        ]
    }

    /// What is made of a project in `dir` of `toolchains`.
    fn use_of(dir: &Path, toolchains: Vec<Toolchain>) -> ToolchainUse {
        toolchain_of_with(dir, &snapshot(toolchains), None)
    }

    #[test]
    fn the_toolchain_of_a_project_is_the_one_its_file_names_when_it_is_installed() {
        let home = scratch("toolchain");
        let project = home.join("ws");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"nightly\"\n",
        )
        .unwrap();

        let used = use_of(&project, installed(&home));
        assert_eq!(used.name, "nightly");
        assert_eq!(used.channel, "nightly");
        assert!(used.installed);
        assert_eq!(used.rustc.as_deref(), Some("1.93.0-nightly"));
        assert_eq!(used.chosen_by, Some(project.join("rust-toolchain.toml")));
        assert_eq!(used.cargo, None, "nightly has no cargo");

        // One that is not installed is not run: cargo is the default toolchain's.
        fs::write(
            project.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.85.0\"\n",
        )
        .unwrap();
        let used = use_of(&project, installed(&home));
        assert_eq!(used.name, "1.85.0");
        assert_eq!(used.channel, "1.85.0");
        assert!(!used.installed);
        assert_eq!(used.rustc.as_deref(), Some("1.100.0"));
        let stable = home.join("stable-aarch64-apple-darwin").join("bin");
        let cargo = used.cargo.expect("stable has a cargo");
        assert_eq!(cargo.program, stable.join("cargo"));
        // That cargo is told to run the rustc beside it, not whichever one the `PATH` leads to
        // for this directory: that one is rustup's proxy, which would set about installing 1.85.0.
        assert_eq!(cargo.rustc, Some(stable.join("rustc")));
        assert_eq!(
            cargo.invocation(&["tree"]).env,
            [("RUSTC".to_string(), stable.join("rustc").into_os_string())]
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn without_a_toolchain_file_a_directory_override_or_the_default_decides() {
        let home = scratch("override");
        let project = home.join("ws").join("crates").join("app");
        fs::create_dir_all(&project).unwrap();
        let mut toolchains = installed(&home);
        // The default one is installed, as much as one a file names.
        let used = use_of(&project, toolchains.clone());
        assert_eq!(used.name, "stable-aarch64-apple-darwin");
        assert!(used.installed);
        assert_eq!(used.channel, "stable");

        // The override of the directory nearest the project is the one that counts.
        let nightly_with_cargo = with_cargo(&toolchains[1], &home, false);
        toolchains[1] = nightly_with_cargo;
        toolchains[1].overrides = vec![home.join("ws")];
        let used = use_of(&project, toolchains.clone());
        assert_eq!(used.name, "nightly-aarch64-apple-darwin");
        assert_eq!(used.channel, "nightly");
        assert!(use_of(&project, toolchains.clone()).installed);
        assert_eq!(use_of(&project, toolchains.clone()).chosen_by, None);
        // … but a toolchain file still comes first.
        fs::write(project.join("rust-toolchain"), "stable\n").unwrap();
        assert_eq!(use_of(&project, toolchains.clone()).name, "stable");
        fs::remove_file(project.join("rust-toolchain")).unwrap();

        // A directory the override does not cover is built with the default.
        let elsewhere = home.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        assert_eq!(
            use_of(&elsewhere, toolchains.clone()).name,
            "stable-aarch64-apple-darwin"
        );

        // Without rustup there is nothing to run cargo with.
        let none = use_of(&project, Vec::new());
        assert_eq!(none.name, "");
        assert_eq!(none.channel, "");
        assert!(!none.installed);
        assert_eq!(none.cargo, None);

        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_override_covers_a_project_reached_through_a_symlink() {
        let home = scratch("override-symlink");
        let real = home.join("real").join("ws");
        fs::create_dir_all(&real).unwrap();
        let link = home.join("link");
        std::os::unix::fs::symlink(home.join("real"), &link).unwrap();
        let mut toolchains = installed(&home);
        toolchains[1] = with_cargo(&toolchains[1], &home, false);
        toolchains[1].overrides = vec![home.join("real")];

        // rustup keeps the real path of the override; the project is opened by the link.
        let used = use_of(&link.join("ws"), toolchains.clone());

        assert_eq!(used.name, "nightly-aarch64-apple-darwin");
        assert_eq!(used.channel, "nightly");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_toolchain_named_in_the_environment_stands_before_a_file_or_an_override() {
        let home = scratch("toolchain-env");
        let project = home.join("ws");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"stable\"\n",
        )
        .unwrap();
        let mut toolchains = installed(&home);
        toolchains[0] = with_cargo(&toolchains[0], &home, true);
        toolchains[1] = with_cargo(&toolchains[1], &home, true);
        toolchains[1].overrides = vec![home.join("real")];

        let used = toolchain_of_with(&project, &snapshot(toolchains.clone()), Some("nightly"));

        assert_eq!(used.name, "nightly");
        assert_eq!(used.channel, "nightly");
        assert_eq!(used.chosen_by, None);
        assert!(used.installed);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_project_on_a_machine_without_rust_is_told_what_to_install() {
        let home = scratch("without-rust");
        let project = home.join("app");
        fs::create_dir_all(&project).unwrap();
        let mut bare = snapshot(Vec::new());

        // Nothing to read it with is said to be just that, not a toolchain without a cargo.
        bare.toolchains = Err("找不到可用的 rustup".into());
        assert_eq!(
            describe(&project, &bare).project.unwrap_err(),
            "找不到可用的 rustup，无法读取项目。先按“概览”页的命令安装 rustup，再点右上角的按钮刷新"
        );
        // rustup on its own is not enough either.
        bare.rustup = Some(crate::core::env::Version {
            release: "1.29.3".into(),
            short_hash: None,
            commit_date: None,
        });
        assert_eq!(
            describe(&project, &bare).project.unwrap_err(),
            "还没有安装 Rust 工具链，无法读取项目。先在“工具链”页安装一个"
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_configuration_of_a_project_is_the_installation_s_under_its_own() {
        let home = scratch("config");
        let project = home.join("ws").join("crates").join("app");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(home.join("ws").join(".cargo")).unwrap();
        let global: toml::Table =
            "[source.crates-io]\nreplace-with = 'aliyun'\n[net]\ngit-fetch-with-cli = true\n"
                .parse()
                .unwrap();

        // Nothing of the project's own leaves the installation's as it is.
        assert_eq!(configuration(&project, Some(&global)), Some(global.clone()));
        assert_eq!(configuration(&project, None), None);

        fs::write(
            home.join("ws").join(".cargo").join("config.toml"),
            "[source.crates-io]\nreplace-with = 'tuna'\n[source.tuna]\nregistry = \"sparse+https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/\"\n",
        )
        .unwrap();
        let config = configuration(&project, Some(&global)).unwrap();
        assert_eq!(
            config_toml::crates_io_index(&config).as_deref(),
            Some("https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/")
        );
        // What the project says nothing about stays as the installation has it.
        assert_eq!(
            config
                .get("net")
                .and_then(Value::as_table)
                .map(|net| net.len()),
            Some(1)
        );
        // Without the installation's, the project's own stands alone.
        let own = configuration(&project, None).unwrap();
        assert_eq!(
            config_toml::crates_io_index(&own).as_deref(),
            Some("https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/")
        );
        assert!(own.get("net").is_none());

        // A file that is not TOML is passed over.
        fs::write(
            home.join("ws").join(".cargo").join("config.toml"),
            "[oops\n",
        )
        .unwrap();
        assert_eq!(configuration(&project, Some(&global)), Some(global));

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_legacy_cargo_config_of_a_project_is_read_when_there_is_no_config_toml() {
        let home = scratch("legacy-config");
        let project = home.join("app");
        fs::create_dir_all(project.join(".cargo")).unwrap();

        fs::write(
            project.join(".cargo").join("config"),
            "[source.crates-io]\nreplace-with = 'tuna'\n[source.tuna]\nregistry = \"sparse+https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/\"\n",
        )
        .unwrap();
        let config = configuration(&project, None).unwrap();
        assert_eq!(
            config_toml::crates_io_index(&config).as_deref(),
            Some("https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/")
        );

        // `config.toml` takes precedence where both exist, as it does for cargo.
        fs::write(
            project.join(".cargo").join("config.toml"),
            "[source.crates-io]\nreplace-with = 'rsproxy'\n[source.rsproxy]\nregistry = \"sparse+https://rsproxy.cn/index/\"\n",
        )
        .unwrap();
        let config = configuration(&project, None).unwrap();
        assert_eq!(
            config_toml::crates_io_index(&config).as_deref(),
            Some("https://rsproxy.cn/index/")
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn why_cargo_refused_is_said_in_one_line_down_to_the_cause() {
        // What cargo says of a project without a lock file, and of one whose manifest moved past
        // it, is its way of saying rsup kept it from writing one.
        let explained = "Cargo.lock 还没有生成，或者和 Cargo.toml 对不上（比如刚改过依赖）。构建一次项目，或在“依赖”里点“全部更新”，cargo 会重新生成它";
        assert_eq!(
            failure(
                "    Updating `ustc` index\nerror: cannot create the lock file /private/tmp/w/Cargo.lock because --locked was passed to prevent this\nhelp: to generate the lock file without accessing the network, remove the --locked flag and use --offline instead.\n"
            ),
            explained
        );
        assert_eq!(
            failure(
                "error: cannot update the lock file /w/Cargo.lock because --locked was passed to prevent this\n"
            ),
            explained
        );

        let refused = "\
error: failed to load manifest for workspace member `/work/ws/crates/app`

Caused by:
    failed to parse manifest at `/work/ws/crates/app/Cargo.toml`

Caused by:
    rust-version 1.80 is incompatible with the version (1.85.0) required by the specified edition (2024)
";
        assert_eq!(
            failure(refused),
            "error: failed to load manifest for workspace member `/work/ws/crates/app`：rust-version 1.80 is incompatible with the version (1.85.0) required by the specified edition (2024)"
        );
        assert_eq!(
            failure("error: no such subcommand: `tree`\n"),
            "error: no such subcommand: `tree`"
        );
        // A manifest cargo cannot parse is reported as what came of it, over the diagnostic.
        assert_eq!(
            failure(
                "error: unclosed table, expected `]`\n --> crates/app/Cargo.toml:1:9\n  |\n1 | [package\n  |         ^\nerror: failed to load manifest for workspace member `/w/crates/app`\nreferenced via `crates/*` by workspace at `/w/Cargo.toml`\n"
            ),
            "error: failed to load manifest for workspace member `/w/crates/app`：unclosed table, expected `]`"
        );
        // With nothing to go on, the last line is what there is.
        assert_eq!(failure("something went wrong"), "something went wrong");
        assert_eq!(failure(""), "命令没有成功结束");
        assert_eq!(failure("help: use `cargo --list`"), "命令没有成功结束");
    }

    /// A workspace in `home`: a root package `app` and a member `lib` over a lock file, as cargo
    /// would describe it and as its lock file would read.
    fn workspace_at(home: &Path, metadata: &str, lock: &str) -> Project {
        let ws = home.join("ws");
        fs::create_dir_all(ws.join("crates").join("lib")).unwrap();
        fs::write(ws.join("Cargo.lock"), lock).unwrap();
        Project::read(&ws, &metadata.replace("$WS", &ws.display().to_string()))
            .expect("to read the project")
    }

    const LOCK: &str = r#"
version = 4
[[package]]
name = "app"
version = "0.3.1"
dependencies = ["anyhow", "serde 1.0.219", "pathdep"]
[[package]]
name = "lib"
version = "0.3.1"
dependencies = ["serde 1.0.219", "clap 4.5.0"]
[[package]]
name = "anyhow"
version = "1.0.100"
source = "registry+https://github.com/rust-lang/crates.io-index"
[[package]]
name = "serde"
version = "1.0.219"
source = "registry+https://github.com/rust-lang/crates.io-index"
[[package]]
name = "clap"
version = "4.5.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
[[package]]
name = "pathdep"
version = "0.1.0"
"#;

    fn describe_app() -> String {
        r#"{
          "workspace_root": "$WS",
          "workspace_default_members": ["path+file://$WS/Cargo.toml#0.3.1", "path+file://$WS/crates/lib/Cargo.toml#0.3.1"],
          "packages": [
            {"id": "path+file://$WS/Cargo.toml#0.3.1", "name": "app", "version": "0.3.1", "edition": "2024",
             "rust_version": "1.85", "license": "MIT", "manifest_path": "$WS/Cargo.toml", "dependencies": [
               {"name": "anyhow", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^1"},
               {"name": "serde", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^1.0"},
               {"name": "pathdep", "source": null, "req": "*", "path": "$WS/local/pathdep"},
               {"name": "clap", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^4.5", "kind": "dev"}
             ]},
            {"id": "path+file://$WS/crates/lib/Cargo.toml#0.3.1", "name": "lib", "version": "0.3.1", "edition": "2021",
             "manifest_path": "$WS/crates/lib/Cargo.toml", "dependencies": [
               {"name": "serde", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^1.0"},
               {"name": "clap", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^4.5", "kind": "dev"}
             ]}
          ],
          "resolve": null
        }"#
        .to_string()
    }

    fn dependency<'a>(project: &'a Project, name: &str) -> &'a Dependency {
        project
            .dependencies
            .iter()
            .find(|dependency| dependency.name == name)
            .unwrap_or_else(|| panic!("{name} is a dependency"))
    }

    #[test]
    fn the_resolver_is_read_from_the_workspace_and_otherwise_follows_the_edition() {
        let home = scratch("resolver");
        let ws = home.join("ws");
        let metadata = |edition: &str| {
            format!(
                r#"{{"workspace_root": "$WS", "workspace_default_members": [],
                   "packages": [{{"id": "app", "name": "app", "version": "0.1.0", "edition": "{edition}",
                     "manifest_path": "$WS/Cargo.toml", "dependencies": []}}]}}"#
            )
            .replace("$WS", &ws.display().to_string())
        };

        // Without a manifest to say otherwise, the 2024 edition brings the third resolver.
        let project = workspace_at(&home, &metadata("2024"), LOCK);
        assert_eq!(project.resolver, Resolver::Three);
        assert!(project.resolver.keeps_msrv());
        assert_eq!(
            Project::read(&ws, &metadata("2021")).unwrap().resolver,
            Resolver::Two
        );
        assert!(
            !Resolver::Two.keeps_msrv(),
            "the 2021 edition's resolver passes an older rustc by"
        );

        // What the manifest writes down wins over the edition, whichever table it is in.
        fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = []\nresolver = \"2\"\n",
        )
        .unwrap();
        assert_eq!(
            Project::read(&ws, &metadata("2024")).unwrap().resolver,
            Resolver::Two
        );
        fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nresolver = \"3\"\n",
        )
        .unwrap();
        assert_eq!(
            Project::read(&ws, &metadata("2021")).unwrap().resolver,
            Resolver::Three
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn every_package_of_the_workspace_is_the_project_and_what_they_all_depend_on() {
        let home = scratch("root-package");
        let project = workspace_at(&home, &describe_app(), LOCK);

        assert_eq!(project.workspace_root, home.join("ws"));
        assert_eq!(
            project
                .package
                .as_ref()
                .map(|package| package.name.as_str()),
            Some("app")
        );
        let members: Vec<&str> = project
            .members
            .iter()
            .map(|member| member.name.as_str())
            .collect();
        assert_eq!(members, ["app", "lib"]);
        // What a crate under the workspace depends on is the project's too.
        let mut names: Vec<&str> = project
            .dependencies
            .iter()
            .map(|dependency| dependency.name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["anyhow", "clap", "pathdep", "serde"]);
        let serde = dependency(&project, "serde");
        assert_eq!(serde.requirement, "^1.0");
        assert_eq!(serde.kinds, [Kind::Normal]);
        assert_eq!(serde.members, ["app", "lib"]);
        assert_eq!(serde.locked.as_deref(), Some("1.0.219"));
        // Asking for it in two packages is still one way of asking for it.
        assert_eq!(dependency(&project, "clap").kinds, [Kind::Dev]);
        assert_eq!(dependency(&project, "clap").members, ["app", "lib"]);
        assert_eq!(dependency(&project, "pathdep").origin, Origin::Path);
        assert_eq!(
            dependency(&project, "pathdep").locked.as_deref(),
            Some("0.1.0")
        );
        // `lib` says nothing about the rustc it needs, so what `app` says is what is left.
        assert_eq!(project.msrv, Some(Version::parse("1.85.0").unwrap()));
        assert_eq!(
            project.lock.as_ref().map(|lock| lock.path.as_path()),
            Some(home.join("ws").join("Cargo.lock").as_path())
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_rustc_the_project_needs_is_the_oldest_any_member_says_it_needs() {
        let home = scratch("msrv-members");
        let metadata = describe_app().replace(
            r#""name": "lib", "version": "0.3.1", "edition": "2021","#,
            r#""name": "lib", "version": "0.3.1", "edition": "2021", "rust_version": "1.75","#,
        );
        let project = workspace_at(&home, &metadata, LOCK);

        assert_eq!(project.msrv, Some(Version::parse("1.75.0").unwrap()));

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_workspace_of_its_own_has_every_member_and_their_dependencies_joined() {
        let home = scratch("virtual");
        // The manifest at the root is no package's: both members are the project.
        let project = workspace_at(
            &home,
            r#"{
              "workspace_root": "$WS",
              "workspace_default_members": ["lib", "side"],
              "packages": [
                {"id": "lib", "name": "lib", "version": "0.3.1", "edition": "2021",
                 "rust_version": "1.80", "manifest_path": "$WS/crates/lib/Cargo.toml", "dependencies": [
                   {"name": "serde", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^1.0"},
                   {"name": "cc", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^1", "kind": "build"},
                   {"name": "clap", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^4.5", "kind": "dev"}
                 ]},
                {"id": "side", "name": "side", "version": "0.3.1", "edition": "2021",
                 "rust_version": "1.85", "manifest_path": "$WS/crates/side/Cargo.toml", "dependencies": [
                   {"name": "serde", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^1.0"},
                   {"name": "serde", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^1.0.200"},
                   {"name": "clap", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^4.5"}
                 ]},
                {"id": "other", "name": "other", "version": "0.1.0", "edition": "2021",
                 "manifest_path": "$WS/crates/other/Cargo.toml", "dependencies": []}
              ],
              "resolve": null
            }"#,
            LOCK,
        );

        assert!(project.package.is_none());
        let members: Vec<&str> = project
            .members
            .iter()
            .map(|member| member.name.as_str())
            .collect();
        // `other` is a member as well, though a bare build of the workspace leaves it out.
        assert_eq!(members, ["lib", "side", "other"]);
        // Two of them say what rustc they build with, and the older one is what counts.
        assert_eq!(project.msrv, Some(Version::parse("1.80.0").unwrap()));

        // One dependency asked for the same way is one row, whoever depends on it and however used.
        let serde = dependency(&project, "serde");
        assert_eq!(
            (serde.requirement.as_str(), serde.members.clone()),
            ("^1.0", vec!["lib".to_string(), "side".to_string()])
        );
        assert_eq!(serde.locked.as_deref(), Some("1.0.219"));
        // … and one asked for another way is another row, without a version of its own.
        let other = project
            .dependencies
            .iter()
            .filter(|dependency| dependency.name == "serde")
            .nth(1)
            .expect("serde under another requirement");
        assert_eq!(other.requirement, "^1.0.200");
        assert_eq!(other.members, ["side"]);
        assert_eq!(other.locked, None);
        let clap = dependency(&project, "clap");
        assert_eq!(clap.kinds, [Kind::Normal, Kind::Dev]);
        assert_eq!(clap.members, ["lib", "side"]);
        assert_eq!(clap.locked.as_deref(), Some("4.5.0"));
        assert_eq!(dependency(&project, "cc").kinds, [Kind::Build]);
        // Nothing is known of a dependency the lock file does not hold.
        assert_eq!(dependency(&project, "cc").locked, None);

        // What the members resolved a dependency to, at every version it is at.
        assert_eq!(project.locked_versions(serde), ["1.0.219"]);
        assert_eq!(project.locked_versions(other), Vec::<String>::new());

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_project_without_a_lock_file_has_dependencies_without_versions() {
        let home = scratch("no-lock");
        let ws = home.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let project = Project::read(
            &ws,
            &describe_app().replace("$WS", &ws.display().to_string()),
        )
        .expect("to read the project");

        assert!(project.lock.is_none());
        assert_eq!(dependency(&project, "serde").locked, None);
        assert!(
            project
                .locked_versions(dependency(&project, "serde"))
                .is_empty()
        );
        assert_eq!(project.msrv, Some(Version::parse("1.85.0").unwrap()));

        fs::remove_dir_all(home).unwrap();
    }

    /// Runs the cargo that runs the tests, over nothing but a workspace of its own.
    #[test]
    fn cargo_is_asked_for_a_project_as_it_reads_it() {
        let home = scratch("cargo");
        let ws = home.join("ws");
        for dir in ["crates/app/src", "crates/lib/src"] {
            fs::create_dir_all(ws.join(dir)).unwrap();
        }
        for member in ["app", "lib"] {
            fs::write(
                ws.join("crates").join(member).join("src").join("lib.rs"),
                "",
            )
            .unwrap();
        }
        fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.dependencies]\nserde = \"1.0\"\n",
        )
        .unwrap();
        fs::write(
            ws.join("crates").join("app").join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.3.1\"\nedition = \"2021\"\n\n[dependencies]\nserde = { workspace = true }\nanyhow = \"1\"\n",
        )
        .unwrap();
        fs::write(ws.join("crates").join("lib").join("Cargo.toml"), "[package]\nname = \"lib\"\nversion = \"0.3.1\"\nedition = \"2021\"\n\n[dependencies]\nserde = { workspace = true }\n").unwrap();
        fs::create_dir_all(home.join("cargo-home")).unwrap();

        // The configuration of the user running the tests is left out of it.
        let output = std::process::Command::new(env!("CARGO"))
            .args(metadata::ARGS)
            .current_dir(&ws)
            .env("CARGO_HOME", home.join("cargo-home"))
            .output()
            .expect("to run cargo");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let project = Project::read(&ws, &String::from_utf8(output.stdout).unwrap()).unwrap();

        assert!(project.package.is_none());
        let names: Vec<&str> = project
            .dependencies
            .iter()
            .map(|dependency| dependency.name.as_str())
            .collect();
        assert_eq!(names, ["anyhow", "serde"]);
        // What is inherited from the workspace is asked for as the workspace asks for it.
        let serde = dependency(&project, "serde");
        assert_eq!(serde.requirement, "^1.0");
        assert_eq!(serde.members, ["app", "lib"]);
        assert!(project.lock.is_none());
        assert!(
            !ws.join("Cargo.lock").exists(),
            "reading writes no lock file"
        );

        // A manifest cargo cannot make out is refused with cargo's own reason.
        fs::write(
            ws.join("crates").join("app").join("Cargo.toml"),
            "[package\n",
        )
        .unwrap();
        let output = std::process::Command::new(env!("CARGO"))
            .args(metadata::ARGS)
            .current_dir(&ws)
            .env("CARGO_HOME", home.join("cargo-home"))
            .output()
            .expect("to run cargo");
        assert!(!output.status.success());
        let why = failure(&String::from_utf8_lossy(&output.stderr));
        assert_eq!(
            why,
            format!(
                "error: failed to load manifest for workspace member `{}`：unclosed table, expected `]`",
                // What cargo names is the path as it is, symlinks and all resolved.
                ws.join("crates")
                    .join("app")
                    .canonicalize()
                    .unwrap()
                    .display()
            )
        );

        fs::remove_dir_all(home).unwrap();
    }
}
