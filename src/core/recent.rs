//! The projects opened before, remembered between runs.

use std::{
    fs,
    path::{Path, PathBuf},
};

/// How many projects are kept: enough to find one again, few enough to read at a glance.
pub const KEPT: usize = 6;

/// The file the list is kept in, under the home directory `home`.
pub fn file(home: &Path) -> PathBuf {
    home.join(".rsup").join("recent-projects")
}

/// The projects opened before, newest first, as they are kept from one run to the next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recent {
    /// Where the list is kept; `None` when it is kept nowhere, as in the tests.
    pub file: Option<PathBuf>,
    /// The projects, newest first.
    pub projects: Vec<PathBuf>,
}

impl Recent {
    /// The list kept for the home directory `home`; empty when nothing has been kept there yet.
    pub fn read(home: Option<&Path>) -> Self {
        let Some(home) = home else {
            return Self::unkept();
        };
        let file = file(home);
        let projects = fs::read(&file)
            .map(|bytes| read_list(&bytes))
            .unwrap_or_default();
        Self {
            file: Some(file),
            projects,
        }
    }

    /// A list that is kept nowhere: what the tests use, and what is left without a home directory.
    pub fn unkept() -> Self {
        Self {
            file: None,
            projects: Vec::new(),
        }
    }

    /// Puts `root` in front of the list, once, and drops the oldest that no longer fit. A project
    /// reached again through a link is the one already there, not a second entry.
    pub fn remember(&mut self, root: &Path) {
        self.projects.retain(|kept| !same(kept, root));
        self.projects.insert(0, root.to_path_buf());
        self.projects.truncate(KEPT);
        self.save();
    }

    /// Writes the list where it is kept. A list kept nowhere is not written, and a list that
    /// cannot be written only costs the next run its memory of it, so nothing is reported.
    fn save(&self) {
        let Some(file) = &self.file else {
            return;
        };
        if let Some(directory) = file.parent()
            && fs::create_dir_all(directory).is_err()
        {
            return;
        }
        let mut text: Vec<u8> = Vec::new();
        for project in &self.projects {
            text.extend(encode(project));
            text.push(b'\n');
        }
        _ = fs::write(file, text);
    }
}

/// Whether two kept paths name the same directory: the same path, or two paths that lead to one
/// directory once links are followed.
fn same(one: &Path, other: &Path) -> bool {
    one == other
        || match (fs::canonicalize(one), fs::canonicalize(other)) {
            (Ok(one), Ok(other)) => one == other,
            _ => false,
        }
}

/// A path as one line of the kept list: its bytes as they are, except that a backslash, a newline
/// and a carriage return are escaped, so that a path holding one stays on its own line. On Unix,
/// where a path is bytes, it is kept exactly, whatever bytes they are.
#[cfg(unix)]
fn encode(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt as _;

    let mut line = Vec::new();
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b'\\' => line.extend(b"\\\\"),
            b'\n' => line.extend(b"\\n"),
            b'\r' => line.extend(b"\\r"),
            byte => line.push(*byte),
        }
    }
    line
}

/// The path a line of the kept list holds, as [`encode`] wrote it.
#[cfg(unix)]
fn decode(line: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt as _;

    let mut bytes = Vec::with_capacity(line.len());
    let mut at = 0;
    while let Some(byte) = line.get(at) {
        at += 1;
        if *byte != b'\\' {
            bytes.push(*byte);
            continue;
        }
        match line.get(at) {
            Some(b'\\') => {
                at += 1;
                bytes.push(b'\\');
            }
            Some(b'n') => {
                at += 1;
                bytes.push(b'\n');
            }
            Some(b'r') => {
                at += 1;
                bytes.push(b'\r');
            }
            // A backslash that escapes nothing is kept as it is.
            _ => bytes.push(b'\\'),
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(bytes))
}

/// A path as one line of the kept list: a backslash, a newline and a carriage return are escaped,
/// so that a path holding one stays on its own line.
#[cfg(not(unix))]
fn encode(path: &Path) -> Vec<u8> {
    let mut line = Vec::new();
    for byte in path.to_string_lossy().bytes() {
        match byte {
            b'\\' => line.extend(b"\\\\"),
            b'\n' => line.extend(b"\\n"),
            b'\r' => line.extend(b"\\r"),
            byte => line.push(byte),
        }
    }
    line
}

/// The path a line of the kept list holds, as [`encode`] wrote it.
#[cfg(not(unix))]
fn decode(line: &[u8]) -> PathBuf {
    let mut bytes = Vec::with_capacity(line.len());
    let mut at = 0;
    while let Some(byte) = line.get(at) {
        at += 1;
        if *byte != b'\\' {
            bytes.push(*byte);
            continue;
        }
        match line.get(at) {
            Some(b'\\') => {
                at += 1;
                bytes.push(b'\\');
            }
            Some(b'n') => {
                at += 1;
                bytes.push(b'\n');
            }
            Some(b'r') => {
                at += 1;
                bytes.push(b'\r');
            }
            _ => bytes.push(b'\\'),
        }
    }
    PathBuf::from(String::from_utf8_lossy(&bytes).into_owned())
}

/// The paths a kept list holds: one to a line, without the ones repeated or over the count.
fn read_list(text: &[u8]) -> Vec<PathBuf> {
    let mut projects: Vec<PathBuf> = Vec::new();
    for line in text.split(|byte| *byte == b'\n') {
        // Windows line endings of a list edited or kept elsewhere.
        let line = line.strip_suffix(&b"\r"[..]).unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let project = decode(line);
        if !projects.iter().any(|kept| same(kept, &project)) {
            projects.push(project);
        }
    }
    projects.truncate(KEPT);
    projects
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("rsup-recent-{name}-{}", std::process::id()));
        _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        home
    }

    #[test]
    fn a_project_remembered_is_the_first_of_the_list_and_only_once() {
        let home = scratch("remember");
        let mut recent = Recent::read(Some(&home));

        recent.remember(Path::new("/work/one"));
        recent.remember(Path::new("/work/two"));
        recent.remember(Path::new("/work/one"));

        assert_eq!(
            recent.projects,
            [PathBuf::from("/work/one"), PathBuf::from("/work/two")],
            "newest first, and the one opened again is not there twice"
        );
        // What was remembered is there in the next run, in the same order.
        assert_eq!(Recent::read(Some(&home)), recent);

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_oldest_projects_are_dropped_once_there_are_more_than_kept() {
        let home = scratch("kept");
        let mut recent = Recent::read(Some(&home));
        for at in 0..KEPT + 3 {
            recent.remember(&PathBuf::from(format!("/work/{at}")));
        }

        assert_eq!(recent.projects.len(), KEPT);
        assert_eq!(
            recent.projects.first().map(PathBuf::as_path),
            Some(Path::new("/work/8"))
        );
        assert!(
            !recent.projects.contains(&PathBuf::from("/work/0")),
            "the first opened is the first to go"
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_list_kept_nowhere_is_written_nowhere() {
        let mut recent = Recent::unkept();

        recent.remember(Path::new("/work/one"));

        assert_eq!(recent.projects, [PathBuf::from("/work/one")]);
        assert_eq!(recent.file, None);
        assert_eq!(Recent::read(None), Recent::unkept());
    }

    #[test]
    fn a_kept_list_that_is_not_there_yet_is_empty() {
        let home = scratch("empty");

        assert_eq!(Recent::read(Some(&home)).projects, Vec::<PathBuf>::new());
        assert!(
            !file(&home).exists(),
            "reading writes nothing: the list is written once a project is opened"
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_path_holding_a_newline_or_a_backslash_stays_in_one_piece() {
        let home = scratch("escaped");
        let mut recent = Recent::read(Some(&home));
        let odd = PathBuf::from("/work/one\ntwo\\three\r");
        let after = PathBuf::from("/work/four");

        recent.remember(&odd);
        recent.remember(&after);

        assert_eq!(Recent::read(Some(&home)).projects, [after, odd]);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_utf8_is_kept_as_it_is() {
        use std::os::unix::ffi::OsStringExt as _;

        let home = scratch("bytes");
        let mut recent = Recent::read(Some(&home));
        let odd = PathBuf::from(std::ffi::OsString::from_vec(
            b"/work/\xff\xfe\nname".to_vec(),
        ));

        recent.remember(&odd);

        assert_eq!(Recent::read(Some(&home)).projects, [odd]);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn one_directory_reached_through_a_link_is_remembered_once() {
        use std::os::unix::fs::symlink;

        let home = scratch("linked");
        let real = home.join("real");
        let link = home.join("link");
        fs::create_dir_all(&real).unwrap();
        symlink(&real, &link).unwrap();
        let mut recent = Recent::read(Some(&home));

        recent.remember(&link);
        recent.remember(&real);

        assert_eq!(
            recent.projects.len(),
            1,
            "the same directory under two names"
        );
        assert_eq!(
            Recent::read(Some(&home)).projects.len(),
            1,
            "nor is it twice in the list read back"
        );

        fs::remove_dir_all(home).unwrap();
    }
}
