//! What a workspace's lock file holds: which version of each package is in use.
//!
//! The file is only read. A dependency the file does not know yet has no version, and the
//! commands that bring a lock file up to date are the only ones that write it.

use std::path::{Path, PathBuf};

use toml::Value;

use super::{Dependency, Origin};
use crate::tr;

/// How cargo names the crates.io index in a lock file, in either of its forms.
const CRATES_IO: [&str; 2] = [
    "registry+https://github.com/rust-lang/crates.io-index",
    "sparse+https://index.crates.io/",
];

/// A workspace's `Cargo.lock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockFile {
    pub path: PathBuf,
    packages: Vec<Locked>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Locked {
    name: String,
    version: String,
    /// `None` for a package that lives in a local directory, a workspace's own among them.
    source: Option<String>,
    /// What it depends on, as cargo writes it: `name`, `name version`, or `name version (source)`.
    dependencies: Vec<Reference>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Reference {
    name: String,
    version: Option<String>,
    source: Option<String>,
}

impl LockFile {
    /// Reads the lock file at `path`.
    pub fn read(path: &Path) -> Result<Self, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|error| tr!("core.lock.unreadable", path = path.display(), error = error))?;
        Self::parse(path, &content)
    }

    /// Reads the lock file at `path` from its `content`.
    pub fn parse(path: &Path, content: &str) -> Result<Self, String> {
        let table: toml::Table = content
            .parse()
            .map_err(|error: toml::de::Error| tr!("core.lock.invalid", error = error))?;
        let packages = table
            .get("package")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(locked)
            .collect::<Result<_, _>>()?;
        Ok(Self {
            path: path.to_path_buf(),
            packages,
        })
    }

    /// The version of `dependency` that the package called `name`, at `version`, uses: the newest
    /// where it uses several. `None` when the file does not hold that package at that version, or
    /// no version of the dependency.
    pub fn locked(&self, name: &str, version: &str, dependency: &Dependency) -> Option<String> {
        let mut versions = self.locked_all(name, version, dependency);
        versions.sort_by(|a, b| by_version(a, b));
        versions.pop()
    }

    /// Every version of `dependency` the package called `name`, at `version`, uses, oldest first.
    pub fn locked_all(&self, name: &str, version: &str, dependency: &Dependency) -> Vec<String> {
        let Some(package) = self.packages.iter().find(|package| {
            package.name == name && package.version == version && package.source.is_none()
        }) else {
            return Vec::new();
        };
        package
            .dependencies
            .iter()
            .filter(|reference| reference.name == dependency.name)
            .filter(|reference| {
                reference
                    .source
                    .as_deref()
                    .is_none_or(|source| suits(source, &dependency.origin))
            })
            .filter_map(|reference| match &reference.version {
                Some(version) => Some(version.clone()),
                // Written by name alone, because the file normally holds only one package of that
                // name; where it holds several, the one from the dependency's source is meant.
                None => {
                    let same: Vec<&Locked> = self
                        .packages
                        .iter()
                        .filter(|package| package.name == reference.name)
                        .collect();
                    let suited: Vec<&Locked> = same
                        .iter()
                        .copied()
                        .filter(|package| package_suits(package, &dependency.origin))
                        .collect();
                    match suited.as_slice() {
                        [] if same.len() == 1 => Some(same[0].version.clone()),
                        [] => None,
                        many => many
                            .iter()
                            .copied()
                            .max_by(|a, b| by_version(&a.version, &b.version))
                            .map(|package| package.version.clone()),
                    }
                }
            })
            .collect()
    }

    /// How many packages the file holds, a package at two versions counting for two.
    pub fn len(&self) -> usize {
        self.packages.len()
    }

    /// Every version of `dependency` the file holds from where the dependency comes, oldest
    /// first: a version only a transitive package uses is included too.
    pub fn versions_of_dependency(&self, dependency: &Dependency) -> Vec<String> {
        let mut versions: Vec<String> = self
            .packages
            .iter()
            .filter(|package| {
                package.name == dependency.name && package_suits(package, &dependency.origin)
            })
            .map(|package| package.version.clone())
            .collect();
        versions.sort_by(|a, b| by_version(a, b));
        versions.dedup();
        versions
    }

    /// Every version of the package called `name` the file holds.
    #[cfg(test)]
    pub fn versions_of(&self, name: &str) -> Vec<String> {
        let mut versions: Vec<String> = self
            .packages
            .iter()
            .filter(|package| package.name == name)
            .map(|package| package.version.clone())
            .collect();
        versions.sort_by(|a, b| by_version(a, b));
        versions.dedup();
        versions
    }
}

fn locked(package: &Value) -> Result<Locked, String> {
    let text = |key: &str| {
        package
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let name = text("name").ok_or_else(|| tr!("core.lock.nameless"))?;
    let version = text("version").ok_or_else(|| tr!("core.lock.no_version", name = name))?;
    Ok(Locked {
        name,
        version,
        source: text("source"),
        dependencies: package
            .get("dependencies")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(reference)
            .collect(),
    })
}

/// `name`, `name version`, or `name version (source)`, as cargo writes what a package depends on.
fn reference(text: &str) -> Reference {
    let (head, source) = match text.rsplit_once(" (") {
        Some((head, rest)) => (head, Some(rest.trim_end_matches(')').to_string())),
        None => (text, None),
    };
    match head.split_once(' ') {
        Some((name, version)) => Reference {
            name: name.to_string(),
            version: Some(version.to_string()),
            source,
        },
        None => Reference {
            name: head.to_string(),
            version: None,
            source,
        },
    }
}

/// How two versions stand to each other, the older first; equal where either is no version.
fn by_version(a: &str, b: &str) -> std::cmp::Ordering {
    semver::Version::parse(a)
        .ok()
        .zip(semver::Version::parse(b).ok())
        .map_or(std::cmp::Ordering::Equal, |(a, b)| a.cmp_precedence(&b))
}

/// Where a registry's index is, without the `sparse+` or `registry+` in front of its address.
fn address(source: &str) -> &str {
    source
        .split_once('+')
        .map_or(source, |(_, address)| address)
}

/// Whether a package of the lock file comes from where a dependency with `origin` comes from.
fn package_suits(package: &Locked, origin: &Origin) -> bool {
    match &package.source {
        Some(source) => suits(source, origin),
        // A package in a local directory has no source in the lock file.
        None => matches!(origin, Origin::Path),
    }
}

/// Whether a package from `source` is where a dependency with `origin` comes from.
fn suits(source: &str, origin: &Origin) -> bool {
    match origin {
        Origin::CratesIo => CRATES_IO.contains(&source),
        Origin::Registry { source: own } => address(source) == address(own),
        // What a manifest names of a git dependency leaves the revision out; the lock file has it.
        Origin::Git(url) => source.strip_prefix("git+").is_some_and(|found| {
            found.split('#').next() == Some(url.split('#').next().unwrap_or(url))
        }),
        // A package that lives in a local directory comes from nowhere.
        Origin::Path => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &str = r#"
# This file is automatically @generated by Cargo.
version = 4

[[package]]
name = "app"
version = "0.3.1"
dependencies = [
 "anyhow",
 "pathdep",
 "serde 1.0.219",
 "thing 0.4.0 (git+https://github.com/example/thing?branch=main#86f95c9daa)",
 "tool 1.2.0 (sparse+https://git.example.com/cargo/)",
 "windows-sys 0.48.0 (registry+https://github.com/rust-lang/crates.io-index)",
 "windows-sys 0.52.0 (registry+https://github.com/rust-lang/crates.io-index)",
]

[[package]]
name = "lib"
version = "0.3.1"
dependencies = [
 "serde 1.0.200",
]

[[package]]
name = "anyhow"
version = "1.0.100"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "pathdep"
version = "0.1.0"

[[package]]
name = "serde"
version = "1.0.200"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "serde"
version = "1.0.219"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "thing"
version = "0.4.0"
source = "git+https://github.com/example/thing?branch=main#86f95c9daa"

[[package]]
name = "tool"
version = "1.2.0"
source = "sparse+https://git.example.com/cargo/"

[[package]]
name = "windows-sys"
version = "0.48.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "windows-sys"
version = "0.52.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;

    fn lock() -> LockFile {
        LockFile::parse(Path::new("/work/ws/Cargo.lock"), LOCK).expect("to read the lock file")
    }

    fn dependency(name: &str, origin: Origin) -> Dependency {
        Dependency {
            name: name.into(),
            requirement: "^1".into(),
            kinds: Vec::new(),
            origin,
            members: Vec::new(),
            locked: None,
        }
    }

    #[test]
    fn a_package_s_dependencies_are_the_versions_it_uses() {
        let lock = lock();
        let crates_io = Origin::CratesIo;
        // Two versions of serde are locked; each package has the one it uses.
        assert_eq!(
            lock.locked("app", "0.3.1", &dependency("serde", crates_io.clone())),
            Some("1.0.219".into())
        );
        assert_eq!(
            lock.locked("lib", "0.3.1", &dependency("serde", crates_io.clone())),
            Some("1.0.200".into())
        );
        // Written by name alone, because the file holds one version of it.
        assert_eq!(
            lock.locked("app", "0.3.1", &dependency("anyhow", crates_io.clone())),
            Some("1.0.100".into())
        );
        // A package of a local directory, a git repository and another registry.
        assert_eq!(
            lock.locked("app", "0.3.1", &dependency("pathdep", Origin::Path)),
            Some("0.1.0".into())
        );
        assert_eq!(
            lock.locked(
                "app",
                "0.3.1",
                &dependency(
                    "thing",
                    Origin::Git("https://github.com/example/thing?branch=main".into())
                )
            ),
            Some("0.4.0".into())
        );
        assert_eq!(
            lock.locked(
                "app",
                "0.3.1",
                &dependency(
                    "tool",
                    Origin::Registry {
                        source: "sparse+https://git.example.com/cargo/".into()
                    }
                )
            ),
            Some("1.2.0".into())
        );
        // Where a dependency comes from decides which of the packages of that name is meant.
        assert_eq!(
            lock.locked(
                "app",
                "0.3.1",
                &dependency(
                    "tool",
                    Origin::Registry {
                        source: "sparse+https://other.example.com/cargo/".into()
                    }
                )
            ),
            None
        );
    }

    #[test]
    fn what_the_file_does_not_hold_has_no_version() {
        let lock = lock();
        let serde = dependency("serde", Origin::CratesIo);

        // A package at a version the file does not know: the manifest moved on since.
        assert_eq!(lock.locked("app", "0.4.0", &serde), None);
        assert_eq!(lock.locked("elsewhere", "0.3.1", &serde), None);
        assert_eq!(
            lock.locked("lib", "0.3.1", &dependency("anyhow", Origin::CratesIo)),
            None
        );
        assert_eq!(
            lock.locked("app", "0.3.1", &dependency("clap", Origin::CratesIo)),
            None
        );
        // A registry package is not a package of the workspace.
        assert_eq!(lock.locked("serde", "1.0.219", &serde), None);
    }

    #[test]
    fn every_version_of_a_package_is_listed_oldest_first() {
        let lock = lock();

        assert_eq!(
            lock.versions_of("windows-sys"),
            ["0.48.0".to_string(), "0.52.0".to_string()]
        );
        assert_eq!(lock.versions_of("serde"), ["1.0.200", "1.0.219"]);
        assert_eq!(lock.versions_of("app"), ["0.3.1"]);
        assert_eq!(lock.len(), 10);
        assert!(lock.versions_of("clap").is_empty());
    }

    #[test]
    fn the_versions_of_a_dependency_are_all_those_from_its_own_source() {
        let lock = LockFile::parse(
            Path::new("/w/Cargo.lock"),
            r#"
[[package]]
name = "tool"
version = "1.0.0"
source = "sparse+https://a.example/index/"

[[package]]
name = "tool"
version = "1.2.0"
source = "sparse+https://a.example/index/"

[[package]]
name = "tool"
version = "2.0.0"
source = "sparse+https://b.example/index/"
"#,
        )
        .unwrap();

        assert_eq!(
            lock.versions_of_dependency(&dependency(
                "tool",
                Origin::Registry {
                    source: "sparse+https://a.example/index/".into()
                }
            )),
            ["1.0.0", "1.2.0"]
        );
    }

    #[test]
    fn a_file_that_is_not_a_lock_file_is_refused() {
        let broken = LockFile::parse(Path::new("/w/Cargo.lock"), "[package\n").unwrap_err();
        assert!(
            broken.starts_with("Cargo.lock 不是合法的 TOML："),
            "{broken}"
        );
        assert_eq!(
            LockFile::parse(
                Path::new("/w/Cargo.lock"),
                r#"[[package]]
version = "1.0.0"
"#
            )
            .unwrap_err(),
            "Cargo.lock 里有不带名字的包"
        );
        assert_eq!(
            LockFile::parse(
                Path::new("/w/Cargo.lock"),
                r#"[[package]]
name = "a"
"#
            )
            .unwrap_err(),
            "Cargo.lock 里的 a 没有版本号"
        );
        assert_eq!(
            LockFile::parse(Path::new("/w/Cargo.lock"), "")
                .unwrap()
                .packages,
            Vec::new()
        );
    }

    #[test]
    fn a_versionless_reference_of_a_name_with_several_packages_follows_its_source() {
        let lock = LockFile::parse(
            Path::new("/w/Cargo.lock"),
            r#"
[[package]]
name = "app"
version = "1.0.0"
dependencies = ["tool"]

[[package]]
name = "tool"
version = "1.0.0"
source = "sparse+https://a.example/index/"

[[package]]
name = "tool"
version = "2.0.0"
source = "sparse+https://b.example/index/"
"#,
        )
        .unwrap();

        assert_eq!(
            lock.locked(
                "app",
                "1.0.0",
                &dependency(
                    "tool",
                    Origin::Registry {
                        source: "sparse+https://b.example/index/".into()
                    }
                )
            ),
            Some("2.0.0".into())
        );
        assert_eq!(
            lock.locked(
                "app",
                "1.0.0",
                &dependency(
                    "tool",
                    Origin::Registry {
                        source: "sparse+https://a.example/index/".into()
                    }
                )
            ),
            Some("1.0.0".into())
        );
        // No package of that name is from where the dependency comes: nothing is guessed.
        assert_eq!(
            lock.locked(
                "app",
                "1.0.0",
                &dependency(
                    "tool",
                    Origin::Registry {
                        source: "sparse+https://c.example/index/".into()
                    }
                )
            ),
            None
        );
    }

    #[test]
    fn a_reference_reads_the_same_whatever_cargo_left_out_of_it() {
        assert_eq!(
            reference("serde"),
            Reference {
                name: "serde".into(),
                version: None,
                source: None,
            }
        );
        assert_eq!(
            reference("serde 1.0.219"),
            Reference {
                name: "serde".into(),
                version: Some("1.0.219".into()),
                source: None,
            }
        );
        assert_eq!(
            reference("tool 1.2.0 (sparse+https://git.example.com/cargo/)"),
            Reference {
                name: "tool".into(),
                version: Some("1.2.0".into()),
                source: Some("sparse+https://git.example.com/cargo/".into()),
            }
        );
    }
}
