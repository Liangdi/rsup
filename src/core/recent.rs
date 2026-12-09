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
        let projects = fs::read_to_string(&file)
            .map(|text| read_list(&text))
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

    /// Puts `root` in front of the list, once, and drops the oldest that no longer fit.
    pub fn remember(&mut self, root: &Path) {
        self.projects.retain(|kept| kept != root);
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
        let text: String = self
            .projects
            .iter()
            .map(|project| format!("{}\n", project.display()))
            .collect();
        _ = fs::write(file, text);
    }
}

/// The paths a kept list holds: one to a line, without the ones repeated or over the count.
fn read_list(text: &str) -> Vec<PathBuf> {
    let mut projects: Vec<PathBuf> = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let project = PathBuf::from(line);
        if !projects.contains(&project) {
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
}
