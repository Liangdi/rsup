//! Where a dependency's version requirement is written in the manifests of a project, and how it
//! is written anew.
//!
//! What cargo metadata says of a requirement is cargo's spelling of it, not the manifest's: a file
//! that writes `0.12` is reported as `^0.12`, and the same requirement can be written as a plain
//! string, as an inline table, as a `[dependencies.foo]` table, under `[target.<cfg>]`, or once for
//! every member in `[workspace.dependencies]`. An upgrade has to write the entry the way whoever
//! wrote it did, so the entry is found by name in every table cargo reads and only the version in
//! it is replaced: the rest of the file, comments and order included, is left alone.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use semver::{Comparator, Op, Version, VersionReq};
use toml_edit::{DocumentMut, Item, TableLike};

use super::{Dependency, Kind, Project};
use crate::tr;

/// The tables of a manifest cargo reads dependencies from, in the order it looks at them.
const TABLES: [&str; 5] = [
    "dependencies",
    "dev-dependencies",
    "dev_dependencies",
    "build-dependencies",
    "build_dependencies",
];

/// One place a version requirement is written: a manifest, the table it lies in, and the word it
/// is written under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub manifest: PathBuf,
    /// The keys of the table the entry is in, from the root: `dependencies`, or
    /// `target.cfg(unix).dependencies`, or `workspace.dependencies`.
    pub table: Vec<String>,
    /// The key the entry is written under, which is the crate's own name only when it is not
    /// renamed.
    pub key: String,
    /// The requirement as the manifest writes it, and as it would write it.
    pub before: String,
    pub after: String,
}

/// A manifest that was written, with what it said before: enough to put it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub manifest: PathBuf,
    pub before: String,
    pub after: String,
}

/// An entry found in a manifest, before anything is written.
#[derive(Debug, Clone)]
struct Found {
    table: Vec<String>,
    key: String,
    /// The requirement as written; `None` when the entry takes it from `[workspace.dependencies]`.
    text: Option<String>,
    /// Whether the entry asks for the workspace's requirement rather than naming one.
    inherited: bool,
}

/// The change an upgrade to `version` would make to `dependency`'s requirement, in every manifest
/// that writes it. Nothing is written.
pub fn changes(
    project: &Project,
    dependency: &Dependency,
    version: &str,
) -> Result<Vec<Change>, String> {
    let target = Version::parse(version).map_err(|_| {
        tr!(
            "core.manifest.no_version",
            version = version,
            name = dependency.name
        )
    })?;
    let mut changes: Vec<Change> = Vec::new();
    let mut inherited: Vec<String> = Vec::new();
    // The names the workspace keeps the dependency under in `[workspace.dependencies]`: its own,
    // unless renamed there with `package`. A member inherits it under that name, so the member
    // asks for nothing recognizable by the dependency's own name alone.
    let aliases = workspace_aliases(project, dependency);
    for member in project
        .members
        .iter()
        .filter(|member| dependency.members.contains(&member.name))
    {
        let doc = read(&member.manifest)?;
        let found = entries(&doc, dependency, &[], &aliases);
        let mut here = matched(&found, dependency);
        // Even where the member also writes a requirement of its own somewhere, an entry that
        // takes the workspace's requirement names it too: the workspace manifest changes with
        // the members.
        inherited.extend(
            found
                .iter()
                .filter(|found| found.inherited)
                .map(|found| found.key.clone()),
        );
        if here.is_empty() {
            continue;
        }
        for found in here.drain(..) {
            let before = found.text.clone().unwrap_or_default();
            let after = upgrade_requirement(&before, &target)
                .or_else(|| upgrade_requirement(&dependency.requirement, &target))
                .ok_or_else(|| {
                    tr!(
                        "core.manifest.unwritable",
                        requirement = before,
                        name = dependency.name
                    )
                })?;
            changes.push(Change {
                manifest: member.manifest.clone(),
                table: found.table,
                key: found.key,
                before,
                after,
            });
        }
    }
    if !inherited.is_empty() {
        // The requirement these members ask for is written once, in the workspace's own manifest.
        let manifest = project.workspace_root.join("Cargo.toml");
        let doc = read(&manifest)?;
        let found = entries(
            &doc,
            dependency,
            &["workspace".to_string(), "dependencies".to_string()],
            &aliases,
        );
        let here: Vec<Found> = found
            .into_iter()
            .filter(|found| inherited.contains(&found.key) && found.text.is_some())
            .collect();
        for found in here {
            let before = found.text.clone().unwrap_or_default();
            let after = upgrade_requirement(&before, &target)
                .or_else(|| upgrade_requirement(&dependency.requirement, &target))
                .ok_or_else(|| {
                    tr!(
                        "core.manifest.unwritable",
                        requirement = before,
                        name = dependency.name
                    )
                })?;
            changes.push(Change {
                manifest: manifest.clone(),
                table: found.table,
                key: found.key,
                before,
                after,
            });
        }
    }
    changes.dedup_by(|one, other| {
        one.manifest == other.manifest && one.table == other.table && one.key == other.key
    });
    if changes.is_empty() {
        return Err(tr!(
            "core.manifest.not_found",
            name = dependency.name,
            manifest = project.workspace_root.join("Cargo.toml").display()
        ));
    }
    Ok(changes)
}

/// Writes the changes, one read and one write for each manifest. A manifest that cannot be written
/// puts back the ones already written, and the error says which one it was.
pub fn apply(changes: &[Change]) -> Result<Vec<Applied>, String> {
    let mut by_manifest: BTreeMap<&Path, Vec<&Change>> = BTreeMap::new();
    for change in changes {
        by_manifest
            .entry(change.manifest.as_path())
            .or_default()
            .push(change);
    }
    let mut applied = Vec::new();
    for (manifest, changes) in by_manifest {
        match write_one(manifest, &changes) {
            Ok(Some(one)) => applied.push(one),
            Ok(None) => {}
            Err(message) => {
                revert(&applied);
                return Err(message);
            }
        }
    }
    Ok(applied)
}

/// Puts back every manifest `apply` wrote, as long as it still says what `apply` left in it: a
/// file changed since is somebody else's work, and is left alone. The number put back is returned.
pub fn revert(applied: &[Applied]) -> usize {
    applied
        .iter()
        .filter(|one| {
            fs::read_to_string(&one.manifest).is_ok_and(|now| now == one.after)
                && store(&one.manifest, &one.before).is_ok()
        })
        .count()
}

/// Reads one manifest, makes its changes and writes it; `None` when it already says what the
/// changes ask for, in which case nothing is written and nothing has to be put back.
fn write_one(manifest: &Path, changes: &[&Change]) -> Result<Option<Applied>, String> {
    let before = fs::read_to_string(manifest).map_err(|error| {
        tr!(
            "core.manifest.unreadable",
            path = manifest.display(),
            error = error
        )
    })?;
    let mut doc = before.parse::<DocumentMut>().map_err(|error| {
        tr!(
            "core.manifest.invalid",
            path = manifest.display(),
            error = error
        )
    })?;
    for change in changes {
        let table = table_at(&mut doc, &change.table).ok_or_else(|| {
            tr!(
                "core.manifest.no_table",
                path = manifest.display(),
                table = change.table.join(".")
            )
        })?;
        let written = table.get(&change.key).map(|item| item.as_str().is_some());
        match written {
            // The requirement is the entry's whole value: `serde = "1.0"`.
            Some(true) => crate::core::config_toml::set_string(table, &change.key, &change.after),
            // It is the `version` of a table: `serde = { version = "1.0" }`, or `[dependencies.serde]`.
            Some(false) => {
                let item = table.get_mut(&change.key).ok_or_else(|| {
                    tr!(
                        "core.manifest.not_found",
                        name = change.key,
                        manifest = manifest.display()
                    )
                })?;
                let inner = item.as_table_like_mut().ok_or_else(|| {
                    tr!(
                        "core.manifest.no_table",
                        path = manifest.display(),
                        table = change.table.join(".")
                    )
                })?;
                crate::core::config_toml::set_string(inner, "version", &change.after);
            }
            None => {
                return Err(tr!(
                    "core.manifest.not_found",
                    name = change.key,
                    manifest = manifest.display()
                ));
            }
        }
    }
    let after = doc.to_string();
    if after == before {
        return Ok(None);
    }
    store(manifest, &after).map_err(|error| {
        tr!(
            "core.manifest.unwritable_file",
            path = manifest.display(),
            error = error
        )
    })?;
    Ok(Some(Applied {
        manifest: manifest.to_path_buf(),
        before,
        after,
    }))
}

/// Writes `text` where `path` is, through a file beside it of a name no other write uses, with
/// the permissions the manifest had, synced before it takes its place, so that a manifest is
/// never left half written.
fn store(path: &Path, text: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(path)
            .ok()
            .map(|meta| meta.permissions().mode() & 0o777)
    };
    #[cfg(not(unix))]
    let mode = None;
    crate::core::config_toml::write_new(path, text, mode)
}

fn read(path: &Path) -> Result<DocumentMut, String> {
    let text = fs::read_to_string(path).map_err(|error| {
        tr!(
            "core.manifest.unreadable",
            path = path.display(),
            error = error
        )
    })?;
    text.parse::<DocumentMut>().map_err(|error| {
        tr!(
            "core.manifest.invalid",
            path = path.display(),
            error = error
        )
    })
}

/// The table `path` names, from the root of the document.
fn table_at<'a>(doc: &'a mut DocumentMut, path: &[String]) -> Option<&'a mut dyn TableLike> {
    let mut item = doc.as_item_mut();
    for key in path {
        item = item.as_table_like_mut()?.get_mut(key)?;
    }
    item.as_table_like_mut()
}

/// The names `[workspace.dependencies]` uses for `dependency`: none when no entry stands for it.
fn workspace_aliases(project: &Project, dependency: &Dependency) -> Vec<String> {
    let manifest = project.workspace_root.join("Cargo.toml");
    let Ok(doc) = read(&manifest) else {
        return Vec::new();
    };
    let Some(table) = doc
        .get("workspace")
        .and_then(Item::as_table_like)
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(Item::as_table_like)
    else {
        return Vec::new();
    };
    table
        .iter()
        .filter(|(key, item)| names(key, item, dependency, &[]))
        .map(|(key, _)| key.to_string())
        .filter(|key| key != &dependency.name)
        .collect()
}

/// Every entry named `dependency` in the dependency tables of `doc`, plus those under `only` when
/// it is given. `aliases` are the other names an entry may go by.
fn entries(
    doc: &DocumentMut,
    dependency: &Dependency,
    only: &[String],
    aliases: &[String],
) -> Vec<Found> {
    let mut tables: Vec<(Vec<String>, &dyn TableLike)> = Vec::new();
    if only.is_empty() {
        for name in TABLES {
            if let Some(table) = doc.get(name).and_then(Item::as_table_like) {
                tables.push((vec![name.to_string()], table));
            }
        }
        if let Some(targets) = doc.get("target").and_then(Item::as_table_like) {
            for (target, item) in targets.iter() {
                let Some(inner) = item.as_table_like() else {
                    continue;
                };
                for name in TABLES {
                    if let Some(table) = inner.get(name).and_then(Item::as_table_like) {
                        tables.push((
                            vec!["target".to_string(), target.to_string(), name.to_string()],
                            table,
                        ));
                    }
                }
            }
        }
        if let Some(workspace) = doc.get("workspace").and_then(Item::as_table_like)
            && let Some(table) = workspace.get("dependencies").and_then(Item::as_table_like)
        {
            tables.push((
                vec!["workspace".to_string(), "dependencies".to_string()],
                table,
            ));
        }
    } else if let Some(table) = table_at_read(doc, only) {
        tables.push((only.to_vec(), table));
    }
    let mut found = Vec::new();
    for (path, table) in tables {
        for (key, item) in table.iter() {
            if !names(key, item, dependency, aliases) {
                continue;
            }
            let text = requirement(item);
            found.push(Found {
                table: path.clone(),
                key: key.to_string(),
                inherited: item
                    .as_table_like()
                    .and_then(|inner| inner.get("workspace"))
                    .and_then(Item::as_bool)
                    .unwrap_or(false),
                text,
            });
        }
    }
    found
}

fn table_at_read<'a>(doc: &'a DocumentMut, path: &[String]) -> Option<&'a dyn TableLike> {
    let mut item = doc.as_item();
    for key in path {
        item = item.as_table_like()?.get(key)?;
    }
    item.as_table_like()
}

/// Whether the entry under `key` is the crate `dependency` names, under its own name, under an
/// alias of the workspace table, or renamed with `package`.
fn names(key: &str, item: &Item, dependency: &Dependency, aliases: &[String]) -> bool {
    if key == dependency.name || aliases.iter().any(|alias| alias == key) {
        return true;
    }
    item.as_table_like()
        .and_then(|table| table.get("package"))
        .and_then(Item::as_str)
        == Some(dependency.name.as_str())
}

/// The requirement an entry writes, when it writes one.
fn requirement(item: &Item) -> Option<String> {
    if let Some(text) = item.as_str() {
        return Some(text.to_string());
    }
    item.as_table_like()
        .and_then(|table| table.get("version"))
        .and_then(Item::as_str)
        .map(str::to_string)
}

/// The entries that write the requirement the metadata reported.
fn matched(found: &[Found], dependency: &Dependency) -> Vec<Found> {
    let same: Vec<Found> = found
        .iter()
        .filter(|found| {
            found
                .text
                .as_deref()
                .is_some_and(|text| same_requirement(text, &dependency.requirement))
        })
        .cloned()
        .collect();
    if same.is_empty() {
        // Cargo spells the requirement its own way, and that spelling may be unparsable as it was
        // written: the entries that name one in the tables the dependency is used in are still the
        // ones meant, where entries for another use of it are not.
        return found
            .iter()
            .filter(|found| {
                found.text.is_some()
                    && dependency
                        .kinds
                        .iter()
                        .any(|kind| used_in(*kind, &found.table))
            })
            .cloned()
            .collect();
    }
    same
}

/// Whether a dependency used as `kind` is written in the table `table` names. The workspace table
/// is not one of these: what it writes is inherited by the members, not used by it.
fn used_in(kind: Kind, table: &[String]) -> bool {
    if table.first().map(String::as_str) == Some("workspace") {
        return false;
    }
    matches!(
        (kind, table.last().map(String::as_str)),
        (Kind::Normal, Some("dependencies"))
            | (Kind::Dev, Some("dev-dependencies" | "dev_dependencies"))
            | (
                Kind::Build,
                Some("build-dependencies" | "build_dependencies")
            )
    )
}

/// Whether two spellings of a requirement ask for the same versions.
fn same_requirement(one: &str, other: &str) -> bool {
    match (VersionReq::parse(one), VersionReq::parse(other)) {
        (Ok(one), Ok(other)) => one == other,
        _ => one.trim() == other.trim(),
    }
}

/// The requirement `text` with the numbers of `version` in it, keeping the way it is written: the
/// precision of its parts, its operator, and whether it had a caret at all. `None` when it would
/// not change, and when no faithful rewriting exists: a requirement that says `>=1.0` or `<2` is
/// not one an upgrade could move by writing numbers in it.
pub fn upgrade_requirement(text: &str, version: &Version) -> Option<String> {
    let asked = VersionReq::parse(text).ok()?;
    if asked.comparators.is_empty() {
        return None;
    }
    let mut comparators = Vec::with_capacity(asked.comparators.len());
    for comparator in asked.comparators {
        comparators.push(moved(comparator, version)?);
    }
    let mut rewritten = VersionReq { comparators }.to_string();
    // Cargo parses a bare `1.2` as `^1.2` and prints it back with the caret it did not have.
    if rewritten.starts_with('^') && !text.starts_with('^') {
        rewritten.remove(0);
    }
    (rewritten != text).then_some(rewritten)
}

/// Whether the requirement pins what it asks for: `=1.2.3` asks for that version alone, `1.2.*`
/// for that line alone, and `<2` or `<=2` for everything below, which no version can be written
/// into. An upgrade can still write one of them, but it changes what whoever wrote it decided.
pub fn pinned(requirement: &str) -> bool {
    VersionReq::parse(requirement).is_ok_and(|asked| {
        asked.comparators.iter().any(|comparator| {
            matches!(
                comparator.op,
                Op::Exact | Op::Less | Op::LessEq | Op::Wildcard
            )
        })
    })
}

/// One comparator of a requirement, with the numbers of `version`.
fn moved(mut comparator: Comparator, version: &Version) -> Option<Comparator> {
    match comparator.op {
        Op::Wildcard => {
            // `1.*` keeps the parts the requirement's operator drops.
            comparator.major = version.major;
            if comparator.minor.is_some() {
                comparator.minor = Some(version.minor);
            }
            if comparator.patch.is_some() {
                comparator.patch = Some(version.patch);
            }
            comparator.pre = semver::Prerelease::EMPTY;
        }
        Op::Exact | Op::Tilde | Op::Caret => {
            comparator.major = version.major;
            comparator.minor = comparator.minor.map(|_| version.minor);
            comparator.patch = comparator.patch.map(|_| version.patch);
            comparator.pre = if comparator.patch.is_some() {
                version.pre.clone()
            } else {
                semver::Prerelease::EMPTY
            };
        }
        // A range, a bound without a top, or an operator cargo adds later: a version cannot be
        // written into it without saying something else than what was asked.
        _ => return None,
    }
    Some(comparator)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::project::{Kind, Origin, Package};
    use std::fs;

    /// A directory of one's own for a test, among the temporary ones.
    fn scratch(tag: &str) -> PathBuf {
        static MADE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rsup-manifest-{tag}-{}-{}",
            std::process::id(),
            MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("to make the directory of the test");
        dir
    }

    fn package(root: &Path, name: &str) -> Package {
        Package {
            name: name.to_string(),
            version: "0.1.0".to_string(),
            edition: "2024".to_string(),
            rust_version: None,
            license: None,
            manifest: root.join(name).join("Cargo.toml"),
        }
    }

    fn project(root: &Path, members: Vec<Package>) -> Project {
        Project {
            root: root.to_path_buf(),
            workspace_root: root.to_path_buf(),
            package: members.first().cloned(),
            members,
            dependencies: Vec::new(),
            lock: None,
            msrv: None,
            resolver: super::super::Resolver::Three,
        }
    }

    fn dependency(name: &str, requirement: &str, members: &[&str]) -> Dependency {
        Dependency {
            name: name.to_string(),
            requirement: requirement.to_string(),
            kinds: vec![Kind::Normal],
            origin: Origin::CratesIo,
            members: members.iter().map(|name| (*name).to_string()).collect(),
            locked: Some("1.0.100".to_string()),
        }
    }

    fn written(root: &Path, name: &str, text: &str) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Cargo.toml"), text).unwrap();
    }

    fn read_back(root: &Path, name: &str) -> String {
        fs::read_to_string(root.join(name).join("Cargo.toml")).unwrap()
    }

    /// The numbers of the version go in, the way the requirement was written stays: `1` stays one
    /// part, `0.12` stays two, and a caret appears only where one was.
    #[test]
    fn a_requirement_keeps_its_precision() {
        let parse = |text: &str| Version::parse(text).unwrap();
        for (text, version, expected) in [
            ("1.0.100", "1.0.229", Some("1.0.229")),
            ("^1.0.0", "1.0.229", Some("^1.0.229")),
            ("1", "2.0.1", Some("2")),
            ("^1", "2.0.1", Some("^2")),
            ("0.12", "0.13.5", Some("0.13")),
            ("^0.12", "0.13.5", Some("^0.13")),
            ("~1.2.3", "1.3.0", Some("~1.3.0")),
            ("~1.2", "1.3.0", Some("~1.3")),
            ("=1.2.3", "1.3.0", Some("=1.3.0")),
            ("1.2.*", "1.3.0", Some("1.3.*")),
            ("1.*", "2.0.0", Some("2.*")),
            // Nothing to write.
            ("^1.0", "1.0.100", None),
            ("1.0.100", "1.0.100", None),
            // No faithful rewriting.
            ("*", "1.0.0", None),
            (">=1.0", "2.0.0", None),
            ("<2", "1.0.0", None),
            (">1.0, <2.0", "1.5.0", None),
        ] {
            assert_eq!(
                upgrade_requirement(text, &parse(version)).as_deref(),
                expected,
                "{text} → {version}"
            );
        }
    }

    /// When cargo's spelling of a requirement matches no entry as written, the entry meant is the
    /// one in the table the dependency is used in, not another entry for the same crate.
    #[test]
    fn what_matches_no_requirement_as_written_is_narrowed_to_the_use_it_is_for() {
        let root = scratch("narrowed");
        written(
            &root,
            "app",
            "[package]\nname = \"app\"\n\n[dependencies]\nserde = \"1.0\"\n\n[dev-dependencies]\nserde = \"2.0\"\n",
        );
        let project = project(&root, vec![package(&root, "app")]);
        let dependency = dependency("serde", "^1", &["app"]);

        let changes = changes(&project, &dependency, "2.0.1").unwrap();
        assert_eq!(changes.len(), 1, "only the normal dependency is changed");
        assert_eq!(changes[0].table, vec!["dependencies".to_string()]);
        assert_eq!(
            (changes[0].before.as_str(), changes[0].after.as_str()),
            ("1.0", "2.0")
        );

        fs::remove_dir_all(root).unwrap();
    }

    /// The requirements that pin a version, and those that only say what is asked for, are told
    /// apart.
    #[test]
    fn a_pinned_requirement_is_recognised() {
        for (requirement, expected) in [
            ("=1.2.3", true),
            ("1.2.*", true),
            ("1.*", true),
            // `*` names no version at all: there is nothing for an upgrade to write.
            ("*", false),
            ("<2", true),
            ("<=2.0", true),
            ("^1.2", false),
            ("1.2", false),
            ("~1.2", false),
            (">=1.0", false),
        ] {
            assert_eq!(pinned(requirement), expected, "{requirement}");
        }
    }

    /// A requirement written as a plain string is replaced in place, and the rest of the file,
    /// comments and order included, is left as it was.
    #[test]
    fn a_plain_requirement_is_written_where_it_stands() {
        let root = scratch("plain");
        written(
            &root,
            "app",
            "# what it is\n[package]\nname = \"app\"\n\n[dependencies]\nserde = \"1.0\" # json\nanyhow = \"1\"\n",
        );
        let project = project(&root, vec![package(&root, "app")]);
        let dependency = dependency("serde", "^1.0", &["app"]);

        let changes = changes(&project, &dependency, "2.0.1").unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].table, vec!["dependencies".to_string()]);
        assert_eq!(changes[0].before, "1.0");
        assert_eq!(changes[0].after, "2.0");

        apply(&changes).unwrap();
        assert_eq!(
            read_back(&root, "app"),
            "# what it is\n[package]\nname = \"app\"\n\n[dependencies]\nserde = \"2.0\" # json\nanyhow = \"1\"\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// An inline table, a `[dependencies.foo]` table, a renamed entry and a `[target]` table are
    /// all found, and only their version changes.
    #[test]
    fn every_way_of_writing_an_entry_is_found() {
        let root = scratch("forms");
        written(
            &root,
            "app",
            "[package]\nname = \"app\"\n\n\
             [dependencies]\n\
             serde = { version = \"1.0\", features = [\"derive\"] }\n\n\
             [dependencies.parking_lot]\n\
             version = \"0.4\"\n\
             features = [\"deadlock_detection\"]\n\n\
             [dev-dependencies]\n\
             m1 = { package = \"my-package\", version = \"0.1.1\" }\n\n\
             [target.'cfg(unix)'.dependencies]\n\
             libc = \"0.2\"\n",
        );
        let project = project(&root, vec![package(&root, "app")]);

        let inline = changes(&project, &dependency("serde", "^1.0", &["app"]), "2.0.1").unwrap();
        assert_eq!(inline[0].key, "serde");
        assert_eq!(inline[0].after, "2.0");

        let table = changes(
            &project,
            &dependency("parking_lot", "^0.4", &["app"]),
            "0.5.2",
        )
        .unwrap();
        assert_eq!(table[0].table, vec!["dependencies".to_string()]);
        assert_eq!(table[0].key, "parking_lot");
        assert_eq!(table[0].after, "0.5");

        // Renamed: the key is the rename, the entry is known by its `package`.
        let renamed = changes(
            &project,
            &dependency("my-package", "^0.1.1", &["app"]),
            "0.2.0",
        )
        .unwrap();
        assert_eq!(renamed[0].key, "m1");
        assert_eq!(renamed[0].before, "0.1.1");
        assert_eq!(renamed[0].after, "0.2.0");

        let target = changes(&project, &dependency("libc", "^0.2", &["app"]), "0.3.1").unwrap();
        assert_eq!(
            target[0].table,
            vec![
                "target".to_string(),
                "cfg(unix)".to_string(),
                "dependencies".to_string()
            ]
        );
        assert_eq!(target[0].after, "0.3");

        let all: Vec<Change> = inline
            .into_iter()
            .chain(table)
            .chain(renamed)
            .chain(target)
            .collect();
        apply(&all).unwrap();
        assert_eq!(
            read_back(&root, "app"),
            "[package]\nname = \"app\"\n\n\
             [dependencies]\n\
             serde = { version = \"2.0\", features = [\"derive\"] }\n\n\
             [dependencies.parking_lot]\n\
             version = \"0.5\"\n\
             features = [\"deadlock_detection\"]\n\n\
             [dev-dependencies]\n\
             m1 = { package = \"my-package\", version = \"0.2.0\" }\n\n\
             [target.'cfg(unix)'.dependencies]\n\
             libc = \"0.3\"\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    /// A requirement written once in `[workspace.dependencies]` is written there, once, however
    /// many members ask for it.
    #[test]
    fn an_inherited_requirement_is_written_in_the_workspace_manifest() {
        let root = scratch("inherited");
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"one\", \"two\"]\n\n[workspace.dependencies]\nserde = \"1.0\"\n",
        )
        .unwrap();
        written(
            &root,
            "one",
            "[package]\nname = \"one\"\n\n[dependencies]\nserde.workspace = true\n",
        );
        written(
            &root,
            "two",
            "[package]\nname = \"two\"\n\n[dependencies]\nserde = { workspace = true }\n",
        );
        let project = project(&root, vec![package(&root, "one"), package(&root, "two")]);
        let dependency = dependency("serde", "^1.0", &["one", "two"]);

        let changes = changes(&project, &dependency, "2.0.1").unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].manifest, root.join("Cargo.toml"));
        assert_eq!(
            changes[0].table,
            vec!["workspace".to_string(), "dependencies".to_string()]
        );

        apply(&changes).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("Cargo.toml")).unwrap(),
            "[workspace]\nmembers = [\"one\", \"two\"]\n\n[workspace.dependencies]\nserde = \"2.0\"\n"
        );
        // The members still ask the workspace for it.
        assert!(read_back(&root, "one").contains("serde.workspace = true"));
        fs::remove_dir_all(root).unwrap();
    }

    /// A member that both inherits the requirement and writes one of its own, and a workspace that
    /// keeps the dependency under a name of its own: the workspace manifest is written as well.
    #[test]
    fn an_inherited_requirement_is_written_beside_a_direct_one_and_under_a_renamed_key() {
        let root = scratch("inherited-mixed");
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"one\"]\n\n[workspace.dependencies]\nserde = \"1.0\"\nmy_serde = { package = \"serde\", version = \"1.0\" }\n",
        )
        .unwrap();
        written(
            &root,
            "one",
            "[package]\nname = \"one\"\n\n[dependencies]\nserde.workspace = true\nmy_serde = { workspace = true }\n\n[target.'cfg(unix)'.dependencies]\nserde = \"1.0\"\n",
        );
        let project = project(&root, vec![package(&root, "one")]);
        let dependency = dependency("serde", "^1.0", &["one"]);

        let changes = changes(&project, &dependency, "2.0.1").unwrap();

        // The member's own entry and both entries of the workspace table.
        assert_eq!(changes.len(), 3, "{changes:?}");
        let workspace_manifest = root.join("Cargo.toml");
        let member_manifest = root.join("one").join("Cargo.toml");
        let written = |manifest: &std::path::Path, key: &str| {
            changes
                .iter()
                .any(|change| change.manifest == manifest && change.key == key)
        };
        assert!(written(&workspace_manifest, "serde"), "{changes:?}");
        assert!(written(&workspace_manifest, "my_serde"), "{changes:?}");
        assert!(written(&member_manifest, "serde"), "{changes:?}");
        apply(&changes).unwrap();
        let workspace = fs::read_to_string(root.join("Cargo.toml")).unwrap();
        assert!(workspace.contains("serde = \"2.0\""), "{workspace}");
        assert!(
            workspace.contains("my_serde = { package = \"serde\", version = \"2.0\" }"),
            "{workspace}"
        );
        assert!(read_back(&root, "one").contains("serde = \"2.0\""));
        fs::remove_dir_all(root).unwrap();
    }

    /// Two members asking for the same requirement are two manifests, each written.
    #[test]
    fn every_member_that_writes_the_requirement_is_written() {
        let root = scratch("members");
        written(
            &root,
            "one",
            "[package]\nname = \"one\"\n\n[dependencies]\nserde = \"1.0\"\n",
        );
        written(
            &root,
            "two",
            "[package]\nname = \"two\"\n\n[dependencies]\nserde = \"1.0\"\n",
        );
        let project = project(&root, vec![package(&root, "one"), package(&root, "two")]);
        let dependency = dependency("serde", "^1.0", &["one", "two"]);

        let changes = changes(&project, &dependency, "2.0.1").unwrap();
        assert_eq!(changes.len(), 2);
        apply(&changes).unwrap();
        assert!(read_back(&root, "one").contains("serde = \"2.0\""));
        assert!(read_back(&root, "two").contains("serde = \"2.0\""));
        fs::remove_dir_all(root).unwrap();
    }

    /// A manifest written by an upgrade is put back when the update after it fails, and is left
    /// alone when somebody else has written it since.
    #[test]
    fn a_written_manifest_can_be_put_back() {
        let root = scratch("revert");
        let before = "[dependencies]\nserde = \"1.0\"\n";
        written(&root, "app", before);
        let project = project(&root, vec![package(&root, "app")]);
        let dependency = dependency("serde", "^1.0", &["app"]);

        let applied = apply(&changes(&project, &dependency, "2.0.1").unwrap()).unwrap();
        assert!(read_back(&root, "app").contains("serde = \"2.0\""));
        assert_eq!(revert(&applied), 1);
        assert_eq!(read_back(&root, "app"), before);

        // Written again, then changed by hand: the revert steps back.
        let applied = apply(&changes(&project, &dependency, "2.0.1").unwrap()).unwrap();
        fs::write(
            root.join("app").join("Cargo.toml"),
            "[dependencies]\nserde = \"3\"\n",
        )
        .unwrap();
        assert_eq!(revert(&applied), 0);
        assert!(read_back(&root, "app").contains("serde = \"3\""));
        fs::remove_dir_all(root).unwrap();
    }

    /// An entry that names no version, and one that is not in the manifest at all, are reported
    /// rather than skipped.
    #[test]
    fn a_requirement_that_cannot_be_written_is_reported() {
        let root = scratch("cannot");
        written(
            &root,
            "app",
            "[dependencies]\npathdep = { path = \"../pathdep\" }\n",
        );
        let project = project(&root, vec![package(&root, "app")]);

        let none = changes(&project, &dependency("serde", "^1.0", &["app"]), "2.0.1").unwrap_err();
        assert!(none.contains("serde"), "{none}");

        let path = changes(&project, &dependency("pathdep", "*", &["app"]), "2.0.1").unwrap_err();
        assert!(path.contains("pathdep"), "{path}");
        fs::remove_dir_all(root).unwrap();
    }
}
