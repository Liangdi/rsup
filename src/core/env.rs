//! Locating the local Rust installation: its directories, versions and disk usage.

use std::{
    env,
    ffi::OsString,
    fmt, fs,
    path::{Path, PathBuf},
};

use super::process;

/// A directory rsup reads state from, and whether an environment variable pointed at it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dir {
    pub path: PathBuf,
    /// `true` when `RUSTUP_HOME` / `CARGO_HOME` overrides the default location.
    pub from_env: bool,
}

/// The two directories everything else is resolved from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustPaths {
    pub rustup_home: Dir,
    pub cargo_home: Dir,
}

impl RustPaths {
    /// The directories of the process rsup is running in.
    pub fn detect() -> Self {
        Self::resolve(
            env::var_os("RUSTUP_HOME"),
            env::var_os("CARGO_HOME"),
            env::home_dir(),
        )
    }

    /// `RUSTUP_HOME` and `CARGO_HOME` win when set; otherwise both live under the home directory.
    pub fn resolve(
        rustup_home: Option<OsString>,
        cargo_home: Option<OsString>,
        home: Option<PathBuf>,
    ) -> Self {
        Self {
            rustup_home: Dir::resolve(rustup_home, home.as_deref(), ".rustup"),
            cargo_home: Dir::resolve(cargo_home, home.as_deref(), ".cargo"),
        }
    }
}

impl Dir {
    fn resolve(var: Option<OsString>, home: Option<&Path>, default_name: &str) -> Self {
        // An empty variable counts as unset, as it does for rustup and cargo.
        match var.filter(|value| !value.is_empty()) {
            Some(path) => Self {
                path: PathBuf::from(path),
                from_env: true,
            },
            None => Self {
                path: home.map_or_else(PathBuf::new, |home| home.join(default_name)),
                from_env: false,
            },
        }
    }
}

/// A `rustup` / `rustc` version, e.g. `1.100.0 (0ef1bc386 2026-11-09)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub release: String,
    pub short_hash: Option<String>,
    pub commit_date: Option<String>,
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.release)?;
        match (&self.short_hash, &self.commit_date) {
            (Some(hash), Some(date)) => write!(f, " ({hash} {date})"),
            (Some(hash), None) => write!(f, " ({hash})"),
            (None, Some(date)) => write!(f, " ({date})"),
            (None, None) => Ok(()),
        }
    }
}

/// What `rustc -vV` reports about one toolchain's compiler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compiler {
    pub version: Version,
    /// The target the compiler builds for, e.g. `aarch64-apple-darwin`.
    pub host: String,
}

/// Parses `<program> <release> (<hash> <date>)`, the first line rustup prints.
pub fn parse_version_line(line: &str) -> Option<Version> {
    let mut fields = line.split_once(' ')?.1.split_whitespace();
    let release = fields.next()?.trim_matches(|c: char| c == '(' || c == ')');
    if release.is_empty() {
        return None;
    }
    let mut commit = fields.map(|field| field.trim_matches(|c: char| c == '(' || c == ')'));
    Some(Version {
        release: release.to_string(),
        short_hash: commit
            .next()
            .filter(|hash| !hash.is_empty())
            .map(str::to_string),
        commit_date: commit
            .next()
            .filter(|date| !date.is_empty())
            .map(str::to_string),
    })
}

/// Parses the output of `rustc -vV`.
pub fn parse_rustc_verbose(output: &str) -> Option<Compiler> {
    let field = |name: &str| report_field(output, name);
    Some(Compiler {
        version: Version {
            release: field("release:")?.to_string(),
            // `-vV` prints the full hash; `--version` shows only its first nine characters.
            short_hash: field("commit-hash:").map(|hash| hash.chars().take(9).collect()),
            commit_date: field("commit-date:").map(str::to_string),
        },
        host: field("host:")?.to_string(),
    })
}

/// The value of `name: value` in a `-vV`-style report.
fn report_field<'a>(output: &'a str, name: &str) -> Option<&'a str> {
    output
        .lines()
        .find_map(|line| line.strip_prefix(name).map(str::trim))
        .filter(|value| !value.is_empty())
}

/// The rustup executable: `$CARGO_HOME/bin/rustup` when it is there, otherwise whatever `PATH`
/// resolves.
///
/// Apps launched from Finder or the Start menu do not inherit the shell's `PATH`, which is where
/// rustup usually lives.
pub fn rustup_program(cargo_home: &Path) -> PathBuf {
    // Without a Cargo home there is no directory to look in: joining it would name a path
    // relative to the directory rsup was started in.
    if !cargo_home.as_os_str().is_empty() {
        let local = cargo_home.join("bin").join(process::executable("rustup"));
        if local.is_file() {
            return local;
        }
    }
    process::executable("rustup")
}

/// rustup's own version, or `None` when it cannot be found or run.
///
/// The version is the banner of `--help`. `--version` also runs the active toolchain's `rustc`,
/// so it installs that toolchain when it is missing, and creates `RUSTUP_HOME` before doing so.
pub fn rustup_version(rustup: &Path) -> Option<Version> {
    let output = process::run(rustup, &["--help"]).ok()?;
    if !output.success {
        return None;
    }
    output.stdout.lines().next().and_then(parse_version_line)
}

/// A toolchain's compiler, by running that toolchain's own `rustc`.
///
/// Going straight to the binary skips rustup's proxies, which install the toolchain they are
/// asked about when it is missing.
pub fn toolchain_compiler(toolchain: &Path) -> Option<Compiler> {
    let rustc = toolchain.join("bin").join(process::executable("rustc"));
    let output = process::run(&rustc, &["-vV"]).ok()?;
    if !output.success {
        return None;
    }
    parse_rustc_verbose(&output.stdout)
}

/// Total size of the files under `path`, or `None` when it is not a directory.
///
/// Symlinks are counted as files, never followed. The result is a sum of file sizes, which can
/// differ from what the file system actually allocates for them.
pub fn dir_size(path: &Path) -> Option<u64> {
    if !path.is_dir() {
        return None;
    }
    let mut total = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            // `DirEntry::metadata` does not follow symlinks.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                stack.push(entry.path());
            } else {
                total += metadata.len();
            }
        }
    }
    Some(total)
}

/// A byte count in binary units: `712 B`, `4.5 MB`, `3.2 GB`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KB", "MB", "GB", "TB", "PB", "EB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let unit = (bytes / 1024).ilog(1024) as usize + 1;
    let value = bytes as f64 / 1024f64.powi(unit as i32);
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(path: &str, from_env: bool) -> Dir {
        Dir {
            path: PathBuf::from(path),
            from_env,
        }
    }

    fn some(path: &str) -> Option<OsString> {
        Some(path.into())
    }

    #[test]
    fn both_variables_override_the_home_directory() {
        let paths = RustPaths::resolve(
            some("/srv/rustup"),
            some("/srv/cargo"),
            Some(PathBuf::from("/home/ada")),
        );

        assert_eq!(paths.rustup_home, dir("/srv/rustup", true));
        assert_eq!(paths.cargo_home, dir("/srv/cargo", true));
    }

    #[test]
    fn unset_variables_fall_back_to_dot_directories_in_the_home_directory() {
        let paths = RustPaths::resolve(None, None, Some(PathBuf::from("/home/ada")));

        assert_eq!(paths.rustup_home, dir("/home/ada/.rustup", false));
        assert_eq!(paths.cargo_home, dir("/home/ada/.cargo", false));
    }

    #[test]
    fn empty_variables_count_as_unset() {
        let paths = RustPaths::resolve(some(""), some(""), Some(PathBuf::from("/home/ada")));

        assert_eq!(paths.rustup_home, dir("/home/ada/.rustup", false));
        assert_eq!(paths.cargo_home, dir("/home/ada/.cargo", false));
    }

    #[test]
    fn without_a_home_directory_the_defaults_are_empty() {
        let paths = RustPaths::resolve(None, None, None);

        assert_eq!(paths.rustup_home, dir("", false));
        assert_eq!(paths.cargo_home, dir("", false));
    }

    #[test]
    fn version_line_is_split_into_release_hash_and_date() {
        let version = parse_version_line("rustup 1.29.3 (edbc831ce 2026-11-02)").unwrap();

        assert_eq!(version.release, "1.29.3");
        assert_eq!(version.short_hash.as_deref(), Some("edbc831ce"));
        assert_eq!(version.commit_date.as_deref(), Some("2026-11-02"));
        assert_eq!(version.to_string(), "1.29.3 (edbc831ce 2026-11-02)");
    }

    #[test]
    fn version_line_without_a_commit_still_has_its_release() {
        let version = parse_version_line("rustup 1.29.3").unwrap();

        assert_eq!(version.release, "1.29.3");
        assert_eq!(version.short_hash, None);
        assert_eq!(version.commit_date, None);
        assert_eq!(version.to_string(), "1.29.3");
    }

    #[test]
    fn version_line_needs_a_release() {
        assert!(parse_version_line("rustup").is_none());
        assert!(parse_version_line("rustup ()").is_none());
        assert!(parse_version_line("").is_none());
    }

    #[test]
    fn rustc_verbose_report_is_split_into_its_fields() {
        let report = "rustc 1.100.0 (0ef1bc386 2026-11-09)\n\
                      binary: rustc\n\
                      commit-hash: 0ef1bc386059596dada8fb65b50425aab2ea637a\n\
                      commit-date: 2026-11-09\n\
                      host: aarch64-apple-darwin\n\
                      release: 1.100.0\n\
                      LLVM version: 23.1.5\n";
        let compiler = parse_rustc_verbose(report).unwrap();

        assert_eq!(compiler.host, "aarch64-apple-darwin");
        assert_eq!(compiler.version.release, "1.100.0");
        assert_eq!(compiler.version.short_hash.as_deref(), Some("0ef1bc386"));
        assert_eq!(compiler.version.commit_date.as_deref(), Some("2026-11-09"));
        assert_eq!(
            compiler.version.to_string(),
            "1.100.0 (0ef1bc386 2026-11-09)"
        );
    }

    #[test]
    fn rustc_verbose_report_without_a_commit_keeps_the_release() {
        let report = "commit-hash: unknown\ncommit-date: unknown\nhost: x86_64-unknown-linux-gnu\nrelease: 1.90.0\n";
        let compiler = parse_rustc_verbose(report).unwrap();

        assert_eq!(compiler.version.release, "1.90.0");
        assert_eq!(compiler.version.short_hash.as_deref(), Some("unknown"));
        assert_eq!(compiler.version.commit_date.as_deref(), Some("unknown"));
        assert_eq!(compiler.host, "x86_64-unknown-linux-gnu");
    }

    #[test]
    fn rustc_verbose_report_requires_a_release_and_a_host() {
        assert!(parse_rustc_verbose("release: 1.90.0").is_none());
        assert!(parse_rustc_verbose("host: aarch64-apple-darwin").is_none());
    }

    #[test]
    fn sizes_use_binary_units() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(712), "712 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1.0 KB");
        assert_eq!(format_size(1025), "1.0 KB");
        assert_eq!(format_size(4_718_592), "4.5 MB");
        assert_eq!(format_size(3_435_973_836), "3.2 GB");
        assert_eq!(format_size(u64::MAX), "16.0 EB");
    }

    #[test]
    fn dir_size_sums_the_files_without_following_symlinks() {
        let root = env::temp_dir().join(format!("rsup-dir-size-{}", std::process::id()));
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("a"), [0u8; 10]).unwrap();
        fs::write(root.join("nested/b"), [0u8; 25]).unwrap();

        assert_eq!(dir_size(&root), Some(35));
        assert_eq!(dir_size(&root.join("a")), None);
        assert_eq!(dir_size(&root.join("missing")), None);

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dir_size_does_not_follow_symlinks() {
        let base = env::temp_dir().join(format!("rsup-dir-symlink-{}", std::process::id()));
        let root = base.join("root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("inside"), [0u8; 5]).unwrap();
        fs::write(base.join("outside"), [0u8; 100]).unwrap();
        // Following `dir-link` would also loop forever: it points at the directory holding `root`.
        std::os::unix::fs::symlink(base.join("outside"), root.join("file-link")).unwrap();
        std::os::unix::fs::symlink(&base, root.join("dir-link")).unwrap();

        // A link counts only its own size, never that of what it points at.
        let links: u64 = ["file-link", "dir-link"]
            .iter()
            .map(|link| fs::symlink_metadata(root.join(link)).unwrap().len())
            .sum();
        assert_eq!(dir_size(&root), Some(5 + links));

        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_installed_rustup_is_preferred_over_the_one_on_the_path() {
        let root = env::temp_dir().join(format!("rsup-rustup-program-{}", std::process::id()));
        fs::create_dir_all(root.join("bin")).unwrap();

        assert_eq!(rustup_program(&root), process::executable("rustup"));
        // Without a Cargo home at all, there is no relative `bin/rustup` to find.
        assert_eq!(rustup_program(Path::new("")), process::executable("rustup"));

        let installed = root.join("bin").join(process::executable("rustup"));
        fs::write(&installed, "").unwrap();
        assert_eq!(rustup_program(&root), installed);

        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_rustup_version_comes_from_the_help_banner() {
        use std::os::unix::fs::PermissionsExt;

        let root = env::temp_dir().join(format!("rsup-rustup-version-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let program = root.join(process::executable("rustup"));
        // A stand-in that, like rustup, names its version in the banner of `--help`.
        fs::write(
            &program,
            "#!/bin/sh\n[ \"$1\" = --help ] || exit 1\necho 'rustup 9.9.9 (abc12345 2020-01-02)'\n",
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            rustup_version(&program),
            Some(Version {
                release: "9.9.9".into(),
                short_hash: Some("abc12345".into()),
                commit_date: Some("2020-01-02".into()),
            })
        );

        fs::remove_dir_all(root).unwrap();
    }
}
