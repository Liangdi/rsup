//! What `cargo metadata --no-deps` says of a project: the packages of its workspace, and what
//! each of them depends on.
//!
//! Cargo is asked rather than the manifests being read, so that every way a manifest has of naming
//! a dependency (inherited from `[workspace.dependencies]`, renamed, platform-specific) comes out
//! the same way here as it does to cargo.

use std::path::PathBuf;

use serde_json::Value;

use super::{Dependency, Kind, Origin};
use crate::tr;

/// What a package says of itself in its manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub version: String,
    pub edition: String,
    /// The oldest rustc the package says it builds with.
    pub rust_version: Option<String>,
    pub license: Option<String>,
    pub manifest: PathBuf,
}

/// One package of the workspace, with what it depends on directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// How cargo names it among the workspace's default members.
    pub id: String,
    pub package: Package,
    /// One entry for every table and target each dependency is written under.
    pub dependencies: Vec<Dependency>,
}

/// The workspace a project belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    /// Where the workspace's own `Cargo.toml` and lock file are.
    pub root: PathBuf,
    /// The members a bare `cargo build` builds, by [`Member::id`].
    pub default_members: Vec<String>,
    pub packages: Vec<Member>,
}

/// The arguments that make cargo describe a workspace without resolving anything.
pub const ARGS: &[&str] = &["metadata", "--no-deps", "--format-version", "1"];

/// How cargo names the crates.io index, in either of its forms.
const CRATES_IO: [&str; 2] = [
    "registry+https://github.com/rust-lang/crates.io-index",
    "sparse+https://index.crates.io/",
];

/// Reads the workspace in cargo's answer to [`ARGS`].
pub fn parse(output: &str) -> Result<Workspace, String> {
    let value: Value = serde_json::from_str(output)
        .map_err(|error| tr!("core.metadata.unreadable", error = error))?;
    let packages = value
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| tr!("core.metadata.no_packages"))?;
    Ok(Workspace {
        root: PathBuf::from(
            value
                .get("workspace_root")
                .and_then(Value::as_str)
                .ok_or_else(|| tr!("core.metadata.no_workspace_root"))?,
        ),
        default_members: strings(value.get("workspace_default_members")),
        packages: packages.iter().map(member).collect::<Result<_, _>>()?,
    })
}

fn member(package: &Value) -> Result<Member, String> {
    let name = owned(package, "name").ok_or_else(|| tr!("core.metadata.nameless"))?;
    Ok(Member {
        id: owned(package, "id").ok_or_else(|| tr!("core.metadata.no_id", name = name))?,
        package: Package {
            name,
            version: owned(package, "version").unwrap_or_default(),
            edition: owned(package, "edition").unwrap_or_default(),
            rust_version: owned(package, "rust_version"),
            license: owned(package, "license"),
            manifest: PathBuf::from(owned(package, "manifest_path").unwrap_or_default()),
        },
        dependencies: package
            .get("dependencies")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(dependency)
            .collect(),
    })
}

/// One entry of a package's `dependencies`.
fn dependency(entry: &Value) -> Dependency {
    let source = entry
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let origin = if entry.get("path").is_some() {
        Origin::Path
    } else if let Some(url) = source.strip_prefix("git+") {
        Origin::Git(url.to_string())
    } else if source.is_empty() || CRATES_IO.contains(&source) {
        Origin::CratesIo
    } else {
        Origin::Registry {
            source: source.to_string(),
        }
    };
    Dependency {
        name: owned(entry, "name").unwrap_or_default(),
        requirement: owned(entry, "req").unwrap_or_default(),
        kinds: vec![match entry.get("kind").and_then(Value::as_str) {
            Some("build") => Kind::Build,
            Some("dev") => Kind::Dev,
            _ => Kind::Normal,
        }],
        origin,
        members: Vec::new(),
        locked: None,
    }
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn owned(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The workspace of the probe: a root package `app`, which depends on most things, and `lib`.
    fn workspace() -> Workspace {
        parse(
            r#"{
              "workspace_root": "/work/ws",
              "workspace_default_members": ["path+file:///work/ws/Cargo.toml#0.3.1", "path+file:///work/ws/crates/lib/Cargo.toml#0.3.1"],
              "packages": [
                {"id": "path+file:///work/ws/Cargo.toml#0.3.1", "name": "app", "version": "0.3.1",
                 "edition": "2024", "rust_version": "1.85", "license": "MIT",
                 "manifest_path": "/work/ws/Cargo.toml", "dependencies": [
                   {"name": "serde", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^1.0"},
                   {"name": "renamed_lib", "source": null, "req": "*", "path": "/work/local/pathdep"},
                   {"name": "tool", "source": "sparse+https://git.example.com/cargo/", "req": "^1.0", "registry": "https://git.example.com/cargo/"},
                   {"name": "thing", "source": "git+https://github.com/example/thing?branch=main#86f95c", "req": "^0.4"},
                   {"name": "cc", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^1", "kind": "build"},
                   {"name": "tempfile", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^3", "kind": "dev"},
                   {"name": "winapi", "source": "registry+https://github.com/rust-lang/crates.io-index", "req": "^0.3", "target": "cfg(windows)"}
                 ]},
                {"id": "path+file:///work/ws/crates/lib/Cargo.toml#0.3.1", "name": "lib", "version": "0.3.1",
                 "edition": "2021", "manifest_path": "/work/ws/crates/lib/Cargo.toml", "dependencies": []}
              ],
              "resolve": null
            }"#,
        )
        .expect("to read the workspace")
    }

    #[test]
    fn the_packages_are_read_with_what_they_say_of_themselves() {
        let workspace = workspace();

        assert_eq!(workspace.root, PathBuf::from("/work/ws"));
        assert_eq!(
            workspace.default_members,
            [
                "path+file:///work/ws/Cargo.toml#0.3.1",
                "path+file:///work/ws/crates/lib/Cargo.toml#0.3.1"
            ]
        );
        let names: Vec<&str> = workspace
            .packages
            .iter()
            .map(|member| member.package.name.as_str())
            .collect();
        assert_eq!(names, ["app", "lib"]);
        let app = &workspace.packages[0].package;
        assert_eq!(app.version, "0.3.1");
        assert_eq!(app.edition, "2024");
        assert_eq!(app.rust_version.as_deref(), Some("1.85"));
        assert_eq!(app.license.as_deref(), Some("MIT"));
        assert_eq!(app.manifest, PathBuf::from("/work/ws/Cargo.toml"));
        // What a package leaves out is not there.
        let lib = &workspace.packages[1].package;
        assert_eq!(lib.rust_version, None);
        assert_eq!(lib.license, None);
    }

    #[test]
    fn a_dependency_comes_from_wherever_cargo_says_it_does_and_in_whatever_way_it_is_used() {
        let workspace = workspace();
        assert_eq!(
            workspace.packages[0].id,
            "path+file:///work/ws/Cargo.toml#0.3.1"
        );

        let serde = dependency_in(&workspace, "serde");
        assert_eq!(serde.requirement, "^1.0");
        assert_eq!(serde.origin, Origin::CratesIo);
        assert_eq!(serde.kinds, [Kind::Normal]);

        let path = dependency_in(&workspace, "renamed_lib");
        assert_eq!(path.origin, Origin::Path);
        assert_eq!(path.requirement, "*");

        let registry = dependency_in(&workspace, "tool");
        assert_eq!(
            registry.origin,
            Origin::Registry {
                source: "sparse+https://git.example.com/cargo/".into()
            }
        );

        let git = dependency_in(&workspace, "thing");
        assert_eq!(
            git.origin,
            Origin::Git("https://github.com/example/thing?branch=main#86f95c".into())
        );

        assert_eq!(dependency_in(&workspace, "cc").kinds, [Kind::Build]);
        assert_eq!(dependency_in(&workspace, "tempfile").kinds, [Kind::Dev]);
    }

    fn dependency_in<'a>(workspace: &'a Workspace, name: &str) -> &'a Dependency {
        workspace.packages[0]
            .dependencies
            .iter()
            .find(|dependency| dependency.name == name)
            .unwrap_or_else(|| panic!("{name} is a dependency"))
    }

    #[test]
    fn an_answer_that_is_not_cargo_s_is_refused() {
        assert!(parse("not json").unwrap_err().contains("无法读取"));
        assert_eq!(
            parse(r#"{"packages": [], "resolve": null}"#).unwrap_err(),
            "cargo metadata 的输出里没有 workspace_root"
        );
        assert_eq!(
            parse(r#"{"workspace_root": "/w"}"#).unwrap_err(),
            "cargo metadata 的输出里没有 packages"
        );
        // Nothing is wrong with an empty workspace.
        let empty = parse(r#"{"workspace_root": "/w", "packages": []}"#).unwrap();
        assert!(empty.packages.is_empty());
        assert!(empty.default_members.is_empty());
    }
}
