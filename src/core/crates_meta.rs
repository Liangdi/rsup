//! The record cargo keeps of `cargo install`: `$CARGO_HOME/.crates2.json`.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use serde_json::Value;
use url::Url;

use super::process::Invocation;
use crate::tr;

/// Where cargo records everything installed with `cargo install`.
pub fn crates_json(cargo_home: &Path) -> PathBuf {
    cargo_home.join(".crates2.json")
}

/// Where cargo before `.crates2.json` kept its record of installed crates. It is read when the
/// newer file is not there, as cargo itself does.
pub fn crates_toml(cargo_home: &Path) -> PathBuf {
    cargo_home.join(".crates.toml")
}

/// One crate in cargo's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledCrate {
    pub name: String,
    pub version: String,
    /// The executables the install placed in `$CARGO_HOME/bin`.
    pub bins: Vec<String>,
    pub source: CrateSource,
    /// What the install was asked besides the crate, to be asked for again by an update.
    pub options: InstallOptions,
}

/// The options an install was given, as cargo records them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallOptions {
    pub features: Vec<String>,
    pub all_features: bool,
    pub no_default_features: bool,
    /// `release` unless the install said otherwise.
    pub profile: Option<String>,
    /// The target the crate was built for.
    pub target: Option<String>,
}

impl InstalledCrate {
    /// A name for this entry that tells two installs of the same crate apart: the install record
    /// can hold several entries of one crate name, at different versions or from different
    /// sources.
    pub fn id(&self) -> String {
        format!("{}@{} {}", self.name, self.version, self.source.id())
    }

    /// Whether this is the same install as `other`: one crate name, at one version, from one
    /// source.
    pub fn same_install(&self, other: &Self) -> bool {
        self.name == other.name && self.version == other.version && self.source == other.source
    }

    /// Whether `chosen` picks this install: by its whole identity, or by its name when `alone`
    /// says no other entry carries that name.
    pub fn picked(&self, chosen: &[String], alone: bool) -> bool {
        let id = self.id();
        chosen
            .iter()
            .any(|name| *name == id || (alone && *name == self.name))
    }

    /// Whether `query` occurs in the crate's name or in any of its executables, ignoring case.
    /// An empty query matches everything.
    pub fn matches(&self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return true;
        }
        self.name.to_lowercase().contains(&query)
            || self
                .bins
                .iter()
                .any(|bin| bin.to_lowercase().contains(&query))
    }
}

/// Where an installed crate was built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrateSource {
    /// A registry index, named by its URL.
    Registry(String),
    /// A git repository.
    Git(String),
    /// A local directory.
    Path(PathBuf),
    /// Anything else cargo wrote down: empty for records from before cargo noted the source.
    Other(String),
}

impl CrateSource {
    /// Whether the crate came from crates.io, from behind either of its two indexes.
    pub fn is_crates_io(&self) -> bool {
        matches!(self, Self::Registry(url) if is_crates_io(url))
    }

    /// What kind of source this is: `crates.io`, `registry`, `git`, `path`, or `common.other`.
    /// An empty source, from before cargo recorded one, is `crates.source.unknown`.
    pub fn kind(&self) -> String {
        match self {
            Self::Registry(url) if is_crates_io(url) => "crates.io".to_string(),
            Self::Registry(_) => "registry".to_string(),
            Self::Git(_) => "git".to_string(),
            Self::Path(_) => "path".to_string(),
            Self::Other(raw) if raw.is_empty() => tr!("crates.source.unknown"),
            Self::Other(_) => tr!("common.other"),
        }
    }

    /// The source as one string, for telling apart entries of the install record.
    pub fn id(&self) -> String {
        match self {
            Self::Registry(url) => format!("registry+{url}"),
            Self::Git(url) => format!("git+{url}"),
            Self::Path(path) => format!("path+{}", path.display()),
            Self::Other(raw) => raw.clone(),
        }
    }

    /// Where the crate came from beyond its kind: a mirror's URL, a repository, or a local
    /// directory. The crates.io index goes without saying, so there it is `None`.
    pub fn location(&self) -> Option<String> {
        match self {
            Self::Registry(url) => (!is_crates_io(url)).then(|| url.clone()),
            Self::Git(url) => Some(url.clone()),
            Self::Path(path) => Some(path.display().to_string()),
            Self::Other(raw) => (!raw.is_empty()).then(|| raw.clone()),
        }
    }
}

/// The default registry: the crates.io index itself, or its git form.
fn is_crates_io(url: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    match url.host_str() {
        Some("index.crates.io") => true,
        Some("github.com") => {
            matches!(
                url.path(),
                "/rust-lang/crates.io-index" | "/rust-lang/crates.io-index.git"
            ) || url.path().starts_with("/rust-lang/crates.io-index/")
        }
        _ => false,
    }
}

/// Reads the install record, sorted by crate name, then version and source.
///
/// A missing file means nothing was ever installed, not an error.
pub fn load(cargo_home: &Path) -> io::Result<Vec<InstalledCrate>> {
    let json = match fs::read_to_string(crates_json(cargo_home)) {
        Ok(json) => json,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return load_legacy(cargo_home);
        }
        Err(error) => return Err(error),
    };
    parse(&json)
}

/// Reads the record cargo kept in `.crates.toml` before `.crates2.json` took over; empty when
/// there is none either.
fn load_legacy(cargo_home: &Path) -> io::Result<Vec<InstalledCrate>> {
    match fs::read_to_string(crates_toml(cargo_home)) {
        Ok(text) => parse_legacy(&text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Parses the older record, a `[v1]` table from `<name> <version> (<source>)` to the executables
/// it installed. It says nothing of the options an install was given, so they stay at their
/// defaults.
fn parse_legacy(text: &str) -> io::Result<Vec<InstalledCrate>> {
    let root: toml::Value =
        toml::from_str(text).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let installs = root
        .get("v1")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing `v1` table"))?;

    let mut crates = BTreeMap::new();
    for (key, bins) in installs {
        let Some((name, version, source)) = parse_key(key) else {
            continue;
        };
        let source = source
            .as_deref()
            .map_or_else(|| CrateSource::Other(String::new()), parse_source);
        crates.insert(
            (name.clone(), version.clone(), source.id()),
            InstalledCrate {
                name,
                version,
                bins: bins
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(toml::Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
                source,
                options: InstallOptions::default(),
            },
        );
    }
    Ok(crates.into_values().collect())
}

/// The command that removes a crate cargo installed globally.
///
/// It runs the toolchain's own `cargo`, not the proxy on the `PATH`: asked to work while the
/// default toolchain is missing, the proxy installs it. And it runs in the Cargo home, so that
/// no project's configuration applies.
pub fn uninstall(cargo: &Path, cargo_home: &Path, name: &str) -> Invocation {
    Invocation::new(cargo, &["uninstall", name]).in_directory(cargo_home)
}

/// Parses the install record, sorted by crate name, then version and source.
pub fn parse(json: &str) -> io::Result<Vec<InstalledCrate>> {
    let root: Value = serde_json::from_str(json)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let installs = root
        .get("installs")
        .and_then(Value::as_object)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing `installs` object"))?;

    // Keyed by the whole install entry, not by the crate name: two installs of one crate name
    // can differ in version or in source, and both are shown and updated on their own.
    let mut crates = BTreeMap::new();
    for (key, install) in installs {
        let Some((name, version, source)) = parse_key(key) else {
            continue;
        };
        // A record from before cargo wrote a field down leaves it at its default.
        let text = |key: &str| install.get(key).and_then(Value::as_str).map(str::to_string);
        let flag = |key: &str| install.get(key).and_then(Value::as_bool).unwrap_or(false);
        let options = InstallOptions {
            features: install
                .get("features")
                .and_then(Value::as_array)
                .map(|features| {
                    features
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            all_features: flag("all_features"),
            no_default_features: flag("no_default_features"),
            profile: text("profile"),
            target: text("target"),
        };
        let source = source
            .as_deref()
            .map_or_else(|| CrateSource::Other(String::new()), parse_source);
        crates.insert(
            (name.clone(), version.clone(), source.id()),
            InstalledCrate {
                name,
                version,
                bins: strings(install.get("bins")),
                source,
                options,
            },
        );
    }
    Ok(crates.into_values().collect())
}

/// The strings in an array of the record; none when it is not there or not an array.
fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Splits an install key, `name version (source)`, into its parts.
///
/// The source is absent in records written before cargo started to note it.
fn parse_key(key: &str) -> Option<(String, String, Option<String>)> {
    let (name, rest) = key.trim().split_once(' ')?;
    let rest = rest.trim();
    let (version, source) = match rest.rsplit_once(" (") {
        Some((version, source)) => (version, Some(source.strip_suffix(')')?)),
        None => (rest, None),
    };
    if name.is_empty() || version.is_empty() {
        return None;
    }
    Some((
        name.to_string(),
        version.to_string(),
        source.map(str::to_string),
    ))
}

/// Reads a source reference, which cargo writes as `<kind>+<detail>`.
fn parse_source(raw: &str) -> CrateSource {
    let (kind, detail) = raw.split_once('+').unwrap_or(("", raw));
    match kind {
        // A registry is `registry+` behind a git index and `sparse+` behind a sparse one; the URL
        // is what tells crates.io from a mirror.
        "registry" | "sparse" => CrateSource::Registry(detail.to_string()),
        // Everything after `#` is the exact commit, which is noise next to the repository.
        "git" => CrateSource::Git(detail.split('#').next().unwrap_or(detail).to_string()),
        "path" => file_url_path(detail)
            .map(CrateSource::Path)
            .unwrap_or_else(|| CrateSource::Other(raw.to_string())),
        _ => CrateSource::Other(raw.to_string()),
    }
}

/// The local path in a `file://` URL, such as the one cargo writes for a `--path` install.
fn file_url_path(url: &str) -> Option<PathBuf> {
    Url::parse(url).ok()?.to_file_path().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "installs": {
        "ripgrep 14.1.1 (git+https://github.com/BurntSushi/ripgrep?branch=master#86f95c9daa)": {
          "version_req": null, "bins": ["rg"], "features": [], "all_features": false,
          "no_default_features": false, "profile": "release", "target": "aarch64-apple-darwin",
          "rustc": "rustc 1.100.0 (0ef1bc386 2026-11-09)\nbinary: rustc\nhost: aarch64-apple-darwin\n"
        },
        "cargo-expand 1.0.104 (sparse+https://index.crates.io/)": {"bins": ["cargo-expand"]},
        "cargo-rsproxy 1.0.0 (sparse+https://rsproxy.cn/index/)": {"bins": ["cargo-rsproxy"]},
        "cargo-bundle 0.9.0 (registry+https://github.com/rust-lang/crates.io-index)": {"bins": ["cargo-bundle"]},
        "anycms-ssg 0.1.0 (path+not-a-file-url)": {"bins": ["anycms", "anycms-ssg"]},
        "private-tool 0.1.0": null,
        "malformed": {"bins": ["x"]},
        "future-kind 1.0.0 (some+thing)": {"bins": []}
      }
    }"#;

    fn crate_(name: &str, version: &str, bins: &[&str], source: CrateSource) -> InstalledCrate {
        InstalledCrate {
            name: name.to_string(),
            version: version.to_string(),
            bins: bins.iter().map(|bin| bin.to_string()).collect(),
            source,
            options: InstallOptions::default(),
        }
    }

    #[test]
    fn an_install_s_options_are_read_and_absent_ones_left_at_their_defaults() {
        let crates = parse(SAMPLE).unwrap();

        // `ripgrep` is the one entry of the sample that carries them all.
        assert_eq!(
            crates.last().unwrap().options,
            InstallOptions {
                features: Vec::new(),
                all_features: false,
                no_default_features: false,
                profile: Some("release".into()),
                target: Some("aarch64-apple-darwin".into()),
            }
        );
        // A record that says nothing about them, as one written by an older cargo.
        assert_eq!(crates[1].options, InstallOptions::default());
    }

    #[test]
    fn an_install_s_extra_options_are_kept() {
        let crates = parse(
            r#"{"installs": {"tool 1.0.0 (sparse+https://index.crates.io/)": {
                "bins": ["tool"], "features": ["serde/derive", "color"], "all_features": false,
                "no_default_features": true, "profile": "dev", "target": "x86_64-unknown-linux-gnu"
            }}}"#,
        )
        .unwrap();

        assert_eq!(
            crates[0].options,
            InstallOptions {
                features: vec!["serde/derive".into(), "color".into()],
                all_features: false,
                no_default_features: true,
                profile: Some("dev".into()),
                target: Some("x86_64-unknown-linux-gnu".into()),
            }
        );
    }

    #[test]
    fn only_crates_io_either_way_round_counts_as_crates_io() {
        assert!(CrateSource::Registry("https://index.crates.io/".into()).is_crates_io());
        assert!(
            CrateSource::Registry("https://github.com/rust-lang/crates.io-index".into())
                .is_crates_io()
        );
        assert!(!CrateSource::Registry("https://rsproxy.cn/index/".into()).is_crates_io());
        assert!(!CrateSource::Other(String::new()).is_crates_io());
        assert!(
            !CrateSource::Git("https://github.com/rust-lang/crates.io-index".into()).is_crates_io()
        );
        // Only the repository itself, not one whose name merely starts the same.
        assert!(
            !CrateSource::Registry("https://github.com/rust-lang/crates.io-index-extra".into())
                .is_crates_io()
        );
    }

    #[test]
    fn every_kind_of_source_is_read_and_the_list_is_sorted_by_name() {
        let crates = parse(SAMPLE).unwrap();

        assert_eq!(
            crates,
            vec![
                crate_(
                    "anycms-ssg",
                    "0.1.0",
                    &["anycms", "anycms-ssg"],
                    CrateSource::Other("path+not-a-file-url".into())
                ),
                crate_(
                    "cargo-bundle",
                    "0.9.0",
                    &["cargo-bundle"],
                    CrateSource::Registry("https://github.com/rust-lang/crates.io-index".into())
                ),
                crate_(
                    "cargo-expand",
                    "1.0.104",
                    &["cargo-expand"],
                    CrateSource::Registry("https://index.crates.io/".into())
                ),
                crate_(
                    "cargo-rsproxy",
                    "1.0.0",
                    &["cargo-rsproxy"],
                    CrateSource::Registry("https://rsproxy.cn/index/".into())
                ),
                crate_(
                    "future-kind",
                    "1.0.0",
                    &[],
                    CrateSource::Other("some+thing".into())
                ),
                crate_(
                    "private-tool",
                    "0.1.0",
                    &[],
                    CrateSource::Other(String::new())
                ),
                InstalledCrate {
                    options: InstallOptions {
                        profile: Some("release".into()),
                        target: Some("aarch64-apple-darwin".into()),
                        ..InstallOptions::default()
                    },
                    ..crate_(
                        "ripgrep",
                        "14.1.1",
                        &["rg"],
                        CrateSource::Git(
                            "https://github.com/BurntSushi/ripgrep?branch=master".into()
                        )
                    )
                },
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_path_source_becomes_the_decoded_local_directory() {
        let crates = parse(
            r#"{"installs": {"site 1.0.0 (path+file:///Users/ada/work/site%20gen)": {"bins": ["site"]}}}"#,
        )
        .unwrap();

        assert_eq!(
            crates[0].source,
            CrateSource::Path(PathBuf::from("/Users/ada/work/site gen"))
        );
    }

    #[test]
    fn a_prerelease_version_is_kept_whole() {
        let crates = parse(
            r#"{"installs": {"tool 1.0.0-beta.2+build.3 (registry+https://index.crates.io/)": {"bins": ["tool"]}}}"#,
        )
        .unwrap();

        assert_eq!(crates[0].version, "1.0.0-beta.2+build.3");
    }

    #[test]
    fn a_source_has_a_kind_and_a_location_unless_it_is_crates_io() {
        let cases = [
            (
                CrateSource::Registry("https://github.com/rust-lang/crates.io-index".into()),
                "crates.io",
                None,
            ),
            (
                CrateSource::Registry("https://index.crates.io/".into()),
                "crates.io",
                None,
            ),
            (
                CrateSource::Registry("https://rsproxy.cn/index/".into()),
                "registry",
                Some("https://rsproxy.cn/index/"),
            ),
            (
                CrateSource::Registry("https://git.example.com/api/packages/404/cargo/".into()),
                "registry",
                Some("https://git.example.com/api/packages/404/cargo/"),
            ),
            (
                CrateSource::Git("https://github.com/a/b".into()),
                "git",
                Some("https://github.com/a/b"),
            ),
            (
                CrateSource::Path(PathBuf::from("/srv/tool")),
                "path",
                Some("/srv/tool"),
            ),
            (
                CrateSource::Other("some+thing".into()),
                "其他",
                Some("some+thing"),
            ),
            (CrateSource::Other(String::new()), "未知来源", None),
        ];
        for (source, kind, location) in cases {
            assert_eq!(source.kind(), kind, "{source:?}");
            assert_eq!(source.location().as_deref(), location, "{source:?}");
        }
    }

    #[test]
    fn a_query_matches_the_name_or_any_executable_ignoring_case() {
        let crates = parse(SAMPLE).unwrap();
        let (anycms, expand, bundle) = (&crates[0], &crates[2], &crates[1]);

        assert!(anycms.matches(""));
        assert!(anycms.matches("   "));
        assert!(anycms.matches("ANycms"));
        assert!(anycms.matches("SSG"));
        assert!(expand.matches("cargo-expand"));
        assert!(bundle.matches("bu"));

        assert!(!expand.matches("anycms"));
        assert!(!anycms.matches("nothing-like-this"));
    }

    #[test]
    fn a_document_without_installs_is_rejected() {
        assert_eq!(parse("{}").unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(parse("[]").unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn text_that_is_not_json_is_rejected() {
        let error = parse("{ not json").unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_missing_record_means_nothing_is_installed() {
        let cargo_home = Path::new("/nonexistent/rsup-cargo-home");

        assert_eq!(load(cargo_home).unwrap(), Vec::new());
    }

    #[test]
    fn uninstalling_runs_the_toolchain_s_cargo_in_the_cargo_home() {
        assert_eq!(
            uninstall(
                Path::new("/toolchain/bin/cargo"),
                Path::new("/srv/cargo"),
                "ripgrep"
            ),
            Invocation::new("/toolchain/bin/cargo", &["uninstall", "ripgrep"])
                .in_directory("/srv/cargo")
        );
    }

    #[test]
    fn the_record_lives_in_the_cargo_home() {
        assert_eq!(
            crates_json(Path::new("/srv/cargo")),
            PathBuf::from("/srv/cargo/.crates2.json")
        );
    }

    #[test]
    fn a_record_from_before_the_json_one_is_read_when_the_json_one_is_not_there() {
        let cargo_home =
            std::env::temp_dir().join(format!("rsup-crates-legacy-{}", std::process::id()));
        _ = fs::remove_dir_all(&cargo_home);
        fs::create_dir_all(&cargo_home).unwrap();
        fs::write(
            crates_toml(&cargo_home),
            "[v1]\n\"ripgrep 14.1.0 (registry+https://github.com/rust-lang/crates.io-index)\" = [\"rg\"]\n\"tool 0.2.0 (sparse+https://index.crates.io/)\" = [\"tool\", \"tool-helper\"]\n",
        )
        .unwrap();

        let crates = load(&cargo_home).unwrap();
        assert_eq!(
            crates,
            vec![
                crate_(
                    "ripgrep",
                    "14.1.0",
                    &["rg"],
                    CrateSource::Registry("https://github.com/rust-lang/crates.io-index".into())
                ),
                crate_(
                    "tool",
                    "0.2.0",
                    &["tool", "tool-helper"],
                    CrateSource::Registry("https://index.crates.io/".into())
                ),
            ],
            "the older record is read with the options an install was given left at their defaults"
        );

        // Once cargo writes the newer record, that is the one read.
        fs::write(
            crates_json(&cargo_home),
            r#"{"installs": {"just 1.59.0 (sparse+https://index.crates.io/)": {"bins": ["just"]}}}"#,
        )
        .unwrap();
        let crates = load(&cargo_home).unwrap();
        assert_eq!(crates.len(), 1);
        assert_eq!(crates[0].name, "just");

        fs::remove_dir_all(&cargo_home).unwrap();
    }

    #[test]
    fn the_older_record_lives_in_the_cargo_home_too() {
        assert_eq!(
            crates_toml(Path::new("/srv/cargo")),
            PathBuf::from("/srv/cargo/.crates.toml")
        );
    }

    #[test]
    fn two_installs_of_one_crate_name_are_both_kept_and_told_apart() {
        let crates = parse(
            r#"{"installs": {
                "tool 2.0.0 (sparse+https://index.crates.io/)": {"bins": ["tool"]},
                "tool 1.0.0 (git+https://github.com/example/tool?branch=main#abc)": {"bins": ["tool"]}
            }}"#,
        )
        .unwrap();

        assert_eq!(crates.len(), 2);
        assert_eq!(crates[0].version, "1.0.0");
        assert_eq!(crates[1].version, "2.0.0");
        assert_ne!(crates[0].id(), crates[1].id());
        assert_eq!(
            crates[0].id(),
            "tool@1.0.0 git+https://github.com/example/tool?branch=main"
        );
        assert_eq!(
            crates[1].id(),
            "tool@2.0.0 registry+https://index.crates.io/"
        );
    }
}
