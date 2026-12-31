//! The shared state every page reads: the installation as last seen, and the work in flight.

use std::{
    collections::{HashMap, VecDeque},
    io,
    path::PathBuf,
    process::ExitStatus,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{AsyncApp, Context, EventEmitter, WeakEntity};

use crate::core::{
    self, Cargo, Choice, CrateUpdate, CrateUpdates, Dependency, DependencyUpdate,
    DependencyUpdates, InstalledCrate, Project, Recent, Snapshot, ToolchainDetails, Update,
    project::{self, Tree, updates},
    registry,
    toolchain::CHECK_SUCCESS_CODES,
};
use crate::core::{config_toml, crate_updates, process::Invocation, process::Written};
use crate::tr;

/// How often the output of a running command is read out.
const OUTPUT_TICK: Duration = Duration::from_millis(150);

/// The only exit code that means a command worked, unless it says otherwise.
const SUCCESS: &[i32] = &[0];

/// Something fetched in the background, or why that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loadable<T> {
    Loading,
    Loaded(T),
    Failed(String),
}

/// How much one directory occupies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DirSize {
    #[default]
    Measuring,
    /// The directory does not exist.
    Missing,
    Bytes(u64),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiskUsage {
    pub rustup_home: DirSize,
    pub cargo_home: DirSize,
}

/// How a command that changes the installation ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// `done` says what was achieved.
    Done(String),
    /// `message` explains the failure; `output` is everything the command wrote.
    Failed {
        message: String,
        output: Vec<String>,
    },
    /// The user ended it before it could finish. The string says what it was doing.
    Cancelled(String),
}

/// One line of the terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogLine {
    /// A command starting, saying what it is about: `更新工具链 stable`.
    Heading(String),
    /// A line a command wrote.
    Output(String),
    /// A command ending, and how long it took.
    Ended(End),
}

/// The Cargo project that is open, and what was last read of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectState {
    /// The directory that was opened.
    pub root: PathBuf,
    /// What the project says of itself and of its dependencies, and the toolchain it is built with.
    pub info: Loadable<project::Info>,
    /// The dependency tree as `cargo tree` last printed it, or is printing it; `tree_with_dev`
    /// says whether what the packages are developed with is in it.
    pub tree: Option<Loadable<Tree>>,
    pub tree_with_dev: bool,
    /// What the last check of the registries said; `None` before any was made.
    pub updates: Option<Loadable<DependencyUpdates>>,
}

/// How a command ended, and how long it took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Done(Duration),
    Failed(Duration),
    Cancelled(Duration),
}

impl End {
    /// What the terminal says about it: `完成，用时 00:12`.
    pub fn label(self) -> String {
        let (key, took) = match self {
            Self::Done(took) => ("state.end.done", took),
            Self::Failed(took) => ("state.end.failed", took),
            Self::Cancelled(took) => ("state.end.cancelled", took),
        };
        tr!(key, time = format_elapsed(took))
    }
}

/// What the rest of the window reacts to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A command that changes the installation has ended.
    JobEnded(Outcome),
    /// Something succeeded or failed, in a message worth showing.
    Notice { message: String, error: bool },
}

/// What is done once a job's commands have worked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    /// Reads the installation again.
    Reload,
    /// Reads the installation again, and forgets which toolchains had updates: they just changed.
    ReloadToolchains,
    /// Reads the toolchain updates the command reports.
    Updates,
    /// Reads the open project again: its lock file just changed.
    ReloadProject,
    /// Reads the open project again, and puts its manifests back when a command did not work.
    Upgrade,
}

/// What an upgrade of one or more dependencies would do: which of them go past what their
/// requirement admits, and what writing the new requirement changes in the manifests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Upgrade {
    /// The project the plan was made for. A confirmation can be answered after another project
    /// was opened, so the upgrade runs only while that one is still open.
    pub root: PathBuf,
    pub items: Vec<UpgradeItem>,
    pub changes: Vec<project::manifest::Change>,
    /// The dependencies whose requirement cannot be written, and why: they stay as they are, and
    /// the rest of the upgrade still goes ahead.
    pub refused: Vec<(String, String)>,
}

impl Upgrade {
    /// Whether writing a requirement is part of it, which is what makes it more than an update.
    pub fn writes_manifests(&self) -> bool {
        !self.changes.is_empty()
    }

    /// The manifests it would write, each once, in the order they are written.
    pub fn manifests(&self, root: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for change in &self.changes {
            let name = change
                .manifest
                .strip_prefix(root)
                .unwrap_or(&change.manifest)
                .display()
                .to_string();
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }
}

/// One dependency an upgrade takes somewhere, and what it takes to get it there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeItem {
    pub dependency: Dependency,
    /// The version it goes to.
    pub target: String,
    /// The requirement as the manifest writes it, and as it would write it; `None` when the
    /// requirement stays as it is.
    pub requirement: Option<(String, String)>,
    /// Whether the requirement it writes pins what it asks for, so that writing it changes what
    /// whoever wrote it decided.
    pub pinned: bool,
}

/// One command of a job, and what to say about it.
struct Step {
    /// What the terminal says before the command's output: `更新 ripgrep 14.1.0 → 14.1.1`.
    heading: String,
    /// The toolchain or crate the command is working on, for its row to say so.
    target: Option<String>,
    invocation: Invocation,
}

/// A command of a job that did not work, and what is said of it once the job is over.
struct Failed {
    /// What the command was about, as its heading said it: `更新 ripgrep 14.1.0 → 16.0.0`.
    heading: String,
    /// The crate or dependency it works on, when it works on one.
    target: Option<String>,
    /// Why it did not work, in one line.
    reason: String,
    /// Everything it wrote.
    output: Vec<String>,
}

/// How far the command running now has got, as far as what it writes tells.
///
/// cargo and rustup do not say how much they have ahead of them, except in one place: the
/// progress bar cargo draws when it was told to draw it anyway, whose frames count the units of
/// the build. That count is what the bar of the job is made of; everything else is told in
/// crates and components gone through.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Progress {
    /// What the command is doing now.
    phase: Phase,
    /// How many crates or components it has downloaded.
    downloaded: usize,
    /// How many crates it has compiled.
    compiled: usize,
    /// How many packages, executables or components it has installed.
    installed: usize,
    /// How many packages it has updated.
    updated: usize,
    /// How many units of the build the last frame of cargo's bar counted as done, and how many
    /// there are in all.
    units: Option<(usize, usize)>,
}

/// The line without the colors it may wear, when the command was told to write them anyway.
fn uncolored(mut line: &str) -> &str {
    while let Some(colored) = line.strip_prefix('\u{1b}') {
        match colored.find('m') {
            Some(end) => line = colored[end + 1..].trim_start(),
            // A sequence that is not one of colors: nothing of the line can be read.
            None => return "",
        }
    }
    line
}

/// What the command running now is doing.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Nothing its output says yet.
    #[default]
    Unsaid,
    /// Reading an index: `Updating crates.io index`, or syncing a channel.
    Index,
    Downloading,
    Compiling,
    Installing,
    Updating,
    Removing,
}

impl Progress {
    /// Reads a line of a command's output for what it says of how far the command has got.
    fn read(&mut self, line: &str) {
        // rustup says what it does behind an `info: `; cargo says it as it is, in colors when they
        // were forced on.
        let line = uncolored(line.trim());
        let line = line.strip_prefix("info: ").unwrap_or(line);
        if let Some((done, total)) = counted_units(line) {
            // A frame of cargo's bar, which is the one place either of them says how much is
            // ahead of it.
            self.phase = if line.starts_with("Building [") {
                Phase::Compiling
            } else if line.starts_with("Updating [") {
                Phase::Index
            } else {
                Phase::Downloading
            };
            self.units = Some((done, total));
        } else if line.starts_with("Compiling ") {
            self.phase = Phase::Compiling;
            self.compiled += 1;
        } else if line.starts_with("Downloaded ") || line.starts_with("downloading ") {
            self.phase = Phase::Downloading;
            self.downloaded += 1;
        } else if line.starts_with("Downloading ") {
            // What cargo says when it starts on the crates to build with.
            self.phase = Phase::Downloading;
        } else if line.starts_with("Installed ") || line.starts_with("installing ") {
            self.phase = Phase::Installing;
            self.installed += 1;
        } else if line.starts_with("Installing ") {
            // What cargo says when it starts on a package, before it compiles anything.
            self.phase = Phase::Installing;
        } else if line.starts_with("Removing ") || line.starts_with("uninstalling ") {
            self.phase = Phase::Removing;
        } else if line.starts_with("Updating crates.io index")
            || line.starts_with("Updating `")
            || line.starts_with("Updating git")
            || line.starts_with("syncing channel updates")
        {
            self.phase = Phase::Index;
        } else if line.starts_with("Updating ") {
            self.phase = Phase::Updating;
            self.updated += 1;
        }
    }

    /// How far it has got, in a few words: `编译中 12/25`, or `下载中 · 3 个`. `None` while its
    /// output says nothing.
    fn summary(&self) -> Option<String> {
        let counted = |what: String, how_many: usize| match how_many {
            0 => tr!("state.phase.counted", what = what),
            how_many => tr!("state.phase.counted_many", what = what, count = how_many),
        };
        match self.phase {
            Phase::Unsaid => None,
            Phase::Index => Some(tr!("state.phase.index")),
            Phase::Downloading => Some(match self.units {
                Some((done, total)) => tr!("state.phase.downloading", done = done, total = total),
                None => counted(tr!("state.phase.download"), self.downloaded),
            }),
            Phase::Compiling => Some(match self.units {
                // How many of the units of the build are done, and how many there are.
                Some((done, total)) => tr!("state.phase.compiling", done = done, total = total),
                None => counted(tr!("state.phase.compile"), self.compiled),
            }),
            Phase::Installing => Some(counted(tr!("state.phase.install"), self.installed)),
            Phase::Updating => Some(counted(tr!("state.phase.update"), self.updated)),
            Phase::Removing => Some(tr!("state.phase.removing")),
        }
    }

    /// How much of the build is done, in percent, when a frame of cargo's bar has said.
    fn share(&self) -> Option<f32> {
        self.units.map(|(done, total)| match total {
            0 => 0.,
            total => done as f32 / total as f32 * 100.,
        })
    }
}

/// A line of cargo's progress bar: `Building [====>   ] 12/25: serde, regex, …`, drawn again and
/// again in place rather than printed as lines of its own. The line is trimmed by the time it
/// gets here, and a frame of the bar always begins with what it is drawing.
const BAR_FRAMES: [&str; 4] = ["Building [", "Downloading [", "Fetching [", "Updating ["];

/// Whether the line is one cargo redraws in place rather than a line it printed: a frame of its
/// progress bar, or one of the counters it puts beside it. Such a line is not worth a line of the
/// terminal; what it counts is read instead.
fn redrawn(line: &str) -> bool {
    let line = line.trim();
    BAR_FRAMES.iter().any(|frame| line.starts_with(frame))
        // `Downloading 3 crates`, and `Fetch 14 complete; 1 pending`.
        || (line.starts_with("Downloading ") && line.contains(" crate"))
        || (line.starts_with("Fetch ") && line.contains(" complete"))
}

/// How many units of the build a frame of cargo's bar says are done, and how many there are in
/// all. `None` for a line that is not a frame, or one that counts nothing.
fn counted_units(line: &str) -> Option<(usize, usize)> {
    let line = line.trim();
    let frame = BAR_FRAMES
        .iter()
        .find_map(|frame| line.strip_prefix(frame))?;
    let (_, after) = frame.split_once(']')?;
    let counts = after.trim().split(':').next()?.trim();
    let (done, total) = counts.split_once('/')?;
    Some((done.trim().parse().ok()?, total.trim().parse().ok()?))
}

/// How a job that runs is getting on, for the status bar and the terminal header to show.
#[derive(Debug, Clone, PartialEq)]
pub struct JobProgress {
    /// What it is doing as a whole: `正在更新全局包（3/12）`.
    pub title: String,
    /// How many of its commands have ended, worked or not.
    pub done: usize,
    /// How many commands it has in all.
    pub total: usize,
    /// How many of them did not work.
    pub failed: usize,
    /// How far the command running now has got, when its output tells: `编译中 12/25`.
    pub phase: Option<String>,
    /// How much of that there is to do is done, in percent, when cargo's progress bar said so:
    /// it is the only place either of them counts what is ahead of it.
    pub share: Option<f32>,
    /// How long the job has been running.
    pub elapsed: Duration,
}

impl JobProgress {
    /// Which of its commands the job is on, the one running now counted: the number the title
    /// counts by, so that no two places say a different one of how far it has got.
    pub fn current(&self) -> usize {
        (self.done + 1).min(self.total)
    }

    /// How far the job has got over all, in percent, for the bar that shows it. The command
    /// running now counts for as much of one command as it has done. `None` while nothing can be
    /// counted yet, which the bar shows by keeping on the move.
    pub fn overall(&self) -> Option<f32> {
        if self.total == 0 || (self.done == 0 && self.share.is_none()) {
            return None;
        }
        // How far the command running now has got, as a part of one command.
        let within = self.share.unwrap_or(0.) / 100.;
        Some((((self.done as f32 + within) / self.total as f32) * 100.).min(100.))
    }
}

/// A job before its first command starts.
struct Task {
    /// What the job is doing as a whole, without `正在`: `更新全局包`.
    subject: String,
    /// What to say once every command worked.
    done: String,
    after: After,
    /// The commands to run, each once the one before it worked.
    steps: Vec<Step>,
}

/// A job that changes the installation while the status bar and the terminal show what it writes.
pub struct Job {
    subject: String,
    done: String,
    /// What the command running now has written so far, oldest line first.
    output: Vec<String>,
    step: Step,
    /// The commands still to run.
    steps: VecDeque<Step>,
    /// How many commands have ended so far, worked or not.
    finished: usize,
    /// The commands that did not work, in the order they ran.
    failed: Vec<Failed>,
    /// How far the command running now has got.
    progress: Progress,
    /// How many of its output lines were read for the progress so far.
    parsed: usize,
    command: Option<Arc<core::process::Running>>,
    /// The exit codes that mean a command worked.
    success_codes: &'static [i32],
    cancelled: bool,
    after: After,
    started: Instant,
    step_started: Instant,
}

impl Job {
    /// What is being done, for the status bar: `正在更新工具链 stable`, or, once there is more
    /// than one command, the name of the batch, the crate it is on now, and which of them that is:
    /// `正在更新全局包 ripgrep（2/3）`. The name of the batch alone would leave the one thing worth
    /// knowing unsaid: which crate is being updated.
    pub fn title(&self) -> String {
        if self.finished == 0 && self.steps.is_empty() {
            return tr!("state.title.one", heading = self.step.heading);
        }
        let total = self.step_count();
        let which = tr!(
            "state.count",
            current = (self.finished + 1).min(total),
            total = total
        );
        match self.step.target.as_deref() {
            Some(target) => tr!(
                "state.title.batch",
                subject = self.subject,
                target = target,
                which = which
            ),
            None => tr!("state.title.alone", subject = self.subject, which = which),
        }
    }

    fn step_count(&self) -> usize {
        self.finished + 1 + self.steps.len()
    }

    /// What the command running now has written so far, oldest line first.
    pub fn output(&self) -> &[String] {
        &self.output
    }

    /// How the job is getting on, in the few words the status bar and the terminal header show.
    pub fn report(&self) -> JobProgress {
        JobProgress {
            title: self.title(),
            done: self.finished,
            total: self.step_count(),
            failed: self.failed.len(),
            phase: self.progress.summary(),
            share: self.progress.share(),
            elapsed: self.elapsed(),
        }
    }

    /// The toolchain or crate the command running now is working on.
    pub fn target(&self) -> Option<&str> {
        self.step.target.as_deref()
    }

    /// The command running now.
    #[cfg(test)]
    pub fn command(&self) -> &Invocation {
        &self.step.invocation
    }

    /// How long the job has been running.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Takes what the command running now has written, and reads the lines that came since the
    /// last time for how far it has got.
    fn follow_output(&mut self, written: Written) {
        // Where reading goes on is told by how many lines were written, not by how long the list
        // is: the list drops its oldest lines once it is long enough.
        let dropped = written.count - written.lines.len();
        let unread = self.parsed.saturating_sub(dropped);
        for line in written.lines.iter().skip(unread) {
            self.progress.read(line);
        }
        self.parsed = written.count;
        // A frame of a progress bar is read and not kept: it was drawn again and again in place,
        // and is no more than a line to scroll past in the terminal.
        self.output = written
            .lines
            .into_iter()
            .filter(|line| !redrawn(line))
            .collect();
    }

    /// Starts the next command with nothing written or read of it yet.
    fn start_step(&mut self, step: Step) {
        self.step = step;
        self.step_started = Instant::now();
        self.output.clear();
        self.parsed = 0;
        self.progress = Progress::default();
        self.command = None;
    }
}

/// The lock file of the open project as it was before an upgrade started, to be put back together
/// with the manifests if a command of that upgrade does not work: the versions cargo resolved to
/// belong to the requirements that were written.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LockBackup {
    path: PathBuf,
    /// `None` when there was no lock file before the upgrade.
    content: Option<Vec<u8>>,
}

impl LockBackup {
    /// Reads the lock file at `path`; `None` when it cannot be read, so nothing is put back for it.
    fn take(path: PathBuf) -> Option<Self> {
        match std::fs::read(&path) {
            Ok(content) => Some(Self {
                path,
                content: Some(content),
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Some(Self {
                path,
                content: None,
            }),
            Err(_) => None,
        }
    }

    /// Puts the file back as it was, returning whether it had to be changed.
    fn restore(self) -> bool {
        match self.content {
            Some(was) if std::fs::read(&self.path).is_ok_and(|now| now == was) => false,
            Some(was) => std::fs::write(&self.path, was).is_ok(),
            None => std::fs::remove_file(&self.path).is_ok(),
        }
    }
}

/// The counters of the background reads of the open project. A result is written only while its
/// counter is still the newest, so one that comes back after another read started, or after the
/// project changed, is dropped instead of landing in the state that is shown now.
#[derive(Debug, Default)]
struct ProjectReads {
    info: u64,
    tree: u64,
    updates: u64,
}

pub struct RustState {
    /// `None` until the first snapshot has been read.
    pub snapshot: Option<Snapshot>,
    /// Whether a refresh of the installation is in flight: `refreshes` of them may be.
    pub refreshing: bool,
    refreshes: usize,
    pub disk: DiskUsage,
    /// Components and targets by toolchain name, read on demand.
    pub details: HashMap<String, Loadable<ToolchainDetails>>,
    /// What the list of installed crates is filtered by.
    pub query: String,
    /// The commands changing the installation right now.
    job: Option<Job>,
    /// The manifests an upgrade wrote, and what they said before: put back if its commands fail.
    written: Vec<project::manifest::Applied>,
    /// The lock file as it was before that upgrade, put back with the manifests.
    lock_before: Option<LockBackup>,
    /// What the last `rustup check` said about each toolchain.
    pub updates: Vec<Update>,
    /// What the last check of the registries said; `None` before any was made.
    pub crate_updates: Option<Loadable<CrateUpdates>>,
    /// Everything the commands of this session wrote, oldest first.
    pub log: Vec<LogLine>,
    /// The Cargo project that is open, once one is.
    pub project: Option<ProjectState>,
    /// The projects opened before, newest first: where closing one leaves the page to go back to.
    pub recent: Recent,
    /// The project to read once the installation has been: it takes the installation's toolchain.
    opening: Option<PathBuf>,
    reads: ProjectReads,
    /// The newest check of the crates; one that comes back after a newer one started, or after
    /// the configuration changed, is dropped.
    crate_read: u64,
}

impl EventEmitter<Event> for RustState {}

impl RustState {
    pub fn new(directory: Option<PathBuf>, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            snapshot: None,
            refreshing: false,
            refreshes: 0,
            disk: DiskUsage::default(),
            details: HashMap::new(),
            query: String::new(),
            job: None,
            written: Vec::new(),
            lock_before: None,
            updates: Vec::new(),
            crate_updates: None,
            log: Vec::new(),
            project: None,
            recent: Recent::read(std::env::home_dir().as_deref()),
            // A project is found from the directory rsup was pointed at, or from where it was
            // started, but read once the installation is.
            opening: project::at_start(directory),
            reads: ProjectReads::default(),
            crate_read: 0,
        };
        this.refresh(cx);
        this
    }

    /// A state that holds only the lines of the terminal, for the tests of what shows them.
    #[cfg(test)]
    pub(crate) fn with_log(log: Vec<LogLine>) -> Self {
        Self {
            snapshot: None,
            refreshing: false,
            refreshes: 0,
            disk: DiskUsage::default(),
            details: HashMap::new(),
            query: String::new(),
            job: None,
            written: Vec::new(),
            lock_before: None,
            updates: Vec::new(),
            crate_updates: None,
            log,
            project: None,
            // The list of recent projects is kept nowhere here, so a test writes none.
            recent: Recent::unkept(),
            opening: None,
            reads: ProjectReads::default(),
            crate_read: 0,
        }
    }

    /// The job changing the installation right now.
    pub fn job(&self) -> Option<&Job> {
        self.job.as_ref()
    }

    /// The version an update would bring to `toolchain`, when the last check found one.
    pub fn update_for(&self, toolchain: &str) -> Option<&str> {
        self.updates
            .iter()
            .find(|update| update.toolchain == toolchain)?
            .version
            .as_deref()
    }

    /// The crates the last check found a newer version for, in the order they are installed.
    ///
    /// A crate that is no longer at the version it was when the registry was asked is left out:
    /// what the registry said then is no longer what it would say.
    pub fn outdated_crates(&self) -> impl Iterator<Item = (&InstalledCrate, &CrateUpdate)> {
        let updates: &[CrateUpdate] = match self.crate_updates.as_ref() {
            Some(Loadable::Loaded(found)) => &found.updates,
            _ => &[],
        };
        let installed = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.crates.as_deref().ok())
            .unwrap_or(&[]);
        core::crate_updates::outdated(installed, updates)
    }

    /// The last command that ended: what it was about, and how it went. `None` before any did, and
    /// once the terminal is cleared. A command still running is passed over.
    pub fn last_command(&self) -> Option<(&str, End)> {
        let backwards = self.log.iter().rev();
        let end = backwards.clone().find_map(|line| match line {
            LogLine::Ended(end) => Some(*end),
            _ => None,
        })?;
        // Its heading is the nearest one before its end.
        let heading = backwards
            .skip_while(|line| !matches!(line, LogLine::Ended(_)))
            .skip(1)
            .find_map(|line| match line {
                LogLine::Heading(heading) => Some(heading.as_str()),
                _ => None,
            })?;
        Some((heading, end))
    }

    /// The newer version the last check found for `krate`, while it still has the version it had
    /// when the registry was asked.
    pub fn crate_update(&self, krate: &InstalledCrate) -> Option<&CrateUpdate> {
        self.outdated_crates()
            .find(|(installed, _)| installed.same_install(krate))
            .map(|(_, update)| update)
    }

    /// Empties the terminal. What the command that is running goes on writing still shows.
    pub fn clear_log(&mut self, cx: &mut Context<Self>) {
        self.log.clear();
        cx.notify();
    }

    /// Everything the terminal shows, one line under the other.
    pub fn terminal_text(&self) -> String {
        let mut text = String::new();
        let mut add = |line: &str| {
            text.push_str(line);
            text.push('\n');
        };
        for line in &self.log {
            match line {
                LogLine::Heading(heading) => add(&format!("── {heading}")),
                LogLine::Output(output) => add(output),
                LogLine::Ended(end) => add(&end.label()),
            }
        }
        if let Some(job) = &self.job {
            for line in &job.output {
                add(line);
            }
        }
        text
    }

    /// Reads the whole installation again in the background.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refreshes += 1;
        self.refreshing = true;
        self.details.clear();
        cx.notify();

        load(cx, Snapshot::load, |this, snapshot: Snapshot, cx| {
            this.snapshot_loaded(snapshot, cx);
        });
    }

    /// Takes the installation as just read, and reads the open project again with it: what it is
    /// built with, and the installation it reads through, may have changed.
    fn snapshot_loaded(&mut self, snapshot: Snapshot, cx: &mut Context<Self>) {
        self.snapshot = Some(snapshot);
        self.refreshes = self.refreshes.saturating_sub(1);
        self.refreshing = self.refreshes > 0;
        self.measure_disk_usage(cx);
        if let Some(root) = self.opening.take() {
            self.open_project(root, cx);
        } else if self.project.is_some() {
            self.refresh_project(cx);
        }
    }

    /// Makes an installed toolchain the default one.
    pub fn set_default_toolchain(&mut self, toolchain: &str, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        let about = tr!("state.toolchain.default.about", toolchain = toolchain);
        self.run(
            Task::one(
                about,
                tr!("state.toolchain.default.done", toolchain = toolchain),
                After::Reload,
                snapshot.rustup().set_default(toolchain),
            ),
            SUCCESS,
            cx,
        );
    }

    /// Installs the toolchain called `name`, or says why that is not a name to install.
    pub fn install_toolchain(&mut self, name: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let snapshot = self
            .snapshot
            .as_ref()
            .ok_or_else(|| tr!("state.no_snapshot"))?;
        let invocation = snapshot.rustup().install(name)?;
        let name = name.trim();
        self.run(
            Task::one(
                tr!("state.toolchain.install.about", name = name),
                tr!("state.toolchain.install.done", name = name),
                After::ReloadToolchains,
                invocation,
            ),
            SUCCESS,
            cx,
        );
        Ok(())
    }

    /// Brings an installed toolchain up to date.
    pub fn update_toolchain(&mut self, toolchain: &str, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        self.run(
            Task::one(
                tr!("state.toolchain.update.about", toolchain = toolchain),
                tr!("state.toolchain.update.done", toolchain = toolchain),
                After::ReloadToolchains,
                snapshot.rustup().update(toolchain),
            )
            .on(toolchain),
            SUCCESS,
            cx,
        );
    }

    /// Brings every installed toolchain up to date.
    pub fn update_every_toolchain(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        self.run(
            Task::one(
                tr!("state.toolchain.update_all.about"),
                tr!("state.toolchain.update_all.done"),
                After::ReloadToolchains,
                snapshot.rustup().update_all(),
            ),
            SUCCESS,
            cx,
        );
    }

    /// Asks rustup which installed toolchains have a newer version.
    pub fn check_toolchain_updates(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        self.run(
            Task::one(
                tr!("state.toolchain.check.about"),
                // Replaced by what the check reports.
                String::new(),
                After::Updates,
                snapshot.rustup().check(),
            ),
            // `rustup check` exits with 100 once it finds an update.
            CHECK_SUCCESS_CODES,
            cx,
        );
    }

    /// Asks the registries which installed crates have a newer version.
    pub fn check_crate_updates(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        let Ok(crates) = &snapshot.crates else {
            return;
        };
        let crates = crates.clone();
        let config = Self::config_table(snapshot);
        let credentials = Self::credentials_table(snapshot);
        self.crate_updates = Some(Loadable::Loading);
        self.crate_read += 1;
        let read = self.crate_read;
        cx.notify();

        load(
            cx,
            move || crate_updates::check(&crates, config.as_ref(), credentials.as_ref()),
            move |this, found, cx| {
                if this.crate_read != read {
                    return;
                }
                this.crate_updates = Some(match found {
                    Ok(found) => Loadable::Loaded(found),
                    Err(message) => Loadable::Failed(message),
                });
                cx.notify();
            },
        );
    }

    /// Brings up to date crates the last check found newer versions for, one after the other, in
    /// the order they are installed.
    ///
    /// `only` names the ones to bring up to date; every one of them when it is `None`. A crate
    /// that does not update is left as it is, and the ones after it are still tried.
    pub fn update_crates(&mut self, only: Option<&[String]>, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        let Some(cargo) = snapshot.cargo() else {
            cx.emit(Event::Notice {
                message: snapshot.no_cargo(&tr!("state.cannot.update_crates")),
                error: true,
            });
            return;
        };
        let cargo_home = &snapshot.paths.cargo_home.path;
        let host = snapshot.host_triple.as_deref();
        let config = Self::config_table(snapshot);

        // A name picks a crate only while it is the only one of that name: where two installs
        // share one, the crate is picked by its whole identity, as the rows name it.
        let installed = snapshot.crates.as_deref().unwrap_or(&[]);
        let outdated: Vec<_> = self
            .outdated_crates()
            .filter(|(krate, _)| {
                only.is_none_or(|only| {
                    let alone = installed
                        .iter()
                        .filter(|other| other.name == krate.name)
                        .count()
                        == 1;
                    krate.picked(only, alone)
                })
            })
            .collect();
        // A crate whose command cannot be put together is reported and left out: the others are
        // still updated, as they are when one of their commands fails.
        let mut steps = Vec::with_capacity(outdated.len());
        let mut built: Vec<(&InstalledCrate, &CrateUpdate)> = Vec::with_capacity(outdated.len());
        for (krate, update) in &outdated {
            let command = crate_updates::update(
                &cargo,
                cargo_home,
                krate,
                &update.latest,
                config.as_ref(),
                host,
            );
            let invocation = match command {
                Ok(invocation) => invocation,
                Err(reason) => {
                    cx.emit(Event::Notice {
                        message: crate_updates::update_failed(&krate.name, &reason),
                        error: true,
                    });
                    continue;
                }
            };
            steps.push(Step {
                heading: crate_updates::update_heading(&krate.name, &krate.version, &update.latest),
                target: Some(krate.name.clone()),
                invocation,
            });
            built.push((krate, update));
        }
        // One crate makes a job of one command, which the status bar names as such.
        let (subject, done) = match built.as_slice() {
            [] => return,
            [(krate, update)] => (
                steps[0].heading.clone(),
                crate_updates::update_done(&krate.name, &update.latest),
            ),
            many => (
                tr!("state.crates.update.about"),
                tr!("state.crates.update.many_done", count = many.len()),
            ),
        };
        self.run(
            Task {
                subject,
                done,
                after: After::Reload,
                steps,
            },
            SUCCESS,
            cx,
        );
    }

    /// Removes a crate cargo installed globally.
    pub fn uninstall(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        let (Some(cargo), cargo_home) = (snapshot.cargo(), &snapshot.paths.cargo_home.path) else {
            cx.emit(Event::Notice {
                message: snapshot.no_cargo(&tr!("state.cannot.uninstall_crates")),
                error: true,
            });
            return;
        };
        self.run(
            Task::one(
                tr!("state.crates.uninstall.heading", name = name),
                tr!("state.crates.uninstall.done", name = name),
                After::Reload,
                core::crates_meta::uninstall(&cargo, cargo_home, name),
            ),
            SUCCESS,
            cx,
        );
    }

    /// Makes the Cargo project in `root` the open one, and reads it in the background.
    pub fn open_project(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        // Opening it again is what brings it back to the front of the list.
        self.recent.remember(&root);
        self.project = Some(ProjectState {
            root,
            info: Loadable::Loading,
            tree: None,
            tree_with_dev: true,
            updates: None,
        });
        self.read_project(false, cx);
    }

    /// Closes the open project, leaving the page as it is before one is opened.
    ///
    /// Nothing is done with a command of the project's still running: it would have nowhere to
    /// report to, so the button that calls this is disabled while one is.
    pub fn close_project(&mut self, cx: &mut Context<Self>) {
        if self.project.is_none() || self.job().is_some() {
            return;
        }
        self.project = None;
        self.opening = None;
        cx.notify();
    }

    /// Reads the open project again in the background: what it depends on, and the versions its
    /// lock file holds for them.
    ///
    /// The dependency tree follows, once it is looked at. A check that was made knew other
    /// versions, so it is made again.
    pub fn refresh_project(&mut self, cx: &mut Context<Self>) {
        self.read_project(true, cx);
    }

    fn read_project(&mut self, again: bool, cx: &mut Context<Self>) {
        let Some(open) = self.project.as_mut() else {
            return;
        };
        open.info = Loadable::Loading;
        open.tree = None;
        let check_again = again && open.updates.take().is_some();
        let root = open.root.clone();
        // Anything still being read or checked belongs to what this read replaces.
        self.reads.info += 1;
        self.reads.tree += 1;
        self.reads.updates += 1;
        let read = self.reads.info;
        cx.notify();
        let Some(snapshot) = self.snapshot.clone() else {
            // It takes the installation's toolchain to read a project: once there is one.
            self.opening = Some(root);
            return;
        };
        load(
            cx,
            move || project::describe(&root, &snapshot),
            move |this, info, cx| {
                if this.apply_info(read, info) && check_again {
                    this.check_dependency_updates(cx);
                }
            },
        );
    }

    /// Reads the dependency tree of the open project, with or without what its packages are
    /// developed with, unless that is what was read.
    pub fn ensure_tree(&mut self, with_dev: bool, cx: &mut Context<Self>) {
        let (cargo, project) = match self.ready_project() {
            Some(ready) => ready,
            None => return,
        };
        if let Some(open) = self.project.as_mut()
            && open.tree.is_some()
            && open.tree_with_dev == with_dev
        {
            return;
        }
        if let Some(open) = self.project.as_mut() {
            open.tree = Some(Loadable::Loading);
            open.tree_with_dev = with_dev;
        }
        self.reads.tree += 1;
        let read = self.reads.tree;
        cx.notify();
        load(
            cx,
            move || {
                let cargo = cargo.ok_or_else(|| tr!("state.cargo.missing.tree"))?;
                project.tree(&cargo, with_dev)
            },
            move |this, tree, _| {
                this.apply_tree(read, tree);
            },
        );
    }

    /// Asks the registries which dependencies of the open project have a newer version.
    pub fn check_dependency_updates(&mut self, cx: &mut Context<Self>) {
        let Some((_, project)) = self.ready_project() else {
            return;
        };
        let global = self.installation_config();
        let credentials = self.snapshot.as_ref().and_then(Self::credentials_table);
        if let Some(open) = self.project.as_mut() {
            open.updates = Some(Loadable::Loading);
        }
        self.reads.updates += 1;
        let read = self.reads.updates;
        cx.notify();
        load(
            cx,
            move || {
                let config = project::configuration(&project.root, global.as_ref());
                updates::check(&project, config.as_ref(), credentials.as_ref())
            },
            move |this, found, _| {
                this.apply_updates(read, found);
            },
        );
    }

    /// Writes the project as a read brought it back, unless a newer read of it has started since
    /// or the project is no longer open. Returns whether it was written.
    fn apply_info(&mut self, read: u64, info: project::Info) -> bool {
        if self.reads.info != read {
            return false;
        }
        let Some(open) = self.project.as_mut() else {
            return false;
        };
        open.info = Loadable::Loaded(info);
        true
    }

    /// The same for the dependency tree.
    fn apply_tree(&mut self, read: u64, tree: Result<Tree, String>) -> bool {
        if self.reads.tree != read {
            return false;
        }
        let Some(open) = self.project.as_mut() else {
            return false;
        };
        open.tree = Some(match tree {
            Ok(tree) => Loadable::Loaded(tree),
            Err(message) => Loadable::Failed(message),
        });
        true
    }

    /// The same for what a check of the registries found.
    fn apply_updates(&mut self, read: u64, found: Result<DependencyUpdates, String>) -> bool {
        if self.reads.updates != read {
            return false;
        }
        let Some(open) = self.project.as_mut() else {
            return false;
        };
        open.updates = Some(match found {
            Ok(found) => Loadable::Loaded(found),
            Err(message) => Loadable::Failed(message),
        });
        true
    }

    /// The open project as it was last read, and the cargo that works in it; `None` while it is
    /// being read, and when it could not be read.
    fn ready_project(&self) -> Option<(Option<Cargo>, Project)> {
        let open = self.project.as_ref()?;
        let info = match &open.info {
            Loadable::Loaded(info) => info,
            _ => return None,
        };
        let project = info.project.clone().ok()?;
        Some((info.toolchain.cargo.clone(), project))
    }

    /// What the last check said of each dependency of the open project.
    fn checked(&self) -> (&[Dependency], &[DependencyUpdate]) {
        const NOTHING: (&[Dependency], &[DependencyUpdate]) = (&[], &[]);
        let Some(open) = &self.project else {
            return NOTHING;
        };
        match (&open.info, &open.updates) {
            (Loadable::Loaded(info), Some(Loadable::Loaded(found))) => match &info.project {
                Ok(project) => (&project.dependencies, &found.found),
                Err(_) => NOTHING,
            },
            _ => NOTHING,
        }
    }

    /// The dependencies the last check found a newer version for, in the order they are listed.
    ///
    /// A dependency that is no longer locked at the version it was when the registry was asked is
    /// left out: what the registry said then is no longer what it would say.
    pub fn outdated_dependencies(&self) -> impl Iterator<Item = (&Dependency, &DependencyUpdate)> {
        let (dependencies, found) = self.checked();
        updates::outdated(dependencies, found).map(|(dependency, update, _)| (dependency, update))
    }

    /// The dependencies that have somewhere to go: a newer version their requirement admits, or a
    /// newer one still, which only an upgrade that changes the requirement reaches.
    pub fn upgradable_dependencies(
        &self,
    ) -> impl Iterator<Item = (&Dependency, &DependencyUpdate)> {
        let (dependencies, found) = self.checked();
        updates::upgradable(dependencies, found)
    }

    /// Tells the window that something it asked for did not work, in a toast.
    pub fn warn(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        cx.emit(Event::Notice {
            message: message.into(),
            error: true,
        });
    }

    /// What the last check said of `dependency`, while it is locked at the version it was then.
    pub fn dependency_update(&self, dependency: &Dependency) -> Option<&DependencyUpdate> {
        let (_, found) = self.checked();
        found.iter().find(|update| update.is_about(dependency))
    }

    /// Brings up to date the dependencies of the open project that the last check found newer
    /// versions for, one after the other, each as far as its requirement admits.
    ///
    /// `only` names the ones to bring up to date; every one with a newer version when it is
    /// `None`. One that does not update is left as it is, and the ones after it are still tried.
    pub fn update_dependencies(&mut self, only: Option<&[String]>, cx: &mut Context<Self>) {
        // A name picks a row only while it is the only requirement of that name: where a crate
        // is asked for in more than one way, the row is picked by its whole identity.
        let (dependencies, _) = self.checked();
        let unique = |name: &str| {
            dependencies
                .iter()
                .filter(|dependency| dependency.name == name)
                .count()
                == 1
        };
        let outdated: Vec<(&Dependency, &DependencyUpdate)> = self
            .outdated_dependencies()
            .filter(|(dependency, _)| {
                only.is_none_or(|only| dependency.picked(only, unique(&dependency.name)))
            })
            .collect();
        if outdated.is_empty() {
            return;
        }
        let Some((cargo, project)) = self.ready_project() else {
            return;
        };
        let Some(cargo) = cargo else {
            cx.emit(Event::Notice {
                message: tr!("state.cannot.update_dependencies"),
                error: true,
            });
            return;
        };
        let mut steps = Vec::with_capacity(outdated.len());
        for (dependency, update) in &outdated {
            let locked = dependency.locked.as_deref().unwrap_or_default();
            let next = update.update_for(locked).unwrap_or_default();
            steps.push(Step {
                heading: updates::update_heading(&dependency.name, locked, next),
                target: Some(dependency.name.clone()),
                invocation: updates::update(&cargo, &project, dependency),
            });
        }
        let (subject, done) = match steps.as_slice() {
            [] => return,
            [only] => (
                only.heading.clone(),
                updates::update_done(only.target.as_deref().unwrap_or_default()),
            ),
            many => (
                tr!("state.deps.update.about"),
                tr!("state.deps.update.many_done", count = many.len()),
            ),
        };
        self.run(
            Task {
                subject,
                done,
                after: After::ReloadProject,
                steps,
            },
            SUCCESS,
            cx,
        );
    }

    /// What an upgrade of the dependencies named `names` would do: which of them would go to a
    /// version their requirement does not admit, and what writing the new requirement changes in
    /// the manifests. Nothing is written, so this is what a confirmation can show first.
    ///
    /// A dependency whose next version is one its requirement already admits is part of it too,
    /// and is brought up to date in the same job: it asks for nothing more than an update.
    pub fn plan_upgrade(&self, names: &[String]) -> Upgrade {
        let Some((_, project)) = self.ready_project() else {
            return Upgrade::default();
        };
        let mut upgrade = Upgrade {
            root: project.root.clone(),
            ..Upgrade::default()
        };
        for dependency in &project.dependencies {
            // As when updating: a bare name only picks a row that is the only one of its name.
            let alone = project
                .dependencies
                .iter()
                .filter(|other| other.name == dependency.name)
                .count()
                == 1;
            if !dependency.picked(names, alone) {
                continue;
            }
            let Some(update) = self.dependency_update(dependency) else {
                continue;
            };
            let admitted = dependency
                .locked
                .as_deref()
                .and_then(|locked| update.update_for(locked));
            let Some(latest) = update.latest.clone() else {
                if let Some(next) = admitted {
                    upgrade.items.push(UpgradeItem {
                        dependency: dependency.clone(),
                        target: next.to_string(),
                        requirement: None,
                        pinned: false,
                    });
                }
                continue;
            };
            let changes = match project::manifest::changes(&project, dependency, &latest) {
                Ok(changes) => changes,
                Err(message) => {
                    upgrade.refused.push((dependency.name.clone(), message));
                    continue;
                }
            };
            let (before, after) = changes
                .first()
                .map(|change| (change.before.clone(), change.after.clone()))
                .unwrap_or_default();
            upgrade.items.push(UpgradeItem {
                dependency: dependency.clone(),
                target: latest,
                requirement: Some((before.clone(), after)),
                pinned: project::manifest::pinned(&before),
            });
            upgrade.changes.extend(changes);
        }
        upgrade
    }

    /// Writes the requirements an upgrade asks for, then brings the lock file after them.
    ///
    /// The manifests are written first, because cargo reads them to know what it may resolve to;
    /// a command that does not work puts them back, so that a failed upgrade leaves the project as
    /// it was.
    pub fn upgrade(&mut self, upgrade: Upgrade, cx: &mut Context<Self>) {
        // Never rewrite Cargo.toml when another job is already running: `run` would refuse to
        // start and nothing would consume (and revert) the rewritten manifests.
        if upgrade.items.is_empty() || self.job.is_some() {
            return;
        }
        let Some((cargo, project)) = self.ready_project() else {
            return;
        };
        // The plan names manifests by absolute path. An upgrade confirmed before another project
        // was opened must not write into that other project, let alone run cargo in it.
        if upgrade.root != project.root {
            cx.emit(Event::Notice {
                message: tr!("state.upgrade.project_changed"),
                error: true,
            });
            return;
        }
        let Some(cargo) = cargo else {
            cx.emit(Event::Notice {
                message: tr!("state.cannot.update_dependencies"),
                error: true,
            });
            return;
        };
        let written = match project::manifest::apply(&upgrade.changes) {
            Ok(written) => written,
            Err(message) => {
                cx.emit(Event::Notice {
                    message,
                    error: true,
                });
                return;
            }
        };
        if !written.is_empty() {
            let files = upgrade.manifests(&project.root);
            self.log.push(LogLine::Heading(tr!(
                "state.upgrade.manifests",
                files = files.join(&tr!("common.list_separator"))
            )));
        }
        self.written = written;
        // The lock file before the first command runs: when a command does not work the
        // manifests go back, and so must the versions cargo resolved to for them.
        self.lock_before = LockBackup::take(project.workspace_root.join("Cargo.lock"));
        let mut steps = Vec::with_capacity(upgrade.items.len());
        for item in &upgrade.items {
            let heading = match &item.requirement {
                Some((before, after)) => tr!(
                    "state.upgrade.heading",
                    name = item.dependency.name,
                    from = before,
                    to = after,
                    version = item.target
                ),
                None => updates::update_heading(
                    &item.dependency.name,
                    item.dependency.locked.as_deref().unwrap_or_default(),
                    &item.target,
                ),
            };
            // A requirement that moved takes the package with it: the version the lock file holds
            // is named where it has to be told apart, and cargo re-resolves it from there, since
            // the manifest no longer admits it.
            let invocation = updates::update(&cargo, &project, &item.dependency);
            steps.push(Step {
                heading,
                target: Some(item.dependency.name.clone()),
                invocation,
            });
        }
        let (subject, done) = match steps.as_slice() {
            [] => return,
            [only] => (
                only.heading.clone(),
                tr!(
                    "state.upgrade.done",
                    name = only.target.clone().unwrap_or_default()
                ),
            ),
            many => (
                tr!("state.upgrade.about"),
                tr!("state.upgrade.many_done", count = many.len()),
            ),
        };
        if !self.run(
            Task {
                subject,
                done,
                after: After::Upgrade,
                steps,
            },
            SUCCESS,
            cx,
        ) {
            project::manifest::revert(&std::mem::take(&mut self.written));
            self.lock_before = None;
        }
    }

    /// Brings every package of the open project's lock file up to date, as far as the manifests
    /// admit.
    pub fn update_every_dependency(&mut self, cx: &mut Context<Self>) {
        let Some((cargo, project)) = self.ready_project() else {
            return;
        };
        let Some(cargo) = cargo else {
            cx.emit(Event::Notice {
                message: tr!("state.cannot.update_dependencies"),
                error: true,
            });
            return;
        };
        self.run(
            Task::one(
                tr!("state.deps.update_all.about"),
                tr!("state.deps.update_all.done"),
                After::ReloadProject,
                updates::update_all(&cargo, &project.root),
            ),
            SUCCESS,
            cx,
        );
    }

    /// Ends the command that is running.
    pub fn cancel_job(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = self.job.as_mut() {
            job.cancelled = true;
            if let Some(command) = &job.command {
                command.kill();
            }
            cx.notify();
        }
    }

    /// Points the configuration at another index for crates.io.
    pub fn switch_registry(&mut self, choice: Choice, cx: &mut Context<Self>) {
        let Some(cargo_home) = self.cargo_home() else {
            return;
        };
        let label = choice.label();
        load(
            cx,
            move || {
                config_toml::switch_registry(&cargo_home, choice).map_err(|error| error.to_string())
            },
            move |this, written, cx| {
                this.config_written(
                    written,
                    tr!("state.registry.switched", label = label),
                    tr!("state.registry.switch_failed", label = label),
                    cx,
                )
            },
        );
    }

    /// Writes the configuration file over `content`; `Err` says why that text cannot be saved,
    /// so that what was typed stays in the editor to be put right.
    ///
    /// The file is small and written at once: the page that saves it can only keep the text
    /// when it knows the write worked.
    pub fn save_config(&mut self, content: String, cx: &mut Context<Self>) -> Result<(), String> {
        config_toml::validate(&content)?;
        let Some(cargo_home) = self.cargo_home() else {
            return Ok(());
        };
        let written =
            config_toml::save(&cargo_home, &content).map_err(|error| error.to_string())?;
        self.config_written(Ok(written), tr!("state.config.saved"), String::new(), cx);
        Ok(())
    }

    fn config_written(
        &mut self,
        written: Result<core::Written, String>,
        done: String,
        failed: String,
        cx: &mut Context<Self>,
    ) {
        match written {
            Ok(written) => {
                let backup = backup_note(&written);
                if let Some(snapshot) = self.snapshot.as_mut() {
                    snapshot.config = Ok(Some(written.config));
                }
                // The indexes and credentials a check asked about changed: what it found no
                // longer says what the new configuration would find, and a check still in flight
                // is about the old one.
                self.forget_update_checks();
                cx.emit(Event::Notice {
                    message: format!("{done}{backup}"),
                    error: false,
                });
            }
            Err(message) => cx.emit(Event::Notice {
                message: format!("{failed}：{message}"),
                error: true,
            }),
        }
    }

    /// Drops the results of the update checks, and makes sure a check still in flight does not
    /// write its answer to the configuration that replaced what it was asked about.
    fn forget_update_checks(&mut self) {
        self.crate_read += 1;
        self.crate_updates = None;
        self.reads.updates += 1;
        if let Some(open) = self.project.as_mut() {
            open.updates = None;
        }
    }

    /// Reads a toolchain's components and targets unless they are already loaded or loading.
    pub fn ensure_details(&mut self, toolchain: &str, cx: &mut Context<Self>) {
        if self.details.contains_key(toolchain) {
            return;
        }
        let Some(rustup) = self.rustup() else {
            return;
        };
        let Some(toolchain) = self.toolchain(toolchain).cloned() else {
            return;
        };
        let name = toolchain.name.clone();
        self.details.insert(name.clone(), Loadable::Loading);
        cx.notify();

        load(
            cx,
            move || {
                rustup
                    .details(&toolchain)
                    .map_err(|error| error.to_string())
            },
            |this, details: Result<ToolchainDetails, String>, _| {
                this.details.insert(
                    name,
                    match details {
                        Ok(details) => Loadable::Loaded(details),
                        Err(error) => Loadable::Failed(error),
                    },
                );
            },
        );
    }

    /// Writes the initial `config.toml` when the configuration file is missing.
    pub fn create_config(&mut self, cx: &mut Context<Self>) {
        let Some(cargo_home) = self.cargo_home() else {
            return;
        };

        load(
            cx,
            move || {
                config_toml::create_initial(&cargo_home)
                    .map_err(|error| tr!("state.config.create_failed", error = error))
            },
            |this, created: Result<core::CargoConfig, String>, cx| match created {
                Ok(config) => {
                    if let Some(snapshot) = this.snapshot.as_mut() {
                        snapshot.config = Ok(Some(config));
                    }
                    cx.emit(Event::Notice {
                        message: tr!("state.config.created"),
                        error: false,
                    });
                }
                Err(message) => cx.emit(Event::Notice {
                    message,
                    error: true,
                }),
            },
        );
    }

    /// Saves `token` as the token of `registry` (`None` is crates.io), or says here why it
    /// cannot be saved.
    pub fn save_token(
        &mut self,
        registry: Option<&str>,
        token: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        registry::check_token(token)?;
        let Some(cargo_home) = self.cargo_home() else {
            return Ok(());
        };
        let registry = registry.map(str::to_string);
        let token = token.trim().to_string();
        let label = label_of(registry.as_deref());
        let failed = tr!("state.token.save_failed", registry = label);
        load(
            cx,
            move || {
                registry::save_token(&cargo_home, registry.as_deref(), &token)
                    .map_err(|error| error.to_string())
            },
            move |this, files, cx| {
                this.registries_changed(
                    files,
                    move |files| {
                        tr!(
                            "state.token.saved",
                            registry = label,
                            legacy = legacy_note(files)
                        )
                    },
                    failed,
                    cx,
                )
            },
        );
        Ok(())
    }

    /// Takes the token of `registry` (`None` is crates.io) out of the files that hold it.
    pub fn remove_token(&mut self, registry: Option<&str>, cx: &mut Context<Self>) {
        let Some(cargo_home) = self.cargo_home() else {
            return;
        };
        let registry = registry.map(str::to_string);
        let label = label_of(registry.as_deref());
        let failed = tr!("state.token.remove_failed", registry = label);
        load(
            cx,
            move || {
                registry::remove_token(&cargo_home, registry.as_deref())
                    .map_err(|error| error.to_string())
            },
            move |this, files, cx| {
                this.registries_changed(
                    files,
                    move |files| {
                        tr!(
                            "state.token.removed",
                            registry = label,
                            legacy = legacy_note(files)
                        )
                    },
                    failed,
                    cx,
                )
            },
        );
    }

    /// Defines the registry `name` in the configuration with its index at `index`, and saves
    /// `token` for it unless it is blank; `Err` says here why that cannot be done.
    pub fn add_registry(
        &mut self,
        name: &str,
        index: &str,
        token: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        registry::check_name(name)?;
        registry::check_index(index)?;
        let token = token.trim();
        if !token.is_empty() {
            registry::check_token(token)?;
        }
        let name = name.trim().to_string();
        let known = self.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot
                .registries()
                .iter()
                .any(|registry| registry.name.as_deref() == Some(&name))
        });
        if known {
            return Err(tr!("state.registry.known", name = name));
        }
        let Some(cargo_home) = self.cargo_home() else {
            return Ok(());
        };
        let index = index.trim().to_string();
        let token = (!token.is_empty()).then(|| token.to_string());
        let failed = tr!("state.registry.add_failed", name = name);
        let added = name.clone();
        load(
            cx,
            move || {
                registry::add_registry(&cargo_home, &name, &index, token.as_deref())
                    .map_err(|error| error.to_string())
            },
            move |this, files, cx| {
                this.registries_changed(
                    files,
                    move |files| {
                        let backup = files.config.as_ref().map_or_else(String::new, backup_note);
                        let saved = if files.credentials.is_some() {
                            tr!("state.registry.added_token")
                        } else {
                            String::new()
                        };
                        tr!(
                            "state.registry.added",
                            name = added,
                            backup = backup,
                            saved = saved
                        )
                    },
                    failed,
                    cx,
                )
            },
        );
        Ok(())
    }

    /// Takes the registry `name` out of the configuration, and its token with it.
    pub fn remove_registry(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(cargo_home) = self.cargo_home() else {
            return;
        };
        let name = name.to_string();
        let failed = tr!("state.registry.remove_failed", name = name);
        let removed = name.clone();
        load(
            cx,
            move || {
                registry::remove_registry(&cargo_home, &name).map_err(|error| error.to_string())
            },
            move |this, files, cx| {
                this.registries_changed(
                    files,
                    move |files| {
                        let backup = files.config.as_ref().map_or_else(String::new, backup_note);
                        tr!("state.registry.removed", name = removed, backup = backup)
                    },
                    failed,
                    cx,
                )
            },
        );
    }

    /// Takes note of the files a change to the registries left, and says what was done.
    fn registries_changed(
        &mut self,
        files: Result<registry::Files, String>,
        done: impl FnOnce(&registry::Files) -> String,
        failed: String,
        cx: &mut Context<Self>,
    ) {
        match files {
            Ok(files) => {
                if let Some(snapshot) = self.snapshot.as_mut() {
                    if let Some(credentials) = files.credentials.as_ref() {
                        snapshot.credentials = Ok(Some(credentials.clone()));
                    }
                    if let Some(written) = files.config.as_ref() {
                        snapshot.config = Ok(Some(written.config.clone()));
                    }
                }
                self.forget_update_checks();
                cx.emit(Event::Notice {
                    message: done(&files),
                    error: false,
                });
            }
            Err(message) => cx.emit(Event::Notice {
                message: format!("{failed}：{message}"),
                error: true,
            }),
        }
    }

    pub fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.query = query;
        cx.notify();
    }

    fn measure_disk_usage(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let rustup_home = snapshot.paths.rustup_home.path.clone();
        let cargo_home = snapshot.paths.cargo_home.path.clone();
        self.disk = DiskUsage::default();
        cx.notify();

        let size_of = |path: &std::path::Path| {
            core::env::dir_size(path).map_or(DirSize::Missing, DirSize::Bytes)
        };
        load(
            cx,
            // Walking a package cache takes seconds, so it never runs on the UI thread.
            move || (size_of(&rustup_home), size_of(&cargo_home)),
            |this, (rustup_home, cargo_home), _| {
                this.disk = DiskUsage {
                    rustup_home,
                    cargo_home,
                };
            },
        );
    }

    /// Starts the job and follows its commands until the last of them ends or the user cancels
    /// it.
    ///
    /// One job changes the installation at a time: rustup would make the others wait anyway.
    /// Starts the first step of `task`, returning whether it was started.
    fn run(&mut self, task: Task, success_codes: &'static [i32], cx: &mut Context<Self>) -> bool {
        if self.job.is_some() {
            return false;
        }
        let Task {
            subject,
            done,
            after,
            steps,
        } = task;
        let mut steps: VecDeque<Step> = steps.into();
        let Some(step) = steps.pop_front() else {
            return false;
        };
        let now = Instant::now();
        self.log.push(LogLine::Heading(step.heading.clone()));
        self.job = Some(Job {
            subject,
            done,
            output: Vec::new(),
            step,
            steps,
            finished: 0,
            failed: Vec::new(),
            progress: Progress::default(),
            parsed: 0,
            command: None,
            success_codes,
            cancelled: false,
            after,
            started: now,
            step_started: now,
        });
        cx.notify();

        cx.spawn(async move |this, cx| {
            loop {
                let next = this
                    .update(cx, |this, _| {
                        Some(this.job.as_ref()?.step.invocation.clone())
                    })
                    .ok()
                    .flatten();
                let Some(invocation) = next else {
                    return;
                };
                let ended = follow(&this, cx, invocation).await;
                let again = this
                    .update(cx, |this, cx| this.step_ended(ended, cx))
                    .ok()
                    .unwrap_or(false);
                if !again {
                    return;
                }
            }
        })
        .detach();
        true
    }

    /// Records how the job's command ended. Returns whether the job goes on with its next command.
    fn step_ended(
        &mut self,
        ended: io::Result<(ExitStatus, Written)>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(mut job) = self.job.take() else {
            return false;
        };
        let took = job.step_started.elapsed();
        let (result, output) = match ended {
            Ok((status, output)) => (Ok(status), output),
            // A command that could not be followed wrote no more than was read of it.
            Err(error) => (
                Err(error),
                Written {
                    lines: std::mem::take(&mut job.output),
                    count: job.parsed,
                },
            ),
        };
        let succeeded = result
            .as_ref()
            .is_ok_and(|status| job.success_codes.contains(&status.code().unwrap_or(-1)));
        let end = if job.cancelled {
            End::Cancelled(took)
        } else if succeeded {
            End::Done(took)
        } else {
            End::Failed(took)
        };
        // A command that did not work is left as it is, and said so once the job is over. The
        // commands after it still run: one crate that fails to build keeps the rest from being
        // updated to no good end.
        if !succeeded && !job.cancelled {
            let reason = result
                .as_ref()
                .err()
                .map(ToString::to_string)
                .or_else(|| core::process::explain(output.lines.iter().map(String::as_str)))
                .unwrap_or_else(|| tr!("state.failed.unknown"));
            job.failed.push(Failed {
                heading: job.step.heading.clone(),
                target: job.step.target.clone(),
                reason,
                output: output.lines.clone(),
            });
        }
        self.record(output.lines.clone(), end);
        // What the command wrote is kept for what the job says at the end of it.
        job.follow_output(output);
        // A command that was cancelled did not finish: the job ends with it.
        if !job.cancelled {
            job.finished += 1;
        }
        // A command the user cancelled may have changed part of the installation, but it did not
        // work, so the ones after it are not started.
        let next = if job.cancelled {
            None
        } else {
            job.steps.pop_front()
        };
        match next {
            Some(step) => {
                job.start_step(step);
                self.log.push(LogLine::Heading(job.step.heading.clone()));
                self.job = Some(job);
                cx.notify();
                true
            }
            _ => {
                self.finish(job, cx);
                false
            }
        }
    }

    /// Puts a finished command into the terminal: what it wrote, and how it ended. What it was
    /// about went in as it started.
    fn record(&mut self, output: Vec<String>, end: End) {
        self.log.extend(output.into_iter().map(LogLine::Output));
        self.log.push(LogLine::Ended(end));
    }

    /// Closes the job: reads the installation again if it changed anything, and tells the window
    /// how the job ended.
    fn finish(&mut self, job: Job, cx: &mut Context<Self>) {
        // The job is over for everything that showed it, whatever is made of how it ended.
        cx.notify();
        // The commands that worked, as opposed to those that ended without working.
        let worked = job.finished - job.failed.len();
        let mut done = job.done.clone();
        match job.after {
            // `rustup check` says what it found only when it worked, and as far as it got when it
            // did not: a toolchain it could not reach stops it, and the ones it reached before
            // that are worth keeping rather than throwing away with it.
            After::Updates => {
                let found = core::toolchain::parse_check(&job.output.join("\n"));
                if job.failed.is_empty() {
                    self.updates = found;
                    done = summarise_updates(&self.updates);
                } else if !found.is_empty() {
                    for update in found {
                        match self
                            .updates
                            .iter_mut()
                            .find(|known| known.toolchain == update.toolchain)
                        {
                            Some(known) => *known = update,
                            None => self.updates.push(update),
                        }
                    }
                    done = summarise_updates(&self.updates);
                }
            }
            // A command that was cancelled, or that did not work, may already have changed part
            // of the installation.
            After::Reload if worked > 0 || job.cancelled => self.refresh(cx),
            // … or, for a project, part of its lock file.
            After::ReloadProject if worked > 0 || job.cancelled => self.refresh_project(cx),
            // A project whose requirements were rewritten: the lock file follows them once every
            // command worked, and the manifests and the lock file go back when one did not or the
            // user cancelled: cargo may already have moved part of the lock file by then.
            After::Upgrade => {
                if job.failed.is_empty() && !job.cancelled {
                    self.written.clear();
                    self.lock_before = None;
                } else {
                    let written = std::mem::take(&mut self.written);
                    let expected = written.len();
                    let put_back = project::manifest::revert(&written);
                    if put_back > 0 {
                        self.log.push(LogLine::Heading(tr!(
                            "state.upgrade.reverted",
                            count = put_back
                        )));
                    }
                    // Only when every manifest went back does the lock file go back too: put
                    // back alone, it would no longer agree with a manifest that stayed changed.
                    let lock_before = self.lock_before.take();
                    if put_back == expected && lock_before.is_some_and(LockBackup::restore) {
                        self.log
                            .push(LogLine::Heading(tr!("state.upgrade.lock_reverted")));
                    }
                }
                self.refresh_project(cx);
            }
            After::ReloadToolchains if worked > 0 || job.cancelled => {
                self.updates.clear();
                self.refresh(cx);
            }
            _ => {}
        }

        let outcome = if job.cancelled {
            // The command that was running is the one that did not finish, and those after it
            // never started.
            let undone = job.steps.len() + 1;
            let subject = if worked == 0 && undone <= 1 {
                job.subject.clone()
            } else {
                tr!(
                    "state.cancelled.subject",
                    subject = job.subject,
                    worked = worked,
                    undone = undone
                )
            };
            Outcome::Cancelled(subject)
        } else if job.failed.is_empty() {
            Outcome::Done(done)
        } else {
            Outcome::Failed {
                message: failure_message(&job, worked),
                output: failure_output(&job),
            }
        };
        cx.emit(Event::JobEnded(outcome));
    }

    fn toolchain(&self, name: &str) -> Option<&core::Toolchain> {
        self.snapshot.as_ref()?.toolchains.as_ref().ok()?.get(name)
    }

    fn rustup(&self) -> Option<core::toolchain::Rustup> {
        self.snapshot.as_ref().map(Snapshot::rustup)
    }

    fn cargo_home(&self) -> Option<PathBuf> {
        self.snapshot
            .as_ref()
            .map(|snapshot| snapshot.paths.cargo_home.path.clone())
    }

    /// The Cargo configuration as a table, for the parts of it read straight from there.
    fn config_table(snapshot: &Snapshot) -> Option<toml::Table> {
        snapshot.config.as_ref().ok()?.as_ref()?.table()
    }

    /// The tokens of the registries as a table, for the requests that take one.
    fn credentials_table(snapshot: &Snapshot) -> Option<toml::Table> {
        snapshot.credentials.as_ref().ok()?.as_ref()?.table()
    }

    /// The installation's own Cargo configuration, as a table.
    fn installation_config(&self) -> Option<toml::Table> {
        Self::config_table(self.snapshot.as_ref()?)
    }
}

impl Task {
    /// A job of one command. `about` names it without `正在`, as the status bar and the
    /// cancellation take it: `安装工具链 nightly`.
    fn one(about: String, done: String, after: After, invocation: Invocation) -> Self {
        Self {
            subject: about.clone(),
            done,
            after,
            steps: vec![Step {
                heading: about,
                target: None,
                invocation,
            }],
        }
    }

    /// Says that the job's one command is working on the toolchain or crate called `name`.
    fn on(mut self, name: &str) -> Self {
        self.steps[0].target = Some(name.to_string());
        self
    }
}

/// Starts `invocation` and reads its output until it ends.
async fn follow(
    this: &WeakEntity<RustState>,
    cx: &mut AsyncApp,
    invocation: Invocation,
) -> io::Result<(ExitStatus, Written)> {
    let limit = invocation.timeout;
    let program = invocation.program.clone();
    let started = Instant::now();
    let started_command = cx
        .background_executor()
        .spawn(async move { core::process::start(&invocation) })
        .await;
    let command = match started_command {
        Ok(command) => Arc::new(command),
        Err(error) => return Err(error),
    };
    _ = this.update(cx, |this, _| {
        if let Some(job) = this.job.as_mut() {
            job.command = Some(command.clone());
        }
    });

    loop {
        cx.background_executor().timer(OUTPUT_TICK).await;
        let polled = cx
            .background_executor()
            .spawn({
                let command = command.clone();
                async move { command.poll().map(|status| (status, command.output())) }
            })
            .await;
        match polled {
            Ok((None, output)) => {
                // A command given a limit and still running when it is up is ended with what it
                // started, so that a server that never answers cannot hold the job forever.
                if let Some(limit) = limit
                    && started.elapsed() >= limit
                {
                    command.kill();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        tr!(
                            "core.process.timeout",
                            program = program.display(),
                            timeout = format!("{limit:?}")
                        ),
                    ));
                }
                _ = this.update(cx, |this, cx| {
                    if let Some(job) = this.job.as_mut() {
                        job.follow_output(output);
                    }
                    cx.notify();
                })
            }
            // The command has ended and nothing more will come: all it wrote is here.
            Ok((Some(status), output)) => return Ok((status, output)),
            Err(error) => return Err(error),
        }
    }
}

/// What a job of which some commands did not work says of itself: how many worked, and each of
/// those that did not, with why. A job of one command says only why it did not work.
fn failure_message(job: &Job, worked: usize) -> String {
    if job.finished == 1 {
        return job.failed[0].reason.clone();
    }
    let listed = job
        .failed
        .iter()
        .map(|failed| {
            let what = failed
                .target
                .clone()
                .unwrap_or_else(|| failed.heading.clone());
            tr!("state.failure.item", what = what, reason = failed.reason)
        })
        .collect::<Vec<_>>()
        .join(&tr!("state.failure.separator"));
    if worked == 0 {
        tr!(
            "state.failure.none",
            subject = job.subject,
            count = job.failed.len(),
            listed = listed
        )
    } else {
        tr!(
            "state.failure.some",
            subject = job.subject,
            worked = worked,
            count = job.failed.len(),
            listed = listed
        )
    }
}

/// What the commands that did not work wrote, each under what it was about when more than one
/// command ran: what the dialog that shows a failure shows.
fn failure_output(job: &Job) -> Vec<String> {
    let mut lines = Vec::new();
    for failed in &job.failed {
        if job.finished > 1 {
            lines.push(tr!("state.failure.heading", heading = failed.heading));
        }
        lines.extend(failed.output.iter().cloned());
    }
    lines
}

/// What to say about a check, in one line.
fn summarise_updates(updates: &[Update]) -> String {
    let outdated: Vec<&Update> = updates
        .iter()
        .filter(|update| update.version.is_some())
        .collect();
    match outdated.as_slice() {
        [] => tr!("state.updates.all_current"),
        [one] => tr!("state.updates.one", toolchain = one.toolchain),
        many => tr!("state.updates.many", count = many.len()),
    }
}

/// What the interface calls a registry: `crates.io`, or its name.
fn label_of(registry: Option<&str>) -> String {
    registry.unwrap_or("crates.io").to_string()
}

/// Where the previous version of a configuration that was just written is kept: `，原文件备份为
/// config.toml.bak`.
fn backup_note(written: &core::Written) -> String {
    written.backup.as_ref().map_or_else(String::new, |path| {
        tr!(
            "state.backup",
            file = path.file_name().unwrap_or_default().to_string_lossy()
        )
    })
}

/// What else went with a token: the old one in the configuration, `，并移除了 config.toml 里的旧
/// token`.
fn legacy_note(files: &registry::Files) -> String {
    files.config.as_ref().map_or_else(String::new, |written| {
        tr!("state.legacy_token", backup = backup_note(written))
    })
}

/// A duration as a clock reads it: `00:12`, `03:05`, `1:02:03`.
pub fn format_elapsed(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let (hours, rest) = (seconds / 3600, seconds % 3600);
    let (minutes, seconds) = (rest / 60, rest % 60);
    match hours {
        0 => format!("{minutes:02}:{seconds:02}"),
        hours => format!("{hours}:{minutes:02}:{seconds:02}"),
    }
}

/// Runs `work` on a background thread, then hands its result to `apply` back on the UI thread
/// and re-renders whatever shows the state.
fn load<T: Send + 'static>(
    cx: &mut Context<RustState>,
    work: impl FnOnce() -> T + Send + 'static,
    apply: impl FnOnce(&mut RustState, T, &mut Context<RustState>) + 'static,
) {
    cx.spawn(async move |this, cx| {
        let result = cx.background_executor().spawn(async move { work() }).await;
        _ = this.update(cx, |this, cx| {
            apply(this, result, cx);
            cx.notify();
        });
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui_kit::{AppContext as _, Entity, TestAppContext};

    use super::*;
    use crate::ui::test_support::{fake_installation, project_state, snapshot_of};

    #[test]
    fn elapsed_time_reads_like_a_clock() {
        let elapsed = |seconds: u64| format_elapsed(Duration::from_secs(seconds));

        assert_eq!(elapsed(0), "00:00");
        assert_eq!(elapsed(12), "00:12");
        assert_eq!(elapsed(185), "03:05");
        assert_eq!(elapsed(3600), "1:00:00");
        assert_eq!(elapsed(3723), "1:02:03");
        assert_eq!(format_elapsed(Duration::from_millis(12_999)), "00:12");
    }

    #[test]
    fn how_far_a_command_has_got_is_read_off_what_it_writes() {
        let mut progress = Progress::default();
        // Nothing said yet, nothing to show.
        assert_eq!(progress.summary(), None);
        progress.read("    Finished `release` profile [optimized]");
        assert_eq!(progress.summary(), None);

        // `cargo install`, from the index through the build to the executable.
        let cargo = [
            ("  Installing ripgrep v14.1.1", "安装中"),
            ("    Updating crates.io index", "更新索引"),
            ("  Downloaded libc v0.2.155", "下载中 · 1 个"),
            ("  Downloaded grep v0.3.1", "下载中 · 2 个"),
            ("   Compiling proc-macro2 v1.0.86", "编译中 · 1 个"),
            ("   Compiling quote v1.0.36", "编译中 · 2 个"),
            // The same, in the colors cargo writes when it was told to use them anyway.
            (
                "\u{1b}[1m\u{1b}[32m   Compiling serde v1.0.200\u{1b}[0m",
                "编译中 · 3 个",
            ),
            (
                "    Finished `release` profile [optimized]",
                "编译中 · 3 个",
            ),
            ("  Installing /Users/x/.cargo/bin/rg", "安装中"),
            ("   Installed package `ripgrep v14.1.1`", "安装中 · 1 个"),
        ];
        for (line, expected) in cargo {
            progress.read(line);
            assert_eq!(progress.summary().as_deref(), Some(expected), "{line}");
        }

        // `rustup toolchain install`, which says what it does behind an `info: `.
        let mut rustup = Progress::default();
        let rustup_lines = [
            (
                "info: syncing channel updates for 'stable-aarch64-apple-darwin'",
                "更新索引",
            ),
            (
                "info: latest update on 2026-01-01, rust version 1.90.0",
                "更新索引",
            ),
            ("info: downloading component 'cargo'", "下载中 · 1 个"),
            ("info: downloading component 'rust-std'", "下载中 · 2 个"),
            ("info: installing component 'cargo'", "安装中 · 1 个"),
            ("info: uninstalling component 'rust-docs'", "移除中"),
        ];
        for (line, expected) in rustup_lines {
            rustup.read(line);
            assert_eq!(rustup.summary().as_deref(), Some(expected), "{line}");
        }

        // `cargo update`, which updates packages rather than compiling them.
        let mut update = Progress::default();
        let update_lines = [
            ("    Updating crates.io index", "更新索引"),
            ("    Updating anyhow v1.0.100 -> v1.0.105", "更新中 · 1 个"),
            ("    Updating serde v1.0.200 -> v1.0.229", "更新中 · 2 个"),
            ("    Unchanged tool v1.0.0", "更新中 · 2 个"),
        ];
        for (line, expected) in update_lines {
            update.read(line);
            assert_eq!(update.summary().as_deref(), Some(expected), "{line}");
        }
    }

    #[test]
    fn the_bar_of_a_job_shows_the_batch_and_the_command_it_runs() {
        let job = |done, total, share| JobProgress {
            title: String::new(),
            done,
            total,
            failed: 0,
            phase: None,
            share,
            elapsed: Duration::ZERO,
        };

        // Nothing to count yet: the bar keeps moving rather than sitting empty.
        assert_eq!(job(0, 1, None).overall(), None);
        assert_eq!(job(0, 3, None).overall(), None);
        // The third of three commands done.
        let third = job(1, 3, None).overall().expect("a share");
        assert!((third - 33.33).abs() < 0.01, "{third}");
        // The first of three, half way through its own build.
        let half = job(0, 3, Some(50.)).overall().expect("a share");
        assert!((half - 16.67).abs() < 0.01, "{half}");
        // One command on its own is its own build.
        let one = job(0, 1, Some(48.)).overall().expect("a share");
        assert!((one - 48.).abs() < 0.01, "{one}");
        // The last of them, done but for the last line it writes.
        let almost = job(2, 3, Some(90.)).overall().expect("a share");
        assert!((almost - 96.67).abs() < 0.01, "{almost}");
    }

    #[test]
    fn a_frame_of_cargo_s_bar_says_how_much_of_the_build_is_done() {
        let mut progress = Progress::default();
        // The lines it prints beside the bar, as it does without being asked to draw one.
        progress.read("   Compiling proc-macro2 v1.0.86");
        assert_eq!(progress.summary().as_deref(), Some("编译中 · 1 个"));
        assert_eq!(progress.share(), None);

        // The bar itself, which it draws when told to whatever its output is, and which is the
        // one place it says how much of the build there is: twelve of twenty-five units done.
        progress.read("    Building [=====>           ] 12/25: serde, regex, libc");
        assert_eq!(progress.summary().as_deref(), Some("编译中 12/25"));
        let share = progress.share().expect("a share of the build");
        assert!((share - 48.).abs() < 0.01, "{share}");

        // Every frame of it is a line of its own, and the last one says the most.
        progress.read("    Building [=========>       ] 20/25: serde, regex, libc");
        assert_eq!(progress.summary().as_deref(), Some("编译中 20/25"));

        // The same, of what it fetches before it builds.
        progress.read("    Fetching [==>              ] 3/14: crates.io");
        assert_eq!(progress.summary().as_deref(), Some("下载中 3/14"));
        // A line of the counts it draws beside the bar is no frame, and counts nothing new.
        progress.read("      Fetch 1 complete; 1 pending");
        assert_eq!(progress.summary().as_deref(), Some("下载中 3/14"));
    }

    #[test]
    fn the_frames_cargo_draws_again_and_again_are_no_lines_of_the_terminal() {
        for frame in [
            "    Building [=====>           ] 12/25: serde, regex",
            "    Downloading [==>          ] 2/14",
            "    Fetching [==>             ] 3/14",
            " Downloading 3 crates",
            "      Fetch 1 complete; 1 pending",
        ] {
            assert!(redrawn(frame), "{frame}");
        }
        for line in [
            "   Compiling serde v1.0.200",
            " Downloading serde v1.0.200",
            "  Downloaded serde v1.0.200",
            "    Finished `release` profile [optimized]",
            "info: installing component 'cargo'",
        ] {
            assert!(!redrawn(line), "{line}");
        }
    }

    #[test]
    fn the_bar_is_read_for_how_far_the_job_has_got_and_not_kept_for_the_terminal() {
        let mut job = job("更新 ripgrep 14.1.0 → 16.0.0", &[]);
        job.follow_output(Written {
            lines: vec![
                " Downloading 3 crates".to_string(),
                "    Building [=====>           ] 12/25: serde, regex".to_string(),
                "    Building [=========>       ] 20/25: serde, regex".to_string(),
            ],
            count: 3,
        });

        let report = job.report();
        assert_eq!(report.phase.as_deref(), Some("编译中 20/25"));
        assert!((report.share.expect("a share of the build") - 80.).abs() < 0.01);
        // Nothing the bar drew was left for the terminal to show, since it was drawn in place.
        assert!(job.output().is_empty(), "{:?}", job.output());
    }

    #[test]
    fn reading_carries_on_where_it_left_off_once_a_long_build_drops_its_oldest_lines() {
        let mut job = job("更新 ripgrep 14.1.0 → 16.0.0", &[]);
        // As many lines as the terminal keeps, all of them read: the next one is worth reading
        // whatever happens to the list.
        let long = |from: usize, to: usize| {
            (from..to)
                .map(|name| format!("   Compiling crate{name} v1.0.0"))
                .collect::<Vec<_>>()
        };
        job.follow_output(Written {
            lines: long(0, 5_000),
            count: 5_000,
        });
        assert_eq!(job.report().phase.as_deref(), Some("编译中 · 5000 个"));

        // One line more, and the list dropped its first: what was read is not read again, and the
        // frame that came in is.
        let mut kept = long(1, 5_000);
        kept.push("    Building [===>               ] 7/25: a, b".to_string());
        job.follow_output(Written {
            lines: kept,
            count: 5_001,
        });
        assert_eq!(job.report().phase.as_deref(), Some("编译中 7/25"));
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn the_progress_of_the_command_that_runs_is_shown_with_the_rest_of_the_job(
        cx: &mut TestAppContext,
    ) {
        let (state, _) = watched(cx);
        state.update(cx, |state, cx| {
            state.run(
                task(vec![
                    updating(
                        "更新 a 1.0.0 → 1.1.0",
                        "a",
                        "echo '   Compiling a v1.0.0'; echo '   Compiling b v2.0.0'; exec sleep 30",
                    ),
                    updating("更新 b 2.0.0 → 2.1.0", "b", "echo two"),
                ]),
                SUCCESS,
                cx,
            )
        });

        // The lines the command writes are read as they come, and said in a few words beside how
        // many of the job's commands are done.
        let mut report = None;
        for _ in 0..200 {
            tick(cx);
            report = state.read_with(cx, |state, _| state.job().map(|job| job.report()));
            if report
                .as_ref()
                .is_some_and(|report| report.phase.as_deref() == Some("编译中 · 2 个"))
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let report = report.expect("the job to run");
        assert_eq!(report.title, "正在更新全局包 a（1/2）");
        // The number beside the bar is the one the title counts by, not the one already done:
        // either alone would read as 1 of 2 here, and both together must not disagree.
        assert_eq!(report.current(), 1);
        assert_eq!((report.done, report.total, report.failed), (0, 2, 0));
        assert_eq!(report.phase.as_deref(), Some("编译中 · 2 个"));

        state.update(cx, |state, cx| state.cancel_job(cx));
        let_job_end(cx, &state);
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn the_command_after_one_that_did_not_work_starts_with_no_progress_of_its_own(
        cx: &mut TestAppContext,
    ) {
        let (state, _) = watched(cx);
        state.update(cx, |state, cx| {
            state.run(
                task(vec![
                    updating(
                        "更新 a 1.0.0 → 1.1.0",
                        "a",
                        "echo '   Compiling a v1.0.0'; exit 101",
                    ),
                    updating("更新 b 2.0.0 → 2.1.0", "b", "exec sleep 30"),
                ]),
                SUCCESS,
                cx,
            )
        });

        // Once the first command ended, what it compiled says nothing of the one after it.
        let mut report = None;
        for _ in 0..200 {
            tick(cx);
            report = state.read_with(cx, |state, _| state.job().map(|job| job.report()));
            if report.as_ref().is_some_and(|report| report.done == 1) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let report = report.expect("the job to run");
        assert_eq!(report.title, "正在更新全局包 b（2/2）");
        assert_eq!(report.current(), 2);
        assert_eq!((report.done, report.total, report.failed), (1, 2, 1));
        assert_eq!(report.phase, None);

        state.update(cx, |state, cx| state.cancel_job(cx));
        let_job_end(cx, &state);
    }

    #[test]
    fn a_command_s_end_says_how_it_went_and_how_long_it_took() {
        let took = Duration::from_secs(75);

        assert_eq!(End::Done(took).label(), "完成，用时 01:15");
        assert_eq!(End::Failed(took).label(), "失败，用时 01:15");
        assert_eq!(End::Cancelled(Duration::ZERO).label(), "已取消，用时 00:00");
    }

    fn line(text: &str) -> LogLine {
        LogLine::Output(text.to_string())
    }

    /// A job whose one command has written `output` so far.
    fn job(heading: &str, output: &[&str]) -> Job {
        let now = Instant::now();
        Job {
            subject: heading.to_string(),
            done: "done".into(),
            output: output.iter().map(|text| text.to_string()).collect(),
            step: Step {
                heading: heading.to_string(),
                target: None,
                invocation: Invocation::new("sh", &[]),
            },
            steps: VecDeque::new(),
            finished: 0,
            failed: Vec::new(),
            progress: Progress::default(),
            parsed: 0,
            command: None,
            success_codes: SUCCESS,
            cancelled: false,
            after: After::Reload,
            started: now,
            step_started: now,
        }
    }

    #[test]
    fn the_terminal_s_text_is_what_it_shows_one_line_under_the_other() {
        let mut state = RustState::with_log(vec![
            LogLine::Heading("更新工具链 stable".into()),
            line("info: syncing channel updates for 'stable'"),
            LogLine::Ended(End::Done(Duration::from_secs(9))),
            LogLine::Heading("更新 ripgrep 14.1.0 → 16.0.0".into()),
        ]);
        assert_eq!(
            state.terminal_text(),
            "── 更新工具链 stable\n\
             info: syncing channel updates for 'stable'\n\
             完成，用时 00:09\n\
             ── 更新 ripgrep 14.1.0 → 16.0.0\n"
        );
        assert_eq!(
            state.last_command(),
            Some(("更新工具链 stable", End::Done(Duration::from_secs(9))))
        );

        // What the command that runs has written comes last.
        state.job = Some(job(
            "更新 ripgrep 14.1.0 → 16.0.0",
            &["   Compiling ripgrep v16.0.0", "    Finished"],
        ));
        assert!(state.terminal_text().ends_with(
            "── 更新 ripgrep 14.1.0 → 16.0.0\n   Compiling ripgrep v16.0.0\n    Finished\n"
        ));

        // Clearing the terminal leaves what that command writes from then on.
        state.log.clear();
        assert_eq!(state.last_command(), None);
        assert_eq!(
            state.terminal_text(),
            "   Compiling ripgrep v16.0.0\n    Finished\n"
        );
    }

    fn snapshot(crates: &[(&str, &str)]) -> Snapshot {
        Snapshot {
            paths: core::env::RustPaths::resolve(None, None, None),
            rustup_program: PathBuf::new(),
            rustup: None,
            host_triple: None,
            toolchains: Ok(core::ToolchainSet::default()),
            crates: Ok(crates
                .iter()
                .map(|(name, version)| InstalledCrate {
                    name: name.to_string(),
                    version: version.to_string(),
                    bins: Vec::new(),
                    source: core::CrateSource::Registry("https://index.crates.io/".into()),
                    options: Default::default(),
                })
                .collect()),
            config: Ok(None),
            credentials: Ok(None),
        }
    }

    fn update_of(name: &str, installed: &str, latest: &str) -> CrateUpdate {
        CrateUpdate {
            name: name.into(),
            installed: installed.into(),
            latest: latest.into(),
            source: core::CrateSource::Registry("https://index.crates.io/".into()),
        }
    }

    /// What is offered as an update, as `(crate, version)`, in the order of the list.
    fn offered(state: &RustState) -> Vec<(&str, &str)> {
        state
            .outdated_crates()
            .map(|(krate, update)| (krate.name.as_str(), update.latest.as_str()))
            .collect()
    }

    #[test]
    fn an_update_is_offered_for_as_long_as_the_crate_is_at_the_version_that_was_asked_about() {
        let mut state = RustState::with_log(Vec::new());
        // Before any check nothing is offered.
        assert_eq!(offered(&state), Vec::<(&str, &str)>::new());

        state.crate_updates = Some(Loadable::Loaded(CrateUpdates {
            updates: vec![
                update_of("ripgrep", "14.1.0", "16.0.0"),
                update_of("just", "1.5.11", "1.59.0"),
            ],
            ..Default::default()
        }));
        // Nor is anything for a crate that is not installed.
        assert_eq!(offered(&state), Vec::<(&str, &str)>::new());

        state.snapshot = Some(snapshot(&[
            ("ripgrep", "14.1.0"),
            ("just", "1.5.11"),
            ("starship", "1.20.0"),
        ]));
        assert_eq!(offered(&state), [("ripgrep", "16.0.0"), ("just", "1.59.0")]);
        let crates = state.snapshot.as_ref().unwrap().crates.as_ref().unwrap();
        assert_eq!(
            state
                .crate_update(&crates[0])
                .map(|update| update.latest.as_str()),
            Some("16.0.0")
        );
        assert_eq!(state.crate_update(&crates[2]), None);

        // ripgrep has moved on since the check, by whatever hand: what the registry said then
        // is not what it would say now.
        state.snapshot = Some(snapshot(&[("ripgrep", "16.0.0"), ("just", "1.5.11")]));
        assert_eq!(offered(&state), [("just", "1.59.0")]);

        // While the registries are being asked again, nothing is offered.
        state.crate_updates = Some(Loadable::Loading);
        assert_eq!(offered(&state), Vec::<(&str, &str)>::new());
    }

    /// A command of a job that runs `script`.
    fn step(heading: &str, script: &str) -> Step {
        Step {
            heading: heading.to_string(),
            target: None,
            invocation: Invocation::new("sh", &["-c", script]),
        }
    }

    /// The same, working on a crate or toolchain called `target`.
    fn updating(heading: &str, target: &str, script: &str) -> Step {
        Step {
            target: Some(target.to_string()),
            ..step(heading, script)
        }
    }

    fn task(steps: Vec<Step>) -> Task {
        Task {
            subject: "更新全局包".into(),
            done: format!("{} 个全局包已更新", steps.len()),
            after: After::Updates,
            steps,
        }
    }

    /// A state whose events are kept, to see what it told the window.
    fn watched(cx: &mut TestAppContext) -> (Entity<RustState>, Entity<Vec<Event>>) {
        cx.update(|cx| {
            let state = cx.new(|_| RustState::with_log(Vec::new()));
            let events = cx.new(|_| Vec::new());
            cx.subscribe(&state, {
                let events = events.clone();
                move |_, event: &Event, cx| {
                    events.update(cx, |events, _| events.push(event.clone()))
                }
            })
            .detach();
            (state, events)
        })
    }

    fn tick(cx: &mut TestAppContext) {
        cx.executor().advance_clock(OUTPUT_TICK);
        cx.run_until_parked();
    }

    /// Reads the job's title and what its command has written.
    fn progress(
        state: &Entity<RustState>,
        cx: &mut TestAppContext,
    ) -> Option<(String, Vec<String>)> {
        state.read_with(cx, |state, _| {
            state.job().map(|job| (job.title(), job.output().to_vec()))
        })
    }

    /// Lets the job run to its end. Its clock is the test's, which is moved on for it to read its
    /// commands by; the commands themselves take what time they take.
    fn let_job_end(cx: &mut TestAppContext, state: &Entity<RustState>) {
        for _ in 0..600 {
            tick(cx);
            if progress(state, cx).is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the job did not end");
    }

    /// What the terminal was left with, without how long each command took.
    fn terminal(state: &RustState) -> Vec<String> {
        state
            .log
            .iter()
            .map(|line| match line {
                LogLine::Heading(heading) => format!("── {heading}"),
                LogLine::Output(output) => output.clone(),
                LogLine::Ended(End::Done(_)) => "完成".into(),
                LogLine::Ended(End::Failed(_)) => "失败".into(),
                LogLine::Ended(End::Cancelled(_)) => "已取消".into(),
            })
            .collect()
    }

    fn terminal_of(state: &Entity<RustState>, cx: &mut TestAppContext) -> Vec<String> {
        cx.update(|cx| terminal(state.read(cx)))
    }

    fn events_of(events: &Entity<Vec<Event>>, cx: &mut TestAppContext) -> Vec<Event> {
        events.read_with(cx, |events, _| events.clone())
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_job_runs_its_commands_in_turn_and_the_terminal_shows_all_of_them(cx: &mut TestAppContext) {
        let (state, events) = watched(cx);
        state.update(cx, |state, cx| {
            state.run(
                task(vec![
                    step("更新 a 1.0.0 → 1.1.0", "echo one"),
                    step(
                        "更新 b 2.0.0 → 2.1.0",
                        "echo two; echo 'b - update available: 2.0.0 -> 2.1.0'",
                    ),
                ]),
                SUCCESS,
                cx,
            )
        });
        assert_eq!(
            progress(&state, cx),
            Some(("正在更新全局包（1/2）".into(), Vec::new()))
        );

        let_job_end(cx, &state);

        assert_eq!(progress(&state, cx), None);
        assert_eq!(
            terminal_of(&state, cx),
            [
                "── 更新 a 1.0.0 → 1.1.0",
                "one",
                "完成",
                "── 更新 b 2.0.0 → 2.1.0",
                "two",
                "b - update available: 2.0.0 -> 2.1.0",
                "完成",
            ]
        );
        // The last command's report is what the job has to say for itself.
        assert_eq!(
            events_of(&events, cx),
            [Event::JobEnded(Outcome::Done("b 有可用更新".into()))]
        );
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_command_that_fails_leaves_the_rest_to_run_and_the_job_lists_what_did_not_work(
        cx: &mut TestAppContext,
    ) {
        let (state, events) = watched(cx);
        state.update(cx, |state, cx| {
            state.run(
                task(vec![
                    updating("更新 a 1.0.0 → 1.1.0", "a", "echo one"),
                    updating(
                        "更新 b 2.0.0 → 2.1.0",
                        "b",
                        "echo started; echo 'error: could not compile `b`'; exit 101",
                    ),
                    updating("更新 c 3.0.0 → 3.1.0", "c", "echo three"),
                ]),
                SUCCESS,
                cx,
            )
        });

        let_job_end(cx, &state);

        // What did not work is left as it is, and the commands after it run all the same.
        assert_eq!(
            terminal_of(&state, cx),
            [
                "── 更新 a 1.0.0 → 1.1.0",
                "one",
                "完成",
                "── 更新 b 2.0.0 → 2.1.0",
                "started",
                "error: could not compile `b`",
                "失败",
                "── 更新 c 3.0.0 → 3.1.0",
                "three",
                "完成",
            ]
        );
        // What the job has to say is how many worked, and what did not with why.
        assert_eq!(
            events_of(&events, cx),
            [Event::JobEnded(Outcome::Failed {
                message: "更新全局包：2 个已更新，1 个没有更新（b：error: could not compile `b`）"
                    .into(),
                output: vec![
                    "── 更新 b 2.0.0 → 2.1.0".into(),
                    "started".into(),
                    "error: could not compile `b`".into(),
                ],
            })]
        );

        // Of a job of one command, only why it failed is said.
        state.update(cx, |state, cx| {
            state.run(
                Task::one(
                    "更新 c 3.0.0 → 3.1.0".into(),
                    "c 已更新到 3.1.0".into(),
                    After::Updates,
                    Invocation::new("sh", &["-c", "echo 'error: nope'; exit 1"]),
                ),
                SUCCESS,
                cx,
            )
        });
        let_job_end(cx, &state);
        assert_eq!(
            events_of(&events, cx)[1..],
            [Event::JobEnded(Outcome::Failed {
                message: "error: nope".into(),
                output: vec!["error: nope".into()],
            })]
        );
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn cancelling_stops_the_job_with_the_command_that_is_running(cx: &mut TestAppContext) {
        let (state, events) = watched(cx);
        state.update(cx, |state, cx| {
            state.run(
                task(vec![
                    step("更新 a 1.0.0 → 1.1.0", "echo one; exec sleep 30"),
                    step("更新 b 2.0.0 → 2.1.0", "echo two"),
                ]),
                SUCCESS,
                cx,
            )
        });
        for _ in 0..200 {
            tick(cx);
            if progress(&state, cx).is_some_and(|(_, output)| output == ["one"]) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            progress(&state, cx),
            Some(("正在更新全局包（1/2）".into(), vec!["one".to_string()]))
        );

        state.update(cx, |state, cx| state.cancel_job(cx));
        let_job_end(cx, &state);

        assert_eq!(
            terminal_of(&state, cx),
            ["── 更新 a 1.0.0 → 1.1.0", "one", "已取消"]
        );
        assert_eq!(
            events_of(&events, cx),
            [Event::JobEnded(Outcome::Cancelled(
                "更新全局包（已完成 0 个，未完成 2 个）".into()
            ))]
        );
    }

    /// What the job that runs is doing: its title, the crate its command works on, and the
    /// commands to come, each with the crate it works on.
    type Plan = (String, Option<String>, Vec<(String, Option<String>)>);

    fn plan(state: &RustState) -> Plan {
        let job = state.job().expect("a job to have started");
        (
            job.title(),
            job.target().map(str::to_string),
            job.steps
                .iter()
                .map(|step| (step.heading.clone(), step.target.clone()))
                .collect(),
        )
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn only_the_crates_named_are_updated_in_the_order_they_are_installed(cx: &mut TestAppContext) {
        let home = fake_installation();
        // A state of that installation after a check of the registries, asked to update `only`.
        let asked = |cx: &mut TestAppContext, only: Option<&[String]>| {
            let (state, _) = watched(cx);
            state.update(cx, |state, cx| {
                state.snapshot = Some(snapshot_of(
                    &home,
                    &[
                        ("ripgrep", "14.1.0"),
                        ("just", "1.5.11"),
                        ("starship", "1.20.0"),
                        ("legacy-tool", "0.9.0"),
                    ],
                ));
                state.crate_updates = Some(Loadable::Loaded(CrateUpdates {
                    updates: vec![
                        update_of("ripgrep", "14.1.0", "16.0.0"),
                        update_of("just", "1.5.11", "1.59.0"),
                        update_of("starship", "1.20.0", "1.21.0"),
                    ],
                    ..Default::default()
                }));
                state.update_crates(only, cx);
            });
            state
        };

        // Those named, in the order of the list rather than of the names; one with no newer
        // version to go to is passed over.
        let state = asked(
            cx,
            Some(&["just".into(), "legacy-tool".into(), "ripgrep".into()]),
        );
        assert_eq!(
            state.read_with(cx, |state, _| plan(state)),
            (
                "正在更新全局包 ripgrep（1/2）".into(),
                Some("ripgrep".into()),
                vec![("更新 just 1.5.11 → 1.59.0".into(), Some("just".into()))],
            )
        );

        // Every crate with a newer version when none is named.
        let state = asked(cx, None);
        assert_eq!(
            state.read_with(cx, |state, _| plan(state)),
            (
                "正在更新全局包 ripgrep（1/3）".into(),
                Some("ripgrep".into()),
                vec![
                    ("更新 just 1.5.11 → 1.59.0".into(), Some("just".into())),
                    (
                        "更新 starship 1.20.0 → 1.21.0".into(),
                        Some("starship".into())
                    ),
                ],
            )
        );

        // One crate makes a job of one command, which the status bar names as such.
        let state = asked(cx, Some(&["starship".into()]));
        assert_eq!(
            state.read_with(cx, |state, _| plan(state)),
            (
                "正在更新 starship 1.20.0 → 1.21.0".into(),
                Some("starship".into()),
                Vec::new(),
            )
        );

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }

    /// A state that holds the project of `project_state`, whose events are kept.
    fn with_project(
        cx: &mut TestAppContext,
        home: &Path,
    ) -> (Entity<RustState>, Entity<Vec<Event>>) {
        let (state, events) = watched(cx);
        state.update(cx, |state, cx| {
            state.snapshot = Some(snapshot_of(home, &[]));
            state.project = Some(project_state(home));
            cx.notify();
        });
        (state, events)
    }

    /// What is offered as an update, as `(dependency, version)`, in the order of the list.
    fn offered_dependencies(
        state: &Entity<RustState>,
        cx: &mut TestAppContext,
    ) -> Vec<(String, String)> {
        state.read_with(cx, |state, _| {
            state
                .outdated_dependencies()
                .map(|(dependency, update)| {
                    (
                        dependency.name.clone(),
                        update
                            .update_for(dependency.locked.as_deref().unwrap_or_default())
                            .unwrap_or_default()
                            .to_string(),
                    )
                })
                .collect()
        })
    }

    #[gpui_kit::test]
    fn an_update_is_offered_for_as_long_as_the_dependency_is_locked_where_it_was_when_asked_about(
        cx: &mut TestAppContext,
    ) {
        let home = fake_installation();
        let (state, _) = with_project(cx, &home);
        assert_eq!(
            offered_dependencies(&state, cx),
            [
                ("anyhow".into(), "1.0.105".into()),
                ("serde".into(), "1.0.229".into())
            ]
        );

        // What was said of one that has nothing to update to is still said of it.
        let latest = |cx: &mut TestAppContext, name: &str| {
            state.read_with(cx, |state, _| {
                let project = match &state.project.as_ref().unwrap().info {
                    Loadable::Loaded(info) => info.project.as_ref().unwrap(),
                    _ => unreachable!(),
                };
                let dependency = project
                    .dependencies
                    .iter()
                    .find(|d| d.name == name)
                    .unwrap();
                state
                    .dependency_update(dependency)
                    .map(|update| update.latest.clone())
            })
        };
        assert_eq!(latest(cx, "serde"), Some(Some("2.0.1".into())));
        assert_eq!(latest(cx, "anyhow"), Some(None));
        // Nothing is asked of a dependency no registry has.
        assert_eq!(latest(cx, "pathdep"), None);

        // anyhow was brought up to date by another hand: what the registry said then is not what
        // it would say now.
        state.update(cx, |state, cx| {
            let project = match &mut state.project.as_mut().unwrap().info {
                Loadable::Loaded(info) => info.project.as_mut().unwrap(),
                _ => unreachable!(),
            };
            project.dependencies[0].locked = Some("1.0.105".into());
            cx.notify();
        });
        assert_eq!(
            offered_dependencies(&state, cx),
            [("serde".into(), "1.0.229".into())]
        );

        // While the registries are being asked again, nothing is offered.
        state.update(cx, |state, cx| {
            state.project.as_mut().unwrap().updates = Some(Loadable::Loading);
            cx.notify();
        });
        assert_eq!(
            offered_dependencies(&state, cx),
            Vec::<(String, String)>::new()
        );

        // Nor once no project is open.
        state.update(cx, |state, cx| {
            state.project = None;
            cx.notify();
        });
        assert_eq!(
            offered_dependencies(&state, cx),
            Vec::<(String, String)>::new()
        );
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn only_the_dependencies_named_are_updated_in_the_order_they_are_listed(
        cx: &mut TestAppContext,
    ) {
        let home = fake_installation();
        let asked = |cx: &mut TestAppContext, only: Option<&[String]>| {
            let (state, _) = with_project(cx, &home);
            state.update(cx, |state, cx| state.update_dependencies(only, cx));
            state
        };

        // Those named, in the order of the list rather than of the names; one with nothing to
        // update to, or no registry to ask, is passed over.
        let state = asked(
            cx,
            Some(&["serde".into(), "pathdep".into(), "anyhow".into()]),
        );
        assert_eq!(
            state.read_with(cx, |state, _| plan(state)),
            (
                "正在更新依赖 anyhow（1/2）".into(),
                Some("anyhow".into()),
                vec![("更新 serde 1.0.200 → 1.0.229".into(), Some("serde".into()))]
            )
        );
        // The command names the dependency, runs in the project, and has cargo run the rustc of
        // its toolchain.
        assert_eq!(
            state.read_with(cx, |state, _| state.job().unwrap().step.invocation.clone()),
            Invocation::new(
                home.join("bin").join("cargo").as_path(),
                &["update", "-p", "anyhow"]
            )
            .with_env("RUSTC", home.join("bin").join("rustc"))
            .in_directory("/work/app")
        );

        // Every dependency with a newer version when none is named.
        assert_eq!(
            asked(cx, None).read_with(cx, |state, _| plan(state)),
            (
                "正在更新依赖 anyhow（1/2）".into(),
                Some("anyhow".into()),
                vec![("更新 serde 1.0.200 → 1.0.229".into(), Some("serde".into()))]
            )
        );

        // One dependency makes a job of one command, which the status bar names as such.
        let state = asked(cx, Some(&["serde".into()]));
        assert_eq!(
            state.read_with(cx, |state, _| plan(state)),
            (
                "正在更新 serde 1.0.200 → 1.0.229".into(),
                Some("serde".into()),
                Vec::new()
            )
        );
        // One that is not locked, or has nothing newer, starts nothing.
        for only in [["tool"], ["old"], ["pathdep"]] {
            let only: Vec<String> = only.iter().map(|name| name.to_string()).collect();
            assert!(asked(cx, Some(&only)).read_with(cx, |state, _| state.job().is_none()));
        }
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_row_of_a_dependency_asked_for_twice_is_updated_on_its_own(cx: &mut TestAppContext) {
        let home = fake_installation();
        let (state, _) = with_project(cx, &home);
        let second = state.update(cx, |state, cx| {
            let open = state.project.as_mut().expect("an open project");
            let Loadable::Loaded(info) = &mut open.info else {
                panic!("the project to be loaded");
            };
            let project = info.project.as_mut().expect("a project");
            let mut second = project
                .dependencies
                .iter()
                .find(|dependency| dependency.name == "serde")
                .expect("serde to be a dependency")
                .clone();
            second.requirement = "^1.0.210".into();
            second.locked = Some("1.0.210".into());
            project.dependencies.push(second.clone());
            let Some(Loadable::Loaded(found)) = &mut open.updates else {
                panic!("the updates to be loaded");
            };
            found.found.push(DependencyUpdate {
                name: "serde".into(),
                requirement: "^1.0.210".into(),
                locked: Some("1.0.210".into()),
                compatible: Some("1.0.229".into()),
                latest: Some("2.0.1".into()),
            });
            cx.notify();
            second
        });

        // A bare name does not pick both rows of the one crate: the row is named by its identity.
        state.update(cx, |state, cx| {
            state.update_dependencies(Some(&["serde".to_string()]), cx);
        });
        assert!(
            state.read_with(cx, |state, _| state.job().is_none()),
            "the name alone picks no row"
        );

        let key = second.id();
        state.update(cx, |state, cx| {
            state.update_dependencies(Some(&[key]), cx);
        });

        // Only the row with the requirement that was picked is updated.
        assert_eq!(
            state.read_with(cx, |state, _| plan(state)),
            (
                "正在更新 serde 1.0.210 → 1.0.229".into(),
                Some("serde".into()),
                Vec::new()
            )
        );
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn an_installed_crate_with_a_name_installed_twice_is_updated_on_its_own(
        cx: &mut TestAppContext,
    ) {
        let home = fake_installation();
        let (state, _) = watched(cx);
        let second = state.update(cx, |state, _| {
            let mut snapshot = snapshot_of(&home, &[("ripgrep", "14.1.0")]);
            let crates = snapshot
                .crates
                .as_mut()
                .expect("installed crates to be read");
            let mut second = crates[0].clone();
            second.version = "13.0.0".into();
            crates.push(second.clone());
            state.snapshot = Some(snapshot);
            state.crate_updates = Some(Loadable::Loaded(CrateUpdates {
                updates: vec![
                    CrateUpdate {
                        name: "ripgrep".into(),
                        installed: "14.1.0".into(),
                        latest: "16.0.0".into(),
                        source: core::CrateSource::Registry("https://index.crates.io/".into()),
                    },
                    CrateUpdate {
                        name: "ripgrep".into(),
                        installed: "13.0.0".into(),
                        latest: "15.0.0".into(),
                        source: core::CrateSource::Registry("https://index.crates.io/".into()),
                    },
                ],
                ..Default::default()
            }));
            second
        });

        // A bare name does not pick both installs of the one crate: it is named by its identity.
        state.update(cx, |state, cx| {
            state.update_crates(Some(&["ripgrep".to_string()]), cx);
        });
        assert!(
            state.read_with(cx, |state, _| state.job().is_none()),
            "the name alone picks no crate"
        );

        let key = second.id();
        state.update(cx, |state, cx| {
            state.update_crates(Some(&[key]), cx);
        });

        assert_eq!(
            state.read_with(cx, |state, _| plan(state)),
            (
                "正在更新 ripgrep 13.0.0 → 15.0.0".into(),
                Some("ripgrep".into()),
                Vec::new()
            )
        );
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn updating_everything_is_one_cargo_update_in_the_project(cx: &mut TestAppContext) {
        let home = fake_installation();
        let (state, _) = with_project(cx, &home);

        state.update(cx, |state, cx| state.update_every_dependency(cx));

        let job = state.read_with(cx, |state, _| {
            let job = state.job().expect("a job to have started");
            (job.title(), job.step.invocation.clone())
        });
        assert_eq!(job.0, "正在更新全部依赖");
        assert_eq!(
            job.1,
            Invocation::new(home.join("bin").join("cargo").as_path(), &["update"])
                .with_env("RUSTC", home.join("bin").join("rustc"))
                .in_directory("/work/app")
        );

        std::fs::remove_dir_all(&home).expect("to remove the fake toolchain");
    }

    /// `rustup check` asks about one toolchain after another, and stops at the first it cannot
    /// reach: whatever it said of the ones before that is still worth keeping, rather than lost
    /// with the ones it never got to.
    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_check_that_stops_at_a_toolchain_keeps_what_it_said_of_the_ones_before_it(
        cx: &mut TestAppContext,
    ) {
        let (state, events) = watched(cx);
        state.update(cx, |state, cx| {
            // What the check before this one said of a toolchain this one never reaches.
            state.updates = vec![Update {
                toolchain: "beta".into(),
                version: None,
            }];
            state.run(
                Task::one(
                    "检查工具链更新".into(),
                    String::new(),
                    After::Updates,
                    Invocation::new(
                        "sh",
                        &[
                            "-c",
                            "printf 'stable-x86_64-unknown-linux-gnu - update available: 1.85.0 -> 1.86.0\nnightly-x86_64-unknown-linux-gnu - up to date: 1.88.0\nerror: could not download file\n'; exit 1",
                        ],
                    ),
                ),
                CHECK_SUCCESS_CODES,
                cx,
            );
        });
        let_job_end(cx, &state);

        state.read_with(cx, |state, _| {
            assert_eq!(
                state.updates,
                [
                    Update {
                        toolchain: "beta".into(),
                        version: None,
                    },
                    Update {
                        toolchain: "stable-x86_64-unknown-linux-gnu".into(),
                        version: Some("1.86.0".into()),
                    },
                    Update {
                        toolchain: "nightly-x86_64-unknown-linux-gnu".into(),
                        version: None,
                    },
                ]
            );
        });
        // The toolchain it could not reach is still said to have stopped the check.
        assert!(matches!(
            events.read_with(cx, |events, _| events.last().cloned()),
            Some(Event::JobEnded(Outcome::Failed { .. }))
        ));
    }

    /// A job that stands in for one already running: no command is spawned from it.
    fn busy_job() -> Job {
        Job {
            subject: String::new(),
            done: String::new(),
            output: Vec::new(),
            step: Step {
                heading: String::new(),
                target: None,
                invocation: Invocation::new("true", &[]),
            },
            steps: VecDeque::new(),
            finished: 0,
            failed: Vec::new(),
            progress: Progress::default(),
            parsed: 0,
            command: None,
            success_codes: SUCCESS,
            cancelled: false,
            after: After::Upgrade,
            started: Instant::now(),
            step_started: Instant::now(),
        }
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn an_upgrade_waits_until_the_running_job_is_over_before_writing_manifests(
        cx: &mut TestAppContext,
    ) {
        let home = fake_installation();
        let (state, _events) = with_project(cx, &home);
        let root = std::env::temp_dir().join(format!("rsup-upgrade-busy-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let manifest = root.join("Cargo.toml");
        let content = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nserde = \"1.0\"\n";
        std::fs::write(&manifest, content).unwrap();

        state.update(cx, |state, cx| {
            let info = match &state.project.as_ref().unwrap().info {
                Loadable::Loaded(info) => info,
                _ => panic!("the test project is loaded"),
            };
            let dependency = info
                .project
                .as_ref()
                .unwrap()
                .dependencies
                .iter()
                .find(|dependency| dependency.name == "serde")
                .unwrap()
                .clone();
            state.job = Some(busy_job());
            state.upgrade(
                Upgrade {
                    root: std::env::temp_dir(),
                    items: vec![UpgradeItem {
                        dependency,
                        target: "1.0.229".into(),
                        requirement: Some(("1.0".into(), "1.0.229".into())),
                        pinned: false,
                    }],
                    changes: vec![project::manifest::Change {
                        manifest: manifest.clone(),
                        table: vec!["dependencies".into()],
                        key: "serde".into(),
                        before: "1.0".into(),
                        after: "1.0.229".into(),
                    }],
                    refused: Vec::new(),
                },
                cx,
            );
        });

        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), content);
        state.read_with(cx, |state, _| assert!(state.written.is_empty()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[gpui_kit::test]
    fn an_upgrade_confirmed_before_another_project_was_opened_writes_nothing(
        cx: &mut TestAppContext,
    ) {
        let home = fake_installation();
        let (state, events) = with_project(cx, &home);
        let dir = std::env::temp_dir().join(format!("rsup-upgrade-other-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("Cargo.toml");
        let content = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nserde = \"1.0\"\n";
        std::fs::write(&manifest, content).unwrap();

        state.update(cx, |state, cx| {
            let plan = Upgrade {
                root: PathBuf::from("/work/app"),
                items: vec![UpgradeItem {
                    dependency: state.ready_project().unwrap().1.dependencies[2].clone(),
                    target: "1.0.229".into(),
                    requirement: Some(("1.0".into(), "1.0.229".into())),
                    pinned: false,
                }],
                changes: vec![project::manifest::Change {
                    manifest: manifest.clone(),
                    table: vec!["dependencies".into()],
                    key: "serde".into(),
                    before: "1.0".into(),
                    after: "1.0.229".into(),
                }],
                refused: Vec::new(),
            };
            // Another project has been opened since the confirmation was shown.
            let open = state.project.as_mut().unwrap();
            open.root = PathBuf::from("/work/other");
            if let Loadable::Loaded(info) = &mut open.info {
                info.project.as_mut().unwrap().root = PathBuf::from("/work/other");
                info.project.as_mut().unwrap().workspace_root = PathBuf::from("/work/other");
            }
            state.upgrade(plan, cx);
        });

        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), content);
        state.read_with(cx, |state, _| {
            assert!(state.written.is_empty());
            assert!(state.job.is_none());
        });
        let notices = events.read_with(cx, |events, _| events.clone());
        assert!(
            notices
                .iter()
                .any(|event| matches!(event, Event::Notice { error: true, .. })),
            "{notices:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[gpui_kit::test]
    fn a_read_that_comes_back_after_the_project_moved_on_is_dropped(cx: &mut TestAppContext) {
        let home = fake_installation();
        let (state, _) = with_project(cx, &home);
        let (old_info, old_updates) = state.read_with(cx, |state, _| {
            let open = state.project.as_ref().expect("an open project");
            let info = match &open.info {
                Loadable::Loaded(info) => info.clone(),
                _ => panic!("the test project is loaded"),
            };
            let updates = match &open.updates {
                Some(Loadable::Loaded(found)) => found.clone(),
                _ => panic!("the test project has updates"),
            };
            (info, updates)
        });
        let (info_read, tree_read, updates_read) = state.update(cx, |state, cx| {
            state.read_project(false, cx);
            (state.reads.info, state.reads.tree, state.reads.updates)
        });

        // The project is opened again before the read comes back.
        let other = std::env::temp_dir().join(format!("rsup-other-{}", std::process::id()));
        std::fs::create_dir_all(&other).unwrap();
        state.update(cx, |state, cx| {
            let mut next = project_state(&home);
            next.root = other.clone();
            next.updates = None;
            state.project = Some(next);
            state.read_project(false, cx);
        });

        let accepted = state.update(cx, |state, _| {
            (
                state.apply_info(info_read, old_info.clone()),
                state.apply_tree(tree_read, Ok(Tree::default())),
                state.apply_updates(updates_read, Ok(old_updates.clone())),
            )
        });
        assert_eq!(accepted, (false, false, false));
        state.read_with(cx, |state, _| {
            let open = state.project.as_ref().expect("an open project");
            assert_eq!(open.root, other);
            assert_eq!(open.info, Loadable::Loading);
            assert_eq!(open.tree, None);
            assert_eq!(open.updates, None);
        });

        // What the newest read brings back is written as usual.
        let (info_read, tree_read, updates_read) = state.read_with(cx, |state, _| {
            (state.reads.info, state.reads.tree, state.reads.updates)
        });
        let accepted = state.update(cx, |state, _| {
            (
                state.apply_info(info_read, old_info),
                state.apply_tree(tree_read, Ok(Tree::default())),
                state.apply_updates(updates_read, Ok(old_updates)),
            )
        });
        assert_eq!(accepted, (true, true, true));
        state.read_with(cx, |state, _| {
            let open = state.project.as_ref().expect("an open project");
            assert_eq!(open.root, other);
            assert!(matches!(open.info, Loadable::Loaded(_)));
            assert!(matches!(open.tree, Some(Loadable::Loaded(_))));
            assert!(matches!(open.updates, Some(Loadable::Loaded(_))));
        });

        std::fs::remove_dir_all(other).unwrap();
        std::fs::remove_dir_all(home).unwrap();
    }

    #[gpui_kit::test]
    fn a_refresh_reads_the_open_project_again_with_the_new_installation(cx: &mut TestAppContext) {
        let home = fake_installation();
        let root = std::env::temp_dir().join(format!("rsup-refresh-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let (state, _) = with_project(cx, &home);
        state.update(cx, |state, _| {
            state.project.as_mut().unwrap().root = root.clone();
        });

        // Two refreshes are in flight: the flag stays on until both have read the installation,
        // and the first one already reads the project again with what it read.
        state.update(cx, |state, cx| {
            state.refreshes = 2;
            state.refreshing = true;
            state.snapshot_loaded(snapshot_of(&home, &[]), cx);
        });
        state.read_with(cx, |state, _| {
            assert!(state.refreshing);
            let open = state.project.as_ref().unwrap();
            assert_eq!(open.info, Loadable::Loading);
            assert_eq!(open.tree, None);
        });

        state.update(cx, |state, cx| {
            state.snapshot_loaded(snapshot_of(&home, &[]), cx);
        });
        state.read_with(cx, |state, _| {
            assert!(!state.refreshing);
            assert_eq!(state.project.as_ref().unwrap().info, Loadable::Loading);
        });

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_lock_file_that_was_not_there_before_an_upgrade_is_taken_away_again() {
        let root = std::env::temp_dir().join(format!("rsup-lock-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("Cargo.lock");

        let backup = LockBackup::take(path.clone()).expect("no lock file to back up");
        std::fs::write(&path, "version = 4\n").unwrap();
        assert!(backup.restore());
        assert!(!path.exists());

        // A file that is still what it was is not written again.
        std::fs::write(&path, "version = 4\n").unwrap();
        let backup = LockBackup::take(path.clone()).unwrap();
        assert!(!backup.restore());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[gpui_kit::test]
    fn an_unfinished_upgrade_puts_the_lock_file_back_with_the_manifests(cx: &mut TestAppContext) {
        let root = std::env::temp_dir().join(format!("rsup-rollback-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let manifest = root.join("Cargo.toml");
        let lock = root.join("Cargo.lock");
        let before_manifest =
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0\"\n";
        let after_manifest = before_manifest.replace("\"1.0\"", "\"1.0.229\"");
        let before_lock = "version = 4\n";
        std::fs::write(&manifest, &after_manifest).unwrap();
        std::fs::write(&lock, before_lock).unwrap();

        let (state, _) = watched(cx);
        state.update(cx, |state, cx| {
            state.lock_before = LockBackup::take(lock.clone());
            state.written = vec![project::manifest::Applied {
                manifest: manifest.clone(),
                before: before_manifest.to_string(),
                after: after_manifest.clone(),
            }];
            // What a cargo command that ran before the failure or the cancellation left behind.
            std::fs::write(&lock, "version = 4\n# cargo moved this\n").unwrap();
            let job = Job {
                subject: String::new(),
                done: String::new(),
                output: Vec::new(),
                step: Step {
                    heading: String::new(),
                    target: None,
                    invocation: Invocation::new("true", &[]),
                },
                steps: VecDeque::new(),
                finished: 0,
                failed: Vec::new(),
                progress: Progress::default(),
                parsed: 0,
                command: None,
                success_codes: SUCCESS,
                cancelled: true,
                after: After::Upgrade,
                started: Instant::now(),
                step_started: Instant::now(),
            };
            state.finish(job, cx);
        });

        assert_eq!(std::fs::read_to_string(&manifest).unwrap(), before_manifest);
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), before_lock);
        state.read_with(cx, |state, _| {
            assert!(state.lock_before.is_none());
            assert!(!state.written.iter().any(|one| one.manifest == manifest));
            assert!(state.log.iter().any(|line| {
                matches!(line, LogLine::Heading(heading) if heading == &tr!("state.upgrade.lock_reverted"))
            }));
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_configuration_that_could_not_be_written_is_not_taken_as_saved(cx: &mut TestAppContext) {
        let home = fake_installation();
        // A directory where the file belongs: the write fails whatever the user may do.
        let path = home.join("cargo").join("config.toml");
        std::fs::create_dir_all(&path).unwrap();
        let state = cx.new(|_| {
            let mut state = RustState::with_log(Vec::new());
            state.snapshot = Some(snapshot_of(&home, &[]));
            state
        });

        let saved = state.update(cx, |state, cx| {
            state.save_config("[net]\nretry = 2\n".into(), cx)
        });
        assert!(saved.is_err());
        // The configuration the page shows is still what it was before the attempt.
        state.read_with(cx, |state, _| {
            assert!(matches!(&state.snapshot.as_ref().unwrap().config, Ok(None)));
        });

        // Once the file can be written, the same text saves and is read back at once.
        std::fs::remove_dir_all(&path).unwrap();
        let saved = state.update(cx, |state, cx| {
            state.save_config("[net]\nretry = 2\n".into(), cx)
        });
        assert_eq!(saved, Ok(()));
        state.read_with(cx, |state, _| {
            let config = state
                .snapshot
                .as_ref()
                .unwrap()
                .config
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap();
            assert!(config.content.contains("retry = 2"));
        });
        std::fs::remove_dir_all(home).unwrap();
    }
}
