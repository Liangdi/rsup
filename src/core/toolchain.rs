//! The toolchains rustup has installed.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use super::{
    env,
    process::{self, Invocation},
};
use crate::tr;

/// How long `rustup check` may take: it asks the servers about every installed toolchain, and a
/// network that does not answer would otherwise hold the job for as long as it goes on not
/// answering.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// The rustup executable every query goes through.
#[derive(Debug, Clone)]
pub struct Rustup {
    pub program: PathBuf,
}

/// One installed toolchain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    /// Its rustup name, e.g. `stable-aarch64-apple-darwin`.
    pub name: String,
    pub path: PathBuf,
    /// `None` when the toolchain has no working `rustc` of its own.
    pub compiler: Option<env::Compiler>,
    pub is_default: bool,
    /// Directories whose override selects this toolchain.
    pub overrides: Vec<PathBuf>,
}

/// What a toolchain has installed besides its compiler.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolchainDetails {
    pub components: Vec<String>,
    pub targets: Vec<String>,
}

/// Every installed toolchain, in the order rustup lists them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolchainSet {
    pub toolchains: Vec<Toolchain>,
}

impl ToolchainSet {
    /// The default toolchain, or the first one when rustup has no default.
    pub fn primary(&self) -> Option<&Toolchain> {
        self.toolchains
            .iter()
            .find(|toolchain| toolchain.is_default)
            .or_else(|| self.toolchains.first())
    }

    pub fn get(&self, name: &str) -> Option<&Toolchain> {
        self.toolchains
            .iter()
            .find(|toolchain| toolchain.name == name)
    }
}

impl Rustup {
    /// Lists the installed toolchains with their overrides and compiler versions.
    pub fn toolchains(&self) -> io::Result<ToolchainSet> {
        let listed = process::run(&self.program, &["toolchain", "list", "-v"])?;
        if !listed.success {
            return Err(listed.failure());
        }
        let overrides = self.overrides()?;

        let toolchains = parse_list(&listed.stdout)
            .into_iter()
            .map(|(name, is_default, path)| {
                let path = PathBuf::from(path);
                Toolchain {
                    name: name.to_string(),
                    compiler: env::toolchain_compiler(&path),
                    is_default,
                    overrides: overrides.get(name).cloned().unwrap_or_default(),
                    path,
                }
            })
            .collect();
        Ok(ToolchainSet { toolchains })
    }

    /// The components and targets of an installed toolchain.
    ///
    /// `toolchain` must come from [`Self::toolchains`]: asked about one that is not installed,
    /// rustup downloads it instead of failing.
    pub fn details(&self, toolchain: &Toolchain) -> io::Result<ToolchainDetails> {
        let selection = format!("+{}", toolchain.name);
        let host = toolchain
            .compiler
            .as_ref()
            .map(|compiler| compiler.host.as_str());
        Ok(ToolchainDetails {
            components: list(
                &self.program,
                &[&selection, "component", "list", "--installed"],
            )?
            .iter()
            .map(|component| component_label(component, host))
            .collect(),
            targets: list(
                &self.program,
                &[&selection, "target", "list", "--installed"],
            )?,
        })
    }

    /// Makes an installed toolchain the default one.
    ///
    /// `toolchain` must come from [`Self::toolchains`]: named one that is not installed, rustup
    /// downloads it instead of failing.
    pub fn set_default(&self, toolchain: &str) -> Invocation {
        self.command(&["default", toolchain])
    }

    /// Brings an installed toolchain up to date.
    pub fn update(&self, toolchain: &str) -> Invocation {
        self.command(&["toolchain", "update", toolchain])
    }

    /// Brings every installed toolchain up to date.
    pub fn update_all(&self) -> Invocation {
        self.command(&["toolchain", "update"])
    }

    /// Says which installed toolchains have a newer version, without changing any.
    pub fn check(&self) -> Invocation {
        self.command(&["check"]).within(CHECK_TIMEOUT)
    }

    /// Installs the toolchain called `name`, or says why that is not a name to hand to rustup.
    pub fn install(&self, name: &str) -> Result<Invocation, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err(tr!("core.toolchain.name.empty"));
        }
        let rejected = |reason: &str| Err(tr!("core.toolchain.name.refused", reason = tr!(reason)));
        if name.starts_with('-') {
            return rejected("core.toolchain.name.dash");
        }
        if name.starts_with('+') {
            return rejected("core.toolchain.name.plus");
        }
        if name.chars().any(char::is_whitespace) {
            return rejected("core.toolchain.name.space");
        }
        Ok(self.command(&["toolchain", "install", name]))
    }

    fn command(&self, args: &[&str]) -> Invocation {
        Invocation::new(&self.program, args)
    }

    /// The directories pinned to each toolchain, from `rustup override list`.
    fn overrides(&self) -> io::Result<BTreeMap<String, Vec<PathBuf>>> {
        let listed = process::run(&self.program, &["override", "list"])?;
        if !listed.success {
            return Err(listed.failure());
        }
        let mut overrides: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for line in listed.stdout.lines().filter(|line| !line.trim().is_empty()) {
            if let Some((directory, toolchain)) = parse_override_line(line) {
                overrides
                    .entry(toolchain.to_string())
                    .or_default()
                    .push(PathBuf::from(directory));
            }
        }
        Ok(overrides)
    }
}

/// What `rustup check` says about one toolchain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub toolchain: String,
    /// The version an update would install; `None` when the toolchain is current.
    pub version: Option<String>,
}

/// The exit codes of `rustup check` that mean it worked: 0, and 100 once it finds an update.
pub const CHECK_SUCCESS_CODES: &[i32] = &[0, 100];

/// Reads the output of `rustup check`, one `<toolchain> - <status>` line per toolchain.
pub fn parse_check(output: &str) -> Vec<Update> {
    output
        .lines()
        .filter_map(|line| {
            let (toolchain, status) = line.trim().split_once(" - ")?;
            // The last line is about rustup itself.
            if toolchain == "rustup" {
                return None;
            }
            let version = if !status.trim_start().starts_with("update available") {
                None
            } else {
                // `<status>: <installed> -> <new>`, or `<status>: <new>`.
                let new = status.rsplit_once("->").map_or(status, |(_, new)| new);
                Some(
                    new.rsplit_once(':')
                        .map_or(new, |(_, version)| version)
                        .trim()
                        .to_string(),
                )
                .filter(|version| !version.is_empty())
            };
            Some(Update {
                toolchain: toolchain.to_string(),
                version,
            })
        })
        .collect()
}

/// Runs a listing command and returns its non-empty lines.
fn list(program: &Path, args: &[&str]) -> io::Result<Vec<String>> {
    let listed = process::run(program, args)?;
    if !listed.success {
        return Err(listed.failure());
    }
    Ok(listed
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

/// The toolchains in the output of `rustup toolchain list -v`, as `(name, is default, path)`.
fn parse_list(output: &str) -> Vec<(&str, bool, &str)> {
    output
        .lines()
        // What rustup writes instead of any toolchain.
        .filter(|line| line.trim() != "no installed toolchains")
        .filter_map(parse_list_line)
        .collect()
}

/// Splits a line of `rustup toolchain list -v`: `<name> [(active, default)] <path>`.
fn parse_list_line(line: &str) -> Option<(&str, bool, &str)> {
    let (name, rest) = line.trim().split_once(char::is_whitespace)?;
    let mut rest = rest.trim_start();
    let mut is_default = false;
    if let Some((markers, tail)) = rest.strip_prefix('(').and_then(|rest| rest.split_once(')')) {
        is_default = markers.split(',').any(|marker| marker.trim() == "default");
        rest = tail.trim_start();
    }
    Some((name, is_default, rest))
}

/// Splits a line of `rustup override list`: `<directory> [(not a directory)]<tab><toolchain>`.
fn parse_override_line(line: &str) -> Option<(&str, &str)> {
    let (directory, toolchain) = line.rsplit_once('\t')?;
    let directory = directory.trim_end();
    Some((
        directory
            .strip_suffix(" (not a directory)")
            .unwrap_or(directory),
        toolchain.trim(),
    ))
}

/// The name a component goes by in rustup's documentation.
///
/// `rustfmt-preview-aarch64-apple-darwin` is the legacy spelling of the `rustfmt` component,
/// and the `rust-std-<target>` entries already show what else is installed, so the host
/// suffix comes off when `host` is known.
fn component_label(raw: &str, host: Option<&str>) -> String {
    // rustup renamed these components and hides the old spelling for release channels; a
    // custom toolchain reports it raw.
    const RENAMED: [(&str, &str); 5] = [
        ("clippy-preview", "clippy"),
        ("miri-preview", "miri"),
        ("rls-preview", "rls"),
        ("rust-analyzer-preview", "rust-analyzer"),
        ("rustfmt-preview", "rustfmt"),
    ];
    let name = RENAMED
        .iter()
        .find_map(|&(legacy, name)| Some((name, raw.strip_prefix(legacy)?)))
        .map_or_else(|| raw.to_string(), |(name, rest)| format!("{name}{rest}"));
    let Some(host) = host else {
        return name;
    };
    let suffix = format!("-{host}");
    name.strip_suffix(suffix.as_str())
        .unwrap_or(&name)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(release: &str) -> env::Version {
        env::Version {
            release: release.to_string(),
            short_hash: None,
            commit_date: None,
        }
    }

    #[test]
    fn list_lines_split_into_name_default_marker_and_path() {
        let (name, is_default, path) = parse_list_line(
            "stable-aarch64-apple-darwin (active, default) /home/ada/.rustup/toolchains/stable-aarch64-apple-darwin",
        )
        .unwrap();
        assert_eq!(name, "stable-aarch64-apple-darwin");
        assert!(is_default);
        assert_eq!(
            path,
            "/home/ada/.rustup/toolchains/stable-aarch64-apple-darwin"
        );

        let (name, is_default, path) = parse_list_line(
            "nightly-aarch64-apple-darwin /home/ada/.rustup/toolchains/nightly-aarch64-apple-darwin",
        )
        .unwrap();
        assert_eq!(name, "nightly-aarch64-apple-darwin");
        assert!(!is_default);
        assert_eq!(
            path,
            "/home/ada/.rustup/toolchains/nightly-aarch64-apple-darwin"
        );
    }

    #[test]
    fn a_path_with_spaces_is_kept_whole() {
        let (name, is_default, path) = parse_list_line(
            "stable-x86_64-pc-windows-msvc (default) C:\\Users\\Ada Lovelace\\.rustup\\toolchains\\stable-x86_64-pc-windows-msvc",
        )
        .unwrap();

        assert_eq!(name, "stable-x86_64-pc-windows-msvc");
        assert!(is_default);
        assert_eq!(
            path,
            "C:\\Users\\Ada Lovelace\\.rustup\\toolchains\\stable-x86_64-pc-windows-msvc"
        );
    }

    #[test]
    fn a_line_without_a_path_is_rejected() {
        assert!(parse_list_line("").is_none());
        assert!(parse_list_line("stable").is_none());
        assert!(parse_list_line("   \n").is_none());
    }

    #[test]
    fn list_output_yields_its_toolchains_and_skips_rustup_s_empty_notice() {
        let listed = parse_list(
            "stable-aarch64-apple-darwin (active, default) /srv/toolchains/stable-aarch64-apple-darwin\n\
             nightly-aarch64-apple-darwin /srv/toolchains/nightly-aarch64-apple-darwin\n",
        );

        assert_eq!(
            listed,
            vec![
                (
                    "stable-aarch64-apple-darwin",
                    true,
                    "/srv/toolchains/stable-aarch64-apple-darwin"
                ),
                (
                    "nightly-aarch64-apple-darwin",
                    false,
                    "/srv/toolchains/nightly-aarch64-apple-darwin"
                ),
            ]
        );
        assert_eq!(
            parse_list("no installed toolchains\n"),
            Vec::<(&str, bool, &str)>::new()
        );
    }

    #[test]
    fn override_lines_split_into_directory_and_toolchain() {
        let (directory, toolchain) =
            parse_override_line("/home/ada/proj            \tnightly-aarch64-apple-darwin")
                .unwrap();
        assert_eq!(directory, "/home/ada/proj");
        assert_eq!(toolchain, "nightly-aarch64-apple-darwin");

        let (directory, toolchain) = parse_override_line(
            "/home/ada/My Projects/app (not a directory) \t1.85.0-aarch64-apple-darwin",
        )
        .unwrap();
        assert_eq!(directory, "/home/ada/My Projects/app");
        assert_eq!(toolchain, "1.85.0-aarch64-apple-darwin");
    }

    #[test]
    fn a_line_that_is_not_an_override_is_rejected() {
        assert!(parse_override_line("no overrides").is_none());
    }

    #[test]
    fn component_names_lose_their_legacy_spelling_and_host_suffix() {
        let host = Some("aarch64-apple-darwin");
        let cases = [
            ("cargo-aarch64-apple-darwin", "cargo"),
            ("rust-src", "rust-src"),
            (
                "rust-std-wasm32-unknown-unknown",
                "rust-std-wasm32-unknown-unknown",
            ),
            ("clippy-preview-aarch64-apple-darwin", "clippy"),
            (
                "rust-analyzer-preview-aarch64-apple-darwin",
                "rust-analyzer",
            ),
            // A suffix for some other target is kept: only the toolchain's own host comes off.
            (
                "rust-std-x86_64-unknown-linux-gnu",
                "rust-std-x86_64-unknown-linux-gnu",
            ),
            (
                "rustfmt-preview-x86_64-unknown-linux-gnu",
                "rustfmt-x86_64-unknown-linux-gnu",
            ),
        ];
        for (raw, label) in cases {
            assert_eq!(component_label(raw, host), label, "{raw}");
        }
    }

    #[test]
    fn component_names_of_a_hostless_toolchain_keep_their_suffix() {
        assert_eq!(
            component_label("cargo-aarch64-apple-darwin", None),
            "cargo-aarch64-apple-darwin"
        );
        assert_eq!(
            component_label("clippy-preview-aarch64-apple-darwin", None),
            "clippy-aarch64-apple-darwin"
        );
    }

    #[test]
    fn the_default_toolchain_is_primary_and_the_first_one_otherwise() {
        let stable = Toolchain {
            name: "stable".into(),
            path: PathBuf::from("/srv/stable"),
            compiler: None,
            is_default: false,
            overrides: vec![],
        };
        let nightly = Toolchain {
            name: "nightly".into(),
            path: PathBuf::from("/srv/nightly"),
            compiler: Some(env::Compiler {
                version: version("1.102.0-nightly"),
                host: "aarch64-apple-darwin".into(),
            }),
            is_default: true,
            overrides: vec![PathBuf::from("/srv/proj")],
        };
        let set = ToolchainSet {
            toolchains: vec![stable.clone(), nightly.clone()],
        };

        assert_eq!(set.primary(), Some(&nightly));
        assert_eq!(set.get("stable"), Some(&stable));
        assert_eq!(set.get("missing"), None);

        let set = ToolchainSet {
            toolchains: vec![
                stable,
                Toolchain {
                    is_default: false,
                    ..nightly
                },
            ],
        };
        assert_eq!(set.primary(), set.toolchains.first());
    }

    #[test]
    fn without_toolchains_there_is_no_primary_one() {
        let set = ToolchainSet::default();

        assert_eq!(set.primary(), None);
    }

    #[test]
    fn a_check_report_tells_which_toolchains_have_an_update() {
        let report = "stable-aarch64-apple-darwin - up to date: 1.100.0 (0ef1bc386 2026-11-09)\n\
                      nightly-aarch64-apple-darwin - update available: 1.102.0-nightly (5f4effd57 2026-11-13) -> 1.102.0-nightly (6c709eb42 2026-11-25)\n\
                      rustup - up to date : 1.29.3\n";

        assert_eq!(
            parse_check(report),
            vec![
                Update {
                    toolchain: "stable-aarch64-apple-darwin".into(),
                    version: None,
                },
                Update {
                    toolchain: "nightly-aarch64-apple-darwin".into(),
                    version: Some("1.102.0-nightly (6c709eb42 2026-11-25)".into()),
                },
            ]
        );
        assert_eq!(parse_check(""), Vec::<Update>::new());
    }

    #[test]
    fn a_check_report_names_the_version_even_without_an_installed_one() {
        let report = "1.85.0-aarch64-apple-darwin - update available : 1.85.0\n";

        assert_eq!(parse_check(report)[0].version.as_deref(), Some("1.85.0"));
    }

    #[test]
    fn every_change_is_a_command_for_the_same_rustup() {
        let rustup = Rustup {
            program: PathBuf::from("/bin/rustup"),
        };
        let command = |args: &[&str]| Invocation::new("/bin/rustup", args);

        assert_eq!(
            rustup.set_default("nightly"),
            command(&["default", "nightly"])
        );
        assert_eq!(
            rustup.update("stable"),
            command(&["toolchain", "update", "stable"])
        );
        assert_eq!(rustup.update_all(), command(&["toolchain", "update"]));
        assert_eq!(rustup.check(), command(&["check"]).within(CHECK_TIMEOUT));
        assert_eq!(
            rustup.install(" 1.85.0 ").unwrap(),
            command(&["toolchain", "install", "1.85.0"])
        );
    }

    #[test]
    fn names_that_are_not_toolchain_names_are_rejected() {
        let rustup = Rustup {
            program: PathBuf::from("/bin/rustup"),
        };

        for name in ["", "   ", "-stable", "+stable", "stable x"] {
            assert!(rustup.install(name).is_err(), "{name:?}");
        }
    }
}
