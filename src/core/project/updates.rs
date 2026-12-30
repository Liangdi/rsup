//! Which dependencies have a newer version, by asking their registries, and the commands that
//! bring the lock file up to date.

use std::{cmp::Ordering, path::Path};

use semver::{Version, VersionReq};

use super::super::crate_updates::{self, Ask, Release};
use super::{Cargo, Dependency, Origin, Project, process::Invocation};
use crate::tr;

/// What a registry said of a dependency when it was last asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyUpdate {
    pub name: String,
    pub requirement: String,
    /// The version the lock file held when the registry was asked; `None` when it held none.
    pub locked: Option<String>,
    /// The newest version the requirement admits; `None` when the registry has none.
    pub compatible: Option<String>,
    /// The newest version the registry has, when the requirement does not admit it.
    pub latest: Option<String>,
}

impl DependencyUpdate {
    /// Whether this is what the registry said of `dependency`, by what was asked of it: the
    /// requirement, and the version the lock file held at the time.
    pub fn is_about(&self, dependency: &Dependency) -> bool {
        self.name == dependency.name
            && self.requirement == dependency.requirement
            && self.locked == dependency.locked
    }

    /// The version an update would take `locked` to, when it is a newer one.
    pub fn update_for<'a>(&'a self, locked: &'a str) -> Option<&'a str> {
        self.compatible
            .as_deref()
            .filter(|compatible| newer(compatible, locked))
    }
}

/// What asking the registries found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DependencyUpdates {
    /// What each registry said, in the order the dependencies are listed.
    pub found: Vec<DependencyUpdate>,
    /// How many dependencies were asked about.
    pub checked: usize,
    /// How many were passed over because no registry has them.
    pub skipped: usize,
    /// The dependencies that could not be asked about, each with the reason.
    pub failed: Vec<(String, String)>,
}

/// Whether `version` is newer than `installed`, as versions go.
pub fn newer(version: &str, installed: &str) -> bool {
    (|| {
        Some(
            Version::parse(version)
                .ok()?
                .cmp_precedence(&Version::parse(installed).ok()?)
                == Ordering::Greater,
        )
    })()
    .unwrap_or(false)
}

/// What a registry's releases offer a dependency.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Availability {
    /// The newest release the requirement admits; `None` when there is none.
    pub compatible: Option<String>,
    /// The newest stable release there is, when the requirement does not admit it. Unlike
    /// `compatible`, this is not filtered by the project's rustc.
    pub latest: Option<String>,
}

/// What `releases` offer a dependency that asks for `requirement`, in a project whose oldest
/// supported rustc is `msrv`.
///
/// What cargo would pick is gone by: a release is passed over when it is yanked, when it needs a
/// rustc newer than the project's, and when it is a pre-release the requirement does not ask for.
pub fn availability(
    releases: &[Release],
    requirement: &str,
    msrv: Option<&Version>,
) -> Result<Availability, String> {
    let requirement = VersionReq::parse(requirement)
        .map_err(|_| tr!("core.requirement.invalid", requirement = requirement))?;
    let admitted: Vec<&Release> = releases
        .iter()
        .filter(|release| !release.yanked && requirement.matches(&release.version))
        .collect();
    // The resolver takes the newest release the project's rustc can build, and the newest there is
    // once that is none of them.
    let compatible = newest(
        admitted
            .iter()
            .copied()
            .filter(|release| buildable(release, msrv)),
    )
    .or_else(|| newest(admitted.iter().copied()));
    let Some(compatible) = compatible else {
        return Ok(Availability::default());
    };
    // `latest` is what the registry has, whatever rustc the project asks for: it is only a hint
    // that a release beyond the requirement exists, not one cargo would pick under `msrv`.
    let whole = releases
        .iter()
        .filter(|release| !release.yanked && release.version.pre.is_empty());
    let latest =
        newest(whole).filter(|latest| latest.cmp_precedence(compatible) == Ordering::Greater);
    Ok(Availability {
        compatible: Some(compatible.to_string()),
        latest: latest.map(ToString::to_string),
    })
}

/// Whether a release says it builds with rustc `msrv`, where the project names one.
fn buildable(release: &Release, msrv: Option<&Version>) -> bool {
    msrv.is_none_or(|msrv| {
        release
            .rust_version
            .as_ref()
            .is_none_or(|needs| needs <= msrv)
    })
}

fn newest<'a>(releases: impl Iterator<Item = &'a Release>) -> Option<&'a Version> {
    releases.map(|release| &release.version).max()
}

/// Asks the registries which of a project's dependencies have a newer version.
///
/// Talks to the registries' sparse indexes over HTTP, through the proxy cargo would use, with the
/// token cargo would send: `credentials` is what `credentials.toml` holds, and `config` the
/// configuration the project is read under. A dependency that does not come from a registry is
/// passed over, and one that cannot be asked about is reported. Fails only when no request can be
/// made.
pub fn check(
    project: &Project,
    config: Option<&toml::Table>,
    credentials: Option<&toml::Table>,
) -> Result<DependencyUpdates, String> {
    let mut found = DependencyUpdates::default();
    let mut asked = Vec::new();
    for dependency in &project.dependencies {
        match where_to_ask(dependency, config, credentials) {
            Ok(Some(ask)) => asked.push((dependency, ask)),
            Ok(None) => found.skipped += 1,
            Err(reason) => found.failed.push((dependency.name.clone(), reason)),
        }
    }
    found.checked = asked.len();
    let answers = crate_updates::ask_indexes(
        &asked.iter().map(|(_, ask)| ask.clone()).collect::<Vec<_>>(),
        config,
    )?;
    for ((dependency, _), answer) in asked.iter().zip(answers) {
        let answer = answer.and_then(|releases| {
            availability(&releases, &dependency.requirement, project.msrv.as_ref())
        });
        match answer {
            Ok(available) => found.found.push(DependencyUpdate {
                name: dependency.name.clone(),
                requirement: dependency.requirement.clone(),
                locked: dependency.locked.clone(),
                compatible: available.compatible,
                latest: available.latest,
            }),
            Err(reason) => found.failed.push((dependency.name.clone(), reason)),
        }
    }
    Ok(found)
}

/// Where the registry that `dependency` comes from keeps its file for it, and the token cargo would
/// send there; `Ok(None)` when it does not come from a registry at all.
fn where_to_ask(
    dependency: &Dependency,
    config: Option<&toml::Table>,
    credentials: Option<&toml::Table>,
) -> Result<Option<Ask>, String> {
    match &dependency.origin {
        Origin::CratesIo => {
            let index = crate_updates::crates_io_index_file(&dependency.name, config)?;
            let token = crate_updates::crates_io_token(config, credentials);
            Ok(Some(Ask { index, token }))
        }
        Origin::Registry { source } => {
            // `sparse+` and `registry+` say which kind of index it is in front of its address.
            match source.strip_prefix("sparse+") {
                Some(index) => {
                    let file = crate_updates::registry_index_file(&dependency.name, index)?;
                    // The configuration is what names the registry, and a token is saved for a
                    // name; one that defines it nowhere has no token to send.
                    let token = crate_updates::registry_token(index, config, credentials);
                    Ok(Some(Ask { index: file, token }))
                }
                None => Err(tr!("core.crates.registry.not_sparse")),
            }
        }
        Origin::Git(_) | Origin::Path => Ok(None),
    }
}

/// The command that brings `dependency` up to date, as far as its requirement admits.
pub fn update(cargo: &Cargo, project: &Project, dependency: &Dependency) -> Invocation {
    let mut invocation = cargo.invocation(&["update"]);
    let mut args = Vec::new();
    // A package the lock file holds several versions of has to be told which of them are meant.
    let versions = project.locked_versions(dependency);
    let several = versions.len() > 1
        || project
            .lock
            .as_ref()
            .is_some_and(|lock| lock.versions_of(&dependency.name).len() > 1);
    let targets: Vec<String> = if several && !versions.is_empty() {
        versions
            .iter()
            .map(|version| format!("{}@{version}", dependency.name))
            .collect()
    } else {
        vec![dependency.name.clone()]
    };
    for target in targets {
        args.extend(["-p".to_string(), target]);
    }
    invocation.args.extend(args);
    invocation.in_directory(&project.root)
}

/// The command that brings every package of the lock file up to date, as far as the manifests
/// admit.
pub fn update_all(cargo: &Cargo, root: &Path) -> Invocation {
    cargo.invocation(&["update"]).in_directory(root)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use url::Url;

    use super::*;
    use crate::core::{
        crate_updates,
        project::{Kind, LockFile, Package},
    };

    /// `1.0.200 1.0.229* 2.0.1@1.75`: a trailing `*` marks a yanked release, and `@` what rustc a
    /// release says it needs.
    fn releases(list: &str) -> Vec<Release> {
        list.split_whitespace()
            .map(|word| {
                let (word, rust_version) = word
                    .split_once('@')
                    .map_or((word, None), |(word, needs)| (word, Some(needs)));
                Release {
                    version: Version::parse(word.trim_end_matches('*')).unwrap(),
                    yanked: word.ends_with('*'),
                    rust_version: rust_version.and_then(crate_updates::rust_version),
                }
            })
            .collect()
    }

    fn available(
        index: &str,
        requirement: &str,
        msrv: Option<&str>,
    ) -> Result<Availability, String> {
        let msrv = msrv.and_then(crate_updates::rust_version);
        availability(&releases(index), requirement, msrv.as_ref())
    }

    fn found(compatible: Option<&str>, latest: Option<&str>) -> Result<Availability, String> {
        Ok(Availability {
            compatible: compatible.map(str::to_string),
            latest: latest.map(str::to_string),
        })
    }

    #[test]
    fn the_compatible_version_is_the_newest_one_the_requirement_admits() {
        let cases = [
            // ("index", "requirement", "msrv", "compatible", "latest")
            (
                "1.0.200 1.0.229 2.0.1",
                "^1.0",
                None,
                Some("1.0.229"),
                Some("2.0.1"),
            ),
            // Nothing newer than what the requirement leads to.
            ("1.0.200 1.0.229", "^1.0", None, Some("1.0.229"), None),
            ("1.0.229", "^1.0", None, Some("1.0.229"), None),
            // A yanked release is passed over.
            (
                "1.0.200 1.0.229* 2.0.1",
                "^1.0",
                None,
                Some("1.0.200"),
                Some("2.0.1"),
            ),
            ("1.0.229*", "^1.0", None, None, None),
            // A pre-release is not pushed onto a stable requirement.
            (
                "1.0.200 1.1.0-beta.1 2.0.1",
                "^1.0",
                None,
                Some("1.0.200"),
                Some("2.0.1"),
            ),
            ("1.0.200 1.1.0-beta.1", "^1.0", None, Some("1.0.200"), None),
            // … but one that is asked for is, and the release that supersedes it is the latest.
            (
                "1.1.0-beta.2 1.1.0",
                "=1.1.0-beta.2",
                None,
                Some("1.1.0-beta.2"),
                Some("1.1.0"),
            ),
            // What the latest is does not depend on it being a major version.
            (
                "1.2.3 1.2.9 1.3.0",
                "~1.2.3",
                None,
                Some("1.2.9"),
                Some("1.3.0"),
            ),
            (
                "0.11.0 0.11.9 0.12.0",
                "^0.11",
                None,
                Some("0.11.9"),
                Some("0.12.0"),
            ),
            // A requirement that admits everything has nothing outside it.
            ("1.0.200 2.0.1", ">=1.0", None, Some("2.0.1"), None),
            ("0.1.0", "*", None, Some("0.1.0"), None),
            // Nothing the requirement admits.
            ("2.0.1", "^1.0", None, None, None),
            ("", "^1.0", None, None, None),
        ];
        for (index, requirement, msrv, compatible, latest) in cases {
            assert_eq!(
                available(index, requirement, msrv),
                found(compatible, latest),
                "index {index:?}, requirement {requirement}, msrv {msrv:?}"
            );
        }
    }

    #[test]
    fn a_release_the_project_s_rustc_cannot_build_is_passed_over_unless_it_is_all_there_is() {
        let index = "1.0.200@1.60 1.0.229@1.75 2.0.1@1.75";

        // A project that builds with rustc 1.70 is offered what 1.70 can build, while the newest
        // release in the registry is still reported as `latest` for the requirement hint.
        assert_eq!(
            available(index, "^1.0", Some("1.70")),
            found(Some("1.0.200"), Some("2.0.1"))
        );
        // One that says nothing of its rustc, or has a new enough one, is offered the newest.
        assert_eq!(
            available(index, "^1.0", Some("1.75")),
            found(Some("1.0.229"), Some("2.0.1"))
        );
        assert_eq!(
            available(index, "^1.0", None),
            found(Some("1.0.229"), Some("2.0.1"))
        );
        // A release that says nothing of the rustc it needs can be built by any.
        assert_eq!(
            available("1.0.200@1.60 1.0.229", "^1.0", Some("1.60")),
            found(Some("1.0.229"), None)
        );
        // Once nothing admitted can be built, the newest is what cargo would take.
        assert_eq!(
            available("1.0.229@1.75 1.0.230@1.76", "^1.0", Some("1.70")),
            found(Some("1.0.230"), None)
        );
    }

    #[test]
    fn a_requirement_that_is_not_one_says_so() {
        for requirement in ["not a req", "1..0", "^", ""] {
            assert_eq!(
                available("1.0.0", requirement, None).unwrap_err(),
                format!("版本要求 “{requirement}” 不是合法的语义化版本范围")
            );
        }
    }

    #[test]
    fn versions_are_compared_as_versions() {
        assert!(newer("1.0.229", "1.0.200"));
        assert!(newer("1.10.0", "1.9.0"));
        assert!(!newer("1.0.200", "1.0.229"));
        assert!(!newer("1.0.229", "1.0.229"));
        // Build metadata does not make a version newer.
        assert!(!newer("1.0.0+build.2", "1.0.0+build.1"));
        assert!(!newer("soon", "1.0.0"));
        assert!(!newer("1.0.0", "soon"));
    }

    /// What `app` and `lib` resolved their dependencies to.
    const LOCK: &str = r#"
[[package]]
name = "app"
version = "0.3.1"
dependencies = ["anyhow", "serde 1.0.219", "windows-sys 0.48.0 (registry+https://github.com/rust-lang/crates.io-index)", "windows-sys 0.52.0 (registry+https://github.com/rust-lang/crates.io-index)", "tool 1.2.0 (sparse+https://git.example.com/cargo/)"]
[[package]]
name = "lib"
version = "0.3.1"
dependencies = ["serde 1.0.200"]
[[package]]
name = "anyhow"
version = "1.0.100"
source = "registry+https://github.com/rust-lang/crates.io-index"
[[package]]
name = "serde"
version = "1.0.200"
source = "registry+https://github.com/rust-lang/crates.io-index"
[[package]]
name = "serde"
version = "1.0.219"
source = "registry+https://github.com/rust-lang/crates.io-index"
[[package]]
name = "windows-sys"
version = "0.48.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
[[package]]
name = "windows-sys"
version = "0.52.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
[[package]]
name = "tool"
version = "1.2.0"
source = "sparse+https://git.example.com/cargo/"
"#;

    /// The project of a lock file in which `app` and `lib` are its packages.
    fn project(lock: Option<&str>) -> Project {
        let member = |name: &str| Package {
            name: name.into(),
            version: "0.3.1".into(),
            edition: "2021".into(),
            rust_version: None,
            license: None,
            manifest: PathBuf::new(),
        };
        Project {
            root: PathBuf::from("/work/ws"),
            workspace_root: PathBuf::from("/work/ws"),
            package: None,
            members: vec![member("app"), member("lib")],
            dependencies: Vec::new(),
            lock: lock.map(|lock| {
                LockFile::parse(Path::new("/work/ws/Cargo.lock"), lock)
                    .expect("to read the lock file")
            }),
            msrv: None,
        }
    }

    fn dependency(name: &str, members: &[&str]) -> Dependency {
        Dependency {
            name: name.into(),
            requirement: "^1".into(),
            kinds: vec![Kind::Normal],
            origin: Origin::CratesIo,
            members: members.iter().map(|member| member.to_string()).collect(),
            locked: None,
        }
    }

    /// The cargo of a toolchain that has a rustc beside it.
    fn cargo() -> Cargo {
        Cargo {
            program: PathBuf::from("/toolchain/bin/cargo"),
            rustc: Some(PathBuf::from("/toolchain/bin/rustc")),
        }
    }

    fn config(text: &str) -> toml::Table {
        text.parse().unwrap()
    }

    #[test]
    fn a_dependency_of_a_private_registry_is_asked_there_with_the_token_saved_for_it() {
        let dependency = Dependency {
            name: "anycms-infer".into(),
            requirement: "^0.2.1".into(),
            kinds: vec![Kind::Normal],
            origin: Origin::Registry {
                source: "sparse+https://git.example.com/cargo/".into(),
            },
            members: vec!["app".into()],
            locked: Some("0.2.1".into()),
        };
        let file = "https://git.example.com/cargo/an/yc/anycms-infer";
        let written =
            config("[registries.example]\nindex = \"sparse+https://git.example.com/cargo/\"\n");
        let credentials = config("[registries.example]\ntoken = \"secret\"\n");

        assert_eq!(
            where_to_ask(&dependency, Some(&written), Some(&credentials)),
            Ok(Some(Ask {
                index: Url::parse(file).unwrap(),
                token: Some("secret".into()),
            }))
        );
        // Nothing saved for it: the registry is asked anonymously, and says so if it wants one.
        assert_eq!(
            where_to_ask(&dependency, Some(&written), None),
            Ok(Some(Ask {
                index: Url::parse(file).unwrap(),
                token: None,
            }))
        );
        // A configuration that names the index nowhere leaves no name to take a token for.
        assert_eq!(
            where_to_ask(&dependency, None, Some(&credentials)),
            Ok(Some(Ask {
                index: Url::parse(file).unwrap(),
                token: None,
            }))
        );
    }

    #[test]
    fn a_dependency_of_crates_io_is_asked_where_crates_io_is_mirrored() {
        let mut serde = dependency("serde", &["app"]);
        serde.origin = Origin::CratesIo;
        let config = config(
            "[source.crates-io]\nreplace-with = 'example'\n\
             [source.example]\nregistry = \"sparse+https://mirror.example.com/index/\"\n\
             [registries.example]\ntoken = \"secret\"\n",
        );

        assert_eq!(
            where_to_ask(&serde, Some(&config), None),
            Ok(Some(Ask {
                index: Url::parse("https://mirror.example.com/index/se/rd/serde").unwrap(),
                token: Some("secret".into()),
            }))
        );
        // Without a configuration there is crates.io itself, and no token saved for it.
        assert_eq!(
            where_to_ask(&serde, None, None),
            Ok(Some(Ask {
                index: Url::parse("https://index.crates.io/se/rd/serde").unwrap(),
                token: None,
            }))
        );
    }

    #[test]
    fn a_dependency_is_updated_by_name_once_the_lock_file_tells_which_it_is() {
        let cargo = cargo();
        let with_lock = project(Some(LOCK));

        // One package of that name in the lock file: the name is enough.
        assert_eq!(
            update(&cargo, &with_lock, &dependency("anyhow", &["app"])).args,
            ["update", "-p", "anyhow"]
        );
        // Several: each version the project uses is named, oldest first.
        assert_eq!(
            update(&cargo, &with_lock, &dependency("serde", &["app"])).args,
            ["update", "-p", "serde@1.0.219"]
        );
        assert_eq!(
            update(&cargo, &with_lock, &dependency("serde", &["app", "lib"])).args,
            ["update", "-p", "serde@1.0.200", "-p", "serde@1.0.219"]
        );
        assert_eq!(
            update(&cargo, &with_lock, &dependency("windows-sys", &["app"])).args,
            [
                "update",
                "-p",
                "windows-sys@0.48.0",
                "-p",
                "windows-sys@0.52.0"
            ]
        );
        // A dependency from another registry is updated the same way.
        let mut tool = dependency("tool", &["app"]);
        tool.origin = Origin::Registry {
            source: "sparse+https://git.example.com/cargo/".into(),
        };
        assert_eq!(
            update(&cargo, &with_lock, &tool).args,
            ["update", "-p", "tool"]
        );
        // Without a lock file there is nothing to tell, and the command runs in the project,
        // with the rustc of its toolchain.
        let command = update(&cargo, &project(None), &dependency("anyhow", &["app"]));
        assert_eq!(command.args, ["update", "-p", "anyhow"]);
        assert_eq!(command.directory.as_deref(), Some(Path::new("/work/ws")));
        assert_eq!(
            command.env,
            [("RUSTC".to_string(), "/toolchain/bin/rustc".into())]
        );
    }

    #[test]
    fn updating_everything_is_cargo_update_in_the_project() {
        assert_eq!(
            update_all(&cargo(), Path::new("/work/ws")),
            Invocation::new("/toolchain/bin/cargo", &["update"])
                .with_env("RUSTC", "/toolchain/bin/rustc")
                .in_directory("/work/ws")
        );
    }
}
