//! The dependency tree, as `cargo tree` prints it.

use std::{ops::Range, path::Path, time::Duration};

use super::{
    Cargo, failure,
    process::{self, Invocation},
};

/// How long `cargo tree` may take: it reads the manifest of every package of the graph, and
/// fetches those a git repository or a local directory holds.
const TIMEOUT: Duration = Duration::from_secs(60);

/// One package of the tree, and how deep it hangs below the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// `0` for the project itself, `1` for what it depends on directly.
    pub depth: usize,
    pub name: String,
    pub version: String,
    /// What `cargo tree` puts in brackets: `proc-macro`, or where a package of a directory or a
    /// git repository lives.
    pub detail: Option<String>,
    /// Whether `cargo tree` left the package's dependencies out, having shown them above.
    pub repeated: bool,
}

/// What one run of `cargo tree` printed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tree {
    /// From the root down, each package right under its parent.
    pub entries: Vec<Entry>,
    /// How many different packages there are, wherever they hang in the tree.
    pub packages: usize,
    /// Whether what the packages are developed and tested with is in the tree.
    pub with_dev: bool,
}

/// The command that prints the tree of the project in `root`.
///
/// `--locked` keeps it from writing the lock file: a project without one is refused rather than
/// given one by a view.
pub fn invocation(cargo: &Cargo, root: &Path, with_dev: bool) -> Invocation {
    let mut invocation = cargo.invocation(&["tree", "--locked", "--prefix", "depth"]);
    if !with_dev {
        // The kinds cargo shows unless told otherwise are normal, build and dev.
        invocation
            .args
            .extend(["--edges".into(), "normal,build".into()]);
    }
    invocation.in_directory(root)
}

/// The tree of the project in `root`, by running cargo in it; `Err` says why it could not.
pub fn read(cargo: &Cargo, root: &Path, with_dev: bool) -> Result<Tree, String> {
    let output = process::run_within(&invocation(cargo, root, with_dev), TIMEOUT)
        .map_err(|error| error.to_string())?;
    if !output.success {
        return Err(failure(&output.stderr));
    }
    Ok(parse(&output.stdout, with_dev))
}

/// Reads what `cargo tree --prefix depth` printed.
pub fn parse(output: &str, with_dev: bool) -> Tree {
    let entries: Vec<Entry> = output.lines().filter_map(entry).collect();
    let mut packages: Vec<(&str, &str)> = entries
        .iter()
        .map(|entry| (entry.name.as_str(), entry.version.as_str()))
        .collect();
    packages.sort_unstable();
    packages.dedup();
    Tree {
        packages: packages.len(),
        entries,
        with_dev,
    }
}

/// Where in `entries` the packages whose name has `query` in it are, and those that lead to
/// them: a package stays when one of its own dependencies is among them.
///
/// What comes back is in the order of `entries`, so each package still follows its parent.
pub fn matching(entries: &[Entry], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    let parents = parents(entries);
    let mut kept: Vec<bool> = entries
        .iter()
        .map(|entry| lower_case(&entry.name).text.contains(&query))
        .collect();
    // A package that is kept keeps its parent: the last one looked at above it.
    for below in (0..entries.len()).rev() {
        if kept[below]
            && let Some(parent) = parents[below]
        {
            kept[parent] = true;
        }
    }
    (0..entries.len()).filter(|at| kept[*at]).collect()
}

/// `name` cut where `query` is in it: its runs from the start, each with whether the query is
/// what is in it. The query is looked for as in [`matching`], so it is in every package that a
/// filter keeps for its own name, and in none of those it keeps as the way down to one.
pub fn hits<'a>(name: &'a str, query: &str) -> Vec<(&'a str, bool)> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return vec![(name, false)];
    }
    let lower = lower_case(name);
    let mut runs: Vec<(&str, bool)> = Vec::new();
    // Where in `name` the run that is still to be added begins.
    let mut open = 0;
    for (found, _) in lower.text.match_indices(&query) {
        let (start, end) = (
            lower.character(found).start,
            lower.character(found + query.len() - 1).end,
        );
        if open < start {
            runs.push((&name[open..start], false));
        }
        runs.push((&name[start..end], true));
        open = end;
    }
    if open < name.len() {
        runs.push((&name[open..], false));
    }
    runs
}

/// A name in lower case, character by character, with the way from its bytes back to the
/// characters of the name.
struct LowerCase {
    text: String,
    /// Where in `text` the lower case of each character of the name is.
    places: Vec<Range<usize>>,
    /// Where in the name each of its characters is.
    characters: Vec<Range<usize>>,
}

/// `name` in lower case, lowercased one character at a time, so that a byte of the result can
/// be traced back to the character it came from, however long either is.
fn lower_case(name: &str) -> LowerCase {
    let mut lower = LowerCase {
        text: String::with_capacity(name.len()),
        places: Vec::with_capacity(name.len()),
        characters: Vec::with_capacity(name.len()),
    };
    for (at, character) in name.char_indices() {
        let of_character: String = character.to_lowercase().collect();
        lower
            .places
            .push(lower.text.len()..lower.text.len() + of_character.len());
        lower.text.push_str(&of_character);
        lower.characters.push(at..at + character.len_utf8());
    }
    lower
}

impl LowerCase {
    /// The character of the name whose lower case has byte `at` of [`Self::text`].
    fn character(&self, at: usize) -> Range<usize> {
        self.places
            .iter()
            .position(|place| place.contains(&at))
            .map_or(0..0, |at| self.characters[at].clone())
    }
}

/// A name for each entry that stays the same while a filter shows only some of them: the names
/// from the root down to it, with siblings of one name told apart by the order they come in.
///
/// A version is not part of it, so a package that is updated keeps the name of its row.
pub fn keys(entries: &[Entry]) -> Vec<String> {
    let mut keys: Vec<String> = Vec::with_capacity(entries.len());
    // What is still open to take a dependency, innermost last, with the name of its row.
    let mut open: Vec<(usize, String)> = Vec::new();
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for entry in entries {
        while open.last().is_some_and(|(depth, _)| *depth >= entry.depth) {
            open.pop();
        }
        let base = match open.last() {
            Some((_, parent)) => format!("{parent}/{}", entry.name),
            None => entry.name.clone(),
        };
        let count = seen.entry(base.clone()).or_insert(0);
        *count += 1;
        let key = if *count == 1 {
            base
        } else {
            format!("{base}#{count}")
        };
        keys.push(key.clone());
        open.push((entry.depth, key));
    }
    keys
}

/// The entry each entry hangs under, by where it is in `entries`.
fn parents(entries: &[Entry]) -> Vec<Option<usize>> {
    let mut parents = vec![None; entries.len()];
    // What is still open to take a dependency, innermost last.
    let mut open: Vec<(usize, usize)> = Vec::new();
    for (at, entry) in entries.iter().enumerate() {
        let first = open
            .iter()
            .position(|(depth, _)| *depth >= entry.depth)
            .unwrap_or(open.len());
        open.truncate(first);
        parents[at] = open.last().map(|(_, parent)| *parent);
        open.push((entry.depth, at));
    }
    parents
}

/// `0notes v0.3.2 (/work/notes)`: the depth, right in front of the package as `cargo tree`
/// names it.
fn entry(line: &str) -> Option<Entry> {
    let line = line.trim();
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let depth = line[..digits].parse().ok()?;
    let rest = line[digits..].trim_start();
    let (rest, repeated) = rest
        .strip_suffix(" (*)")
        .map_or((rest, false), |rest| (rest, true));
    let (name, rest) = rest.split_once(" v")?;
    // The detail starts right after the version; a path inside it may hold " (" of its own.
    let (version, detail) = match rest.split_once(" (") {
        Some((version, detail)) if detail.ends_with(')') => {
            (version, Some(detail.trim_end_matches(')').to_string()))
        }
        _ => (rest, None),
    };
    Some(Entry {
        depth,
        name: name.to_string(),
        version: version.to_string(),
        detail,
        repeated,
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    const PRINTED: &str = "\
0app v0.3.1 (/work/ws/crates/app)
1anyhow v1.0.100
1serde v1.0.229
2serde_core v1.0.229
2serde_derive v1.0.229 (proc-macro)
3proc-macro2 v1.0.97
4unicode-ident v1.0.18
3quote v1.0.40
4proc-macro2 v1.0.97 (*)
1tool v1.2.0 (sparse+https://git.example.com/cargo/)
1thing v0.4.0 (git+https://github.com/example/thing?branch=main#86f95c9daa)
";

    /// What `cargo tree --locked --prefix depth --edges normal,build` printed for a project
    /// with eight dependencies.
    const PRINTED_BY_CARGO: &str = "\
0notes v0.3.2 (/work/notes)
1anyhow v1.0.90
1chrono v0.4.38
2iana-time-zone v0.1.65
3core-foundation-sys v0.8.7
2num-traits v0.2.19
3autocfg v1.5.1
1clap v4.5.20
2clap_builder v4.5.20
3anstream v0.6.21
4anstyle v1.0.14
4anstyle-parse v0.2.7
5utf8parse v0.2.2
4anstyle-query v1.1.5
4colorchoice v1.0.5
4is_terminal_polyfill v1.70.2
4utf8parse v0.2.2
3anstyle v1.0.14
3clap_lex v0.7.7
3strsim v0.11.1
2clap_derive v4.5.18 (proc-macro)
3heck v0.5.0
3proc-macro2 v1.0.107
4unicode-ident v1.0.27
3quote v1.0.47
4proc-macro2 v1.0.107 (*)
3syn v2.0.119
4proc-macro2 v1.0.107 (*)
4quote v1.0.47 (*)
4unicode-ident v1.0.27
1rand v0.8.8
2libc v0.2.191
2rand_chacha v0.3.1
3ppv-lite86 v0.2.21
4zerocopy v0.8.66
3rand_core v0.6.4
4getrandom v0.2.17
5cfg-if v1.0.5
5libc v0.2.191
2rand_core v0.6.4 (*)
1serde v1.0.229
2serde_core v1.0.229
2serde_derive v1.0.229 (proc-macro)
3proc-macro2 v1.0.107 (*)
3quote v1.0.47 (*)
3syn v3.0.10
4proc-macro2 v1.0.107 (*)
4quote v1.0.47 (*)
4unicode-ident v1.0.27
1serde_json v1.0.128
2itoa v1.0.19
2memchr v2.8.3
2ryu v1.0.23
2serde v1.0.229 (*)
1toml v0.8.19
2serde v1.0.229 (*)
2serde_spanned v0.6.9
3serde v1.0.229 (*)
2toml_datetime v0.6.11
3serde v1.0.229 (*)
2toml_edit v0.22.27
3indexmap v2.14.2
4equivalent v1.0.3
4hashbrown v0.17.2
3serde v1.0.229 (*)
3serde_spanned v0.6.9 (*)
3toml_datetime v0.6.11 (*)
3toml_write v0.1.2
3winnow v0.7.15
";

    /// The lines `cargo tree` added for the same project without `--edges`.
    const PRINTED_WITH_DEV: &str = "\
1tempfile v3.10.1
2cfg-if v1.0.5
2fastrand v2.5.0
2rustix v0.38.44
3bitflags v2.13.2
3errno v0.3.15
4libc v0.2.191
3libc v0.2.191
";

    /// What is read of one line: how deep, which package, and what is in brackets.
    fn shape(entry: &Entry) -> (usize, &str, &str, Option<&str>, bool) {
        (
            entry.depth,
            entry.name.as_str(),
            entry.version.as_str(),
            entry.detail.as_deref(),
            entry.repeated,
        )
    }

    #[test]
    fn a_tree_as_cargo_prints_it_is_read_in_full() {
        let tree = parse(PRINTED_BY_CARGO, false);

        assert_eq!(tree.entries.len(), 69);
        assert_eq!(
            tree.packages, 49,
            "libc and utf8parse each hang in it twice"
        );
        assert!(!tree.with_dev);
        // The project itself is the root, where its manifest is; the last line is read as well as
        // the first.
        assert_eq!(
            shape(&tree.entries[0]),
            (0, "notes", "0.3.2", Some("/work/notes"), false)
        );
        assert_eq!(
            shape(&tree.entries[68]),
            (3, "winnow", "0.7.15", None, false)
        );
        // A proc macro says what it is; a package shown before says that its dependencies are
        // left out, and nothing else is taken for either.
        assert_eq!(
            shape(&tree.entries[20]),
            (2, "clap_derive", "4.5.18", Some("proc-macro"), false)
        );
        assert_eq!(
            shape(&tree.entries[25]),
            (4, "proc-macro2", "1.0.107", None, true)
        );
        assert_eq!(
            (0..69)
                .filter(|at| tree.entries[*at].repeated)
                .collect::<Vec<_>>(),
            [25, 27, 28, 39, 43, 44, 46, 47, 53, 55, 57, 59, 64, 65, 66]
        );
        assert_eq!(
            (0..69)
                .filter(|at| tree.entries[*at].detail.is_some())
                .collect::<Vec<_>>(),
            [0, 20, 42]
        );
        // No package hangs below one that is not a row above it.
        for pair in tree.entries.windows(2) {
            assert!(pair[1].depth <= pair[0].depth + 1);
        }

        // What the packages are developed with comes as lines at the end, under the project.
        let with_dev = parse(&format!("{PRINTED_BY_CARGO}\n{PRINTED_WITH_DEV}"), true);
        assert_eq!(with_dev.entries.len(), 77);
        assert_eq!(with_dev.packages, 54);
        assert_eq!(
            shape(&with_dev.entries[69]),
            (1, "tempfile", "3.10.1", None, false)
        );
        assert_eq!(
            shape(&with_dev.entries[76]),
            (3, "libc", "0.2.191", None, false)
        );
    }

    #[test]
    fn a_query_on_a_tree_as_cargo_prints_it_keeps_the_way_down_to_what_it_names() {
        let entries = parse(PRINTED_BY_CARGO, false).entries;

        // clap with what it is made of, and the project it all hangs under.
        assert_eq!(matching(&entries, "clap"), [0, 7, 8, 18, 20]);
        // utf8parse hangs in two places, both under anstream: the way down to each is kept, and
        // anstyle in between, which nothing that matches depends on, is not.
        assert_eq!(matching(&entries, "UTF8PARSE"), [0, 7, 8, 9, 11, 12, 16]);
        assert_eq!(matching(&entries, "notes"), [0]);
        assert!(matching(&entries, "nothing-of-that-name").is_empty());
    }

    #[test]
    fn the_query_is_cut_out_of_a_name_as_often_as_it_is_in_it() {
        // Nothing to look for leaves the name whole.
        assert_eq!(hits("clap_builder", ""), [("clap_builder", false)]);
        assert_eq!(hits("clap_builder", "  "), [("clap_builder", false)]);
        // Where it is, with what is around it, in the order of the name; the name as it is
        // written, however the query is.
        assert_eq!(
            hits("clap_builder", "clap"),
            [("clap", true), ("_builder", false)]
        );
        assert_eq!(hits("clap_lex", "lex"), [("clap_", false), ("lex", true)]);
        assert_eq!(hits("Clap", "CLAP"), [("Clap", true)]);
        assert_eq!(hits("clap", " clap "), [("clap", true)]);
        // Each time it is in it, and not on top of itself.
        assert_eq!(
            hits("proc-macro2", "o"),
            [
                ("pr", false),
                ("o", true),
                ("c-macr", false),
                ("o", true),
                ("2", false)
            ]
        );
        assert_eq!(hits("aaa", "aa"), [("aa", true), ("a", false)]);
        // What is not in the name leaves it whole, as it does the way down to a match.
        assert_eq!(hits("anyhow", "clap"), [("anyhow", false)]);
        // Characters that take more than one byte, in the name or in the query.
        assert_eq!(
            hits("日本-crate", "本"),
            [("日", false), ("本", true), ("-crate", false)]
        );
        assert_eq!(
            hits("日本-crate", "本-c"),
            [("日", false), ("本-c", true), ("rate", false)]
        );
        // One whose lower case is more than one character long is marked whole.
        assert_eq!(hits("İstanbul", "i"), [("İ", true), ("stanbul", false)]);
    }

    #[test]
    fn a_name_has_the_query_marked_exactly_when_a_filter_keeps_it_for_its_own_name() {
        let entries = parse(PRINTED_BY_CARGO, false).entries;

        for query in [
            "clap",
            "CLAP",
            " UTF8PARSE ",
            "notes",
            "serde",
            "e",
            "nothing-of-that-name",
        ] {
            for entry in &entries {
                let marked = hits(&entry.name, query).iter().any(|(_, hit)| *hit);
                assert_eq!(
                    marked,
                    lower_case(&entry.name)
                        .text
                        .contains(query.trim().to_lowercase().as_str()),
                    "{query} in {}",
                    entry.name
                );
            }
        }

        // Of the rows a filter shows, the packages it names are marked, and the project, which
        // is only the way down to them, is not.
        for at in matching(&entries, "clap") {
            assert_eq!(
                hits(&entries[at].name, "clap").iter().any(|(_, hit)| *hit),
                [7, 8, 18, 20].contains(&at),
                "row {at}"
            );
        }
    }

    #[test]
    fn every_line_is_a_package_and_how_deep_it_hangs() {
        let tree = parse(PRINTED, true);

        assert_eq!(tree.entries.len(), 11);
        assert_eq!(
            shape(&tree.entries[0]),
            (0, "app", "0.3.1", Some("/work/ws/crates/app"), false)
        );
        assert_eq!(
            shape(&tree.entries[1]),
            (1, "anyhow", "1.0.100", None, false)
        );
        assert_eq!(
            shape(&tree.entries[4]),
            (2, "serde_derive", "1.0.229", Some("proc-macro"), false)
        );
        // A package shown before has its dependencies left out, and says so.
        assert_eq!(
            shape(&tree.entries[8]),
            (4, "proc-macro2", "1.0.97", None, true)
        );
        assert_eq!(
            shape(&tree.entries[9]),
            (
                1,
                "tool",
                "1.2.0",
                Some("sparse+https://git.example.com/cargo/"),
                false
            )
        );
        assert_eq!(
            shape(&tree.entries[10]),
            (
                1,
                "thing",
                "0.4.0",
                Some("git+https://github.com/example/thing?branch=main#86f95c9daa"),
                false
            )
        );
        assert!(tree.with_dev);
    }

    #[test]
    fn the_packages_are_counted_once_each() {
        // proc-macro2 hangs in the tree twice, and app is among them.
        assert_eq!(parse(PRINTED, false).packages, 10);
        assert_eq!(parse("", false).packages, 0);
        assert_eq!(
            parse("", false),
            Tree {
                entries: Vec::new(),
                packages: 0,
                with_dev: false,
            }
        );
    }

    #[test]
    fn a_query_shows_the_packages_it_names_and_the_way_down_to_them() {
        let entries = parse(PRINTED, true).entries;

        // Nothing to look for shows everything, as does what is in every line.
        assert_eq!(matching(&entries, ""), (0..11).collect::<Vec<_>>());
        assert_eq!(matching(&entries, "  "), (0..11).collect::<Vec<_>>());
        // The way down to the two places proc-macro2 hangs in the tree, with what depends on it.
        assert_eq!(matching(&entries, "PROC-MACRO2"), [0, 2, 4, 5, 7, 8]);
        // What is repeated above is shown under the package it is the dependency of.
        assert_eq!(matching(&entries, "unicode"), [0, 2, 4, 5, 6]);
        // The root alone keeps what depends on nothing that matches from showing.
        assert!(matching(&entries, "nothing-of-that-name").is_empty());
        assert_eq!(matching(&entries, "app"), [0]);
    }

    #[test]
    fn what_is_not_a_package_is_passed_over() {
        let tree = parse(
            "0app v0.1.0\n    Finished `dev`\n  \t2   x v1.0.0 (*)  \nnot a package\n1 v1.0.0\n2 \n",
            true,
        );

        // What cargo says of its own doing, and a line without a package, are no packages; room
        // between the depth and the package does no harm.
        assert_eq!(tree.entries.len(), 2);
        assert_eq!(
            (tree.entries[0].depth, tree.entries[0].name.as_str()),
            (0, "app")
        );
        let last = &tree.entries[1];
        assert_eq!(
            (last.depth, last.name.as_str(), last.repeated),
            (2, "x", true)
        );
    }

    #[test]
    fn a_path_with_spaces_and_parentheses_is_kept_whole_as_the_detail() {
        let entry = entry("0app v0.3.1 (/tmp/a (1)/proj)").unwrap();

        assert_eq!(entry.name, "app");
        assert_eq!(entry.version, "0.3.1");
        assert_eq!(entry.detail.as_deref(), Some("/tmp/a (1)/proj"));
    }

    #[test]
    fn the_tree_is_asked_for_without_writing_the_lock_file_and_without_dev_dependencies_unless_wanted()
     {
        let cargo = Cargo {
            program: PathBuf::from("/toolchain/bin/cargo"),
            rustc: Some(PathBuf::from("/toolchain/bin/rustc")),
        };
        let root = Path::new("/work/ws");

        // The rustc beside cargo is the one cargo is told to run.
        assert_eq!(
            invocation(&cargo, root, true),
            Invocation::new(
                "/toolchain/bin/cargo",
                &["tree", "--locked", "--prefix", "depth"]
            )
            .with_env("RUSTC", "/toolchain/bin/rustc")
            .in_directory("/work/ws")
        );
        assert_eq!(
            invocation(&cargo, root, false).args,
            [
                "tree",
                "--locked",
                "--prefix",
                "depth",
                "--edges",
                "normal,build"
            ]
        );
    }

    #[test]
    fn a_row_is_named_by_the_way_down_to_it_and_not_by_its_place_in_a_filtered_view() {
        let tree = parse(PRINTED, true);
        let named = keys(&tree.entries);
        assert_eq!(named[0], "app");
        assert_eq!(named[1], "app/anyhow");
        assert_eq!(named[2], "app/serde");
        assert_eq!(named[3], "app/serde/serde_core");
        assert_eq!(named[4], "app/serde/serde_derive");
        // The same crate under two parents is two rows, each with its own name.
        assert_eq!(named[5], "app/serde/serde_derive/proc-macro2");
        assert_eq!(named[8], "app/serde/serde_derive/quote/proc-macro2");
        assert_eq!(named[10], "app/thing");

        // Two siblings of one name are told apart by their order.
        let entry = |name: &str, depth: usize| Entry {
            depth,
            name: name.into(),
            version: "1.0.0".into(),
            detail: None,
            repeated: false,
        };
        let twins = [entry("a", 0), entry("x", 1), entry("x", 1)];
        assert_eq!(keys(&twins), ["a", "a/x", "a/x#2"]);
    }

    /// Reads this repository with the cargo that runs the tests, so that a cargo that prints
    /// its trees differently is noticed: `cargo test -- --ignored`.
    #[test]
    #[ignore = "runs cargo tree on this repository"]
    fn every_line_cargo_prints_of_a_real_tree_is_read() {
        let cargo = Cargo {
            program: PathBuf::from(std::env::var_os("CARGO").expect("cargo to name itself")),
            rustc: None,
        };

        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let output = process::run_within(&invocation(&cargo, root, true), TIMEOUT)
            .expect("cargo tree to run");
        assert!(output.success, "{}", output.stderr);

        let lines = output.stdout.lines().filter(|line| !line.trim().is_empty());
        let tree = parse(&output.stdout, true);
        assert!(lines.clone().count() > 10);
        assert_eq!(tree.entries.len(), lines.count(), "{}", output.stdout);
        assert_eq!(
            shape(&tree.entries[0]),
            (
                0,
                "rsup",
                env!("CARGO_PKG_VERSION"),
                Some(env!("CARGO_MANIFEST_DIR")),
                false
            )
        );
    }
}
