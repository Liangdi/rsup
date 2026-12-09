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
use crate::core::{config_toml, crate_updates, process::Invocation};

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
        let (how, took) = match self {
            Self::Done(took) => ("完成", took),
            Self::Failed(took) => ("失败", took),
            Self::Cancelled(took) => ("已取消", took),
        };
        format!("{how}，用时 {}", format_elapsed(took))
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
}

/// One command of a job, and what to say about it.
struct Step {
    /// What the terminal says before the command's output: `更新 ripgrep 14.1.0 → 14.1.1`.
    heading: String,
    /// The toolchain or crate the command is working on, for its row to say so.
    target: Option<String>,
    invocation: Invocation,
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
    /// How many commands have worked so far.
    finished: usize,
    command: Option<Arc<core::process::Running>>,
    /// The exit codes that mean a command worked.
    success_codes: &'static [i32],
    cancelled: bool,
    after: After,
    started: Instant,
    step_started: Instant,
}

impl Job {
    /// What is being done, for the status bar: `正在更新工具链 stable`, or `正在更新全局包（2/3）`
    /// once there is more than one command.
    pub fn title(&self) -> String {
        if self.finished == 0 && self.steps.is_empty() {
            format!("正在{}", self.step.heading)
        } else {
            format!(
                "正在{}（{}/{}）",
                self.subject,
                self.finished + 1,
                self.step_count()
            )
        }
    }

    fn step_count(&self) -> usize {
        self.finished + 1 + self.steps.len()
    }

    /// What the command running now has written so far, oldest line first.
    pub fn output(&self) -> &[String] {
        &self.output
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
}

pub struct RustState {
    /// `None` until the first snapshot has been read.
    pub snapshot: Option<Snapshot>,
    pub refreshing: bool,
    pub disk: DiskUsage,
    /// Components and targets by toolchain name, read on demand.
    pub details: HashMap<String, Loadable<ToolchainDetails>>,
    /// What the list of installed crates is filtered by.
    pub query: String,
    /// The commands changing the installation right now.
    job: Option<Job>,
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
}

impl EventEmitter<Event> for RustState {}

impl RustState {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            snapshot: None,
            refreshing: false,
            disk: DiskUsage::default(),
            details: HashMap::new(),
            query: String::new(),
            job: None,
            updates: Vec::new(),
            crate_updates: None,
            log: Vec::new(),
            project: None,
            recent: Recent::read(std::env::home_dir().as_deref()),
            // A project is found from where rsup was started, but read once the installation is.
            opening: project::at_start(),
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
            disk: DiskUsage::default(),
            details: HashMap::new(),
            query: String::new(),
            job: None,
            updates: Vec::new(),
            crate_updates: None,
            log,
            project: None,
            // The list of recent projects is kept nowhere here, so a test writes none.
            recent: Recent::unkept(),
            opening: None,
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
        let updates = match self.crate_updates.as_ref() {
            Some(Loadable::Loaded(found)) => &found.updates[..],
            _ => &[],
        };
        let installed = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.crates.as_deref().ok())
            .unwrap_or(&[]);
        updates.iter().filter_map(move |update| {
            let krate = installed.iter().find(|krate| krate.name == update.name)?;
            (krate.version == update.installed).then_some((krate, update))
        })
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
            .find(|(installed, _)| installed.name == krate.name)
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
        self.refreshing = true;
        self.details.clear();
        cx.notify();

        load(cx, Snapshot::load, |this, snapshot: Snapshot, cx| {
            this.snapshot = Some(snapshot);
            this.refreshing = false;
            this.measure_disk_usage(cx);
            if let Some(root) = this.opening.take() {
                this.open_project(root, cx);
            }
        });
    }

    /// Makes an installed toolchain the default one.
    pub fn set_default_toolchain(&mut self, toolchain: &str, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        let about = format!("把 {toolchain} 设为默认工具链");
        self.run(
            Task::one(
                about,
                format!("{toolchain} 已设为默认工具链"),
                After::Reload,
                snapshot.rustup().set_default(toolchain),
            ),
            SUCCESS,
            cx,
        );
    }

    /// Installs the toolchain called `name`, or says why that is not a name to install.
    pub fn install_toolchain(&mut self, name: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let snapshot = self.snapshot.as_ref().ok_or("还没有读到环境信息")?;
        let invocation = snapshot.rustup().install(name)?;
        let name = name.trim();
        self.run(
            Task::one(
                format!("安装工具链 {name}"),
                format!("工具链 {name} 安装完成"),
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
                format!("更新工具链 {toolchain}"),
                format!("工具链 {toolchain} 已更新"),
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
                "更新全部工具链".into(),
                "工具链已全部更新".into(),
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
                "检查工具链更新".into(),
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
        cx.notify();

        load(
            cx,
            move || crate_updates::check(&crates, config.as_ref(), credentials.as_ref()),
            |this, found, cx| {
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
    /// `only` names the ones to bring up to date; every one of them when it is `None`. The job
    /// stops at the first crate that is not updated, leaving the rest as they are.
    pub fn update_crates(&mut self, only: Option<&[String]>, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        let Some(cargo) = snapshot.cargo() else {
            cx.emit(Event::Notice {
                message: snapshot.no_cargo("无法更新全局包"),
                error: true,
            });
            return;
        };
        let cargo_home = &snapshot.paths.cargo_home.path;
        let host = snapshot.host_triple.as_deref();
        let config = Self::config_table(snapshot);

        let outdated: Vec<_> = self
            .outdated_crates()
            .filter(|(krate, _)| only.is_none_or(|only| only.contains(&krate.name)))
            .collect();
        let mut steps = Vec::with_capacity(outdated.len());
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
                        message: format!("无法更新 {}：{reason}", krate.name),
                        error: true,
                    });
                    return;
                }
            };
            steps.push(Step {
                heading: format!("更新 {} {} → {}", krate.name, krate.version, update.latest),
                target: Some(krate.name.clone()),
                invocation,
            });
        }
        // One crate makes a job of one command, which the status bar names as such.
        let (subject, done) = match outdated.as_slice() {
            [] => return,
            [(krate, update)] => (
                steps[0].heading.clone(),
                format!("{} 已更新到 {}", krate.name, update.latest),
            ),
            many => (
                "更新全局包".to_string(),
                format!("{} 个全局包已更新", many.len()),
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
                message: snapshot.no_cargo("无法卸载全局包"),
                error: true,
            });
            return;
        };
        self.run(
            Task::one(
                format!("卸载 {name}"),
                format!("{name} 已卸载"),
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
        cx.notify();
        let Some(snapshot) = self.snapshot.clone() else {
            // It takes the installation's toolchain to read a project: once there is one.
            self.opening = Some(open.root.clone());
            return;
        };
        let root = open.root.clone();
        load(
            cx,
            move || project::describe(&root, &snapshot),
            move |this, info, cx| {
                let Some(open) = this.project.as_mut() else {
                    return;
                };
                open.info = Loadable::Loaded(info);
                if check_again {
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
        cx.notify();
        load(
            cx,
            move || {
                let cargo = cargo.ok_or_else(|| {
                    "没有找到 cargo：已安装的工具链都不带 cargo，无法读取依赖树".to_string()
                })?;
                project.tree(&cargo, with_dev)
            },
            |this, tree, _| {
                if let Some(open) = this.project.as_mut() {
                    open.tree = Some(match tree {
                        Ok(tree) => Loadable::Loaded(tree),
                        Err(message) => Loadable::Failed(message),
                    });
                }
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
        cx.notify();
        load(
            cx,
            move || {
                let config = project::configuration(&project.root, global.as_ref());
                updates::check(&project, config.as_ref(), credentials.as_ref())
            },
            |this, found, _| {
                if let Some(open) = this.project.as_mut() {
                    open.updates = Some(match found {
                        Ok(found) => Loadable::Loaded(found),
                        Err(message) => Loadable::Failed(message),
                    });
                }
            },
        );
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
        dependencies.iter().filter_map(move |dependency| {
            let update = found.iter().find(|update| update.is_about(dependency))?;
            let locked = dependency.locked.as_deref()?;
            update.update_for(locked).map(|_| (dependency, update))
        })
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
    /// `None`. The job stops at the first that is not updated, leaving the rest as they are.
    pub fn update_dependencies(&mut self, only: Option<&[String]>, cx: &mut Context<Self>) {
        let outdated: Vec<(&Dependency, &DependencyUpdate)> = self
            .outdated_dependencies()
            .filter(|(dependency, _)| only.is_none_or(|only| only.contains(&dependency.name)))
            .collect();
        if outdated.is_empty() {
            return;
        }
        let Some((cargo, project)) = self.ready_project() else {
            return;
        };
        let Some(cargo) = cargo else {
            cx.emit(Event::Notice {
                message: "没有找到 cargo：已安装的工具链都不带 cargo，无法更新依赖".into(),
                error: true,
            });
            return;
        };
        let mut steps = Vec::with_capacity(outdated.len());
        for (dependency, update) in &outdated {
            let locked = dependency.locked.as_deref().unwrap_or_default();
            let next = update.update_for(locked).unwrap_or_default();
            steps.push(Step {
                heading: format!("更新 {} {locked} → {next}", dependency.name),
                target: Some(dependency.name.clone()),
                invocation: updates::update(&cargo, &project, dependency),
            });
        }
        let (subject, done) = match steps.as_slice() {
            [] => return,
            [only] => (
                only.heading.clone(),
                format!("{} 已更新", only.target.clone().unwrap_or_default()),
            ),
            many => (
                "更新依赖".to_string(),
                format!("{} 个依赖已更新", many.len()),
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

    /// Brings every package of the open project's lock file up to date, as far as the manifests
    /// admit.
    pub fn update_every_dependency(&mut self, cx: &mut Context<Self>) {
        let Some((cargo, project)) = self.ready_project() else {
            return;
        };
        let Some(cargo) = cargo else {
            cx.emit(Event::Notice {
                message: "没有找到 cargo：已安装的工具链都不带 cargo，无法更新依赖".into(),
                error: true,
            });
            return;
        };
        self.run(
            Task::one(
                "更新全部依赖".into(),
                "Cargo.lock 里的依赖已全部更新".into(),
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
                    format!("镜像源已切换为{label}"),
                    format!("无法切换为{label}"),
                    cx,
                )
            },
        );
    }

    /// Writes the configuration file over `content`; `Err` says why that text cannot be saved.
    pub fn save_config(&mut self, content: String, cx: &mut Context<Self>) -> Result<(), String> {
        config_toml::validate(&content)?;
        let Some(cargo_home) = self.cargo_home() else {
            return Ok(());
        };
        load(
            cx,
            move || config_toml::save(&cargo_home, &content).map_err(|error| error.to_string()),
            |this, written, cx| {
                this.config_written(written, "配置已保存".into(), "无法保存配置".into(), cx)
            },
        );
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
                    .map_err(|error| format!("无法创建配置文件：{error}"))
            },
            |this, created: Result<core::CargoConfig, String>, cx| match created {
                Ok(config) => {
                    if let Some(snapshot) = this.snapshot.as_mut() {
                        snapshot.config = Ok(Some(config));
                    }
                    cx.emit(Event::Notice {
                        message: "已创建 config.toml".into(),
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
        let failed = format!("无法保存 {label} 的 token");
        load(
            cx,
            move || {
                registry::save_token(&cargo_home, registry.as_deref(), &token)
                    .map_err(|error| error.to_string())
            },
            move |this, files, cx| {
                this.registries_changed(
                    files,
                    move |files| format!("已保存 {label} 的 token{}", legacy_note(files)),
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
        let failed = format!("无法移除 {label} 的 token");
        load(
            cx,
            move || {
                registry::remove_token(&cargo_home, registry.as_deref())
                    .map_err(|error| error.to_string())
            },
            move |this, files, cx| {
                this.registries_changed(
                    files,
                    move |files| format!("已移除 {label} 的 token{}", legacy_note(files)),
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
            return Err(format!("registry {name} 已经在列表里了"));
        }
        let Some(cargo_home) = self.cargo_home() else {
            return Ok(());
        };
        let index = index.trim().to_string();
        let token = (!token.is_empty()).then(|| token.to_string());
        let failed = format!("无法添加 registry {name}");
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
                            "，token 已保存"
                        } else {
                            ""
                        };
                        format!("已添加 registry {added}{backup}{saved}")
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
        let failed = format!("无法移除 registry {name}");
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
                        format!("已移除 registry {removed}{backup}")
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

    /// Starts the job and follows its commands until the last of them ends or one fails.
    ///
    /// One job changes the installation at a time: rustup would make the others wait anyway.
    fn run(&mut self, task: Task, success_codes: &'static [i32], cx: &mut Context<Self>) {
        if self.job.is_some() {
            return;
        }
        let Task {
            subject,
            done,
            after,
            steps,
        } = task;
        let mut steps: VecDeque<Step> = steps.into();
        let Some(step) = steps.pop_front() else {
            return;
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
    }

    /// Records how the job's command ended. Returns whether the job goes on with its next command.
    fn step_ended(
        &mut self,
        ended: io::Result<(ExitStatus, Vec<String>)>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(mut job) = self.job.take() else {
            return false;
        };
        let took = job.step_started.elapsed();
        let (result, output) = match ended {
            Ok((status, output)) => (Ok(status), output),
            // A command that could not be followed wrote no more than was read of it.
            Err(error) => (Err(error), std::mem::take(&mut job.output)),
        };
        let succeeded = result
            .as_ref()
            .is_ok_and(|status| job.success_codes.contains(&status.code().unwrap_or(-1)));
        // A command the user cancelled may have changed part of the installation, but it did not
        // work, so the ones after it are not started.
        if succeeded
            && !job.cancelled
            && let Some(step) = job.steps.pop_front()
        {
            self.record(output, End::Done(took));
            job.finished += 1;
            job.step = step;
            job.step_started = Instant::now();
            job.output.clear();
            job.command = None;
            self.log.push(LogLine::Heading(job.step.heading.clone()));
            self.job = Some(job);
            cx.notify();
            return true;
        }
        let end = if job.cancelled {
            End::Cancelled(took)
        } else if succeeded {
            End::Done(took)
        } else {
            End::Failed(took)
        };
        self.record(output.clone(), end);
        self.finish(job, result, output, cx);
        false
    }

    /// Puts a finished command into the terminal: what it wrote, and how it ended. What it was
    /// about went in as it started.
    fn record(&mut self, output: Vec<String>, end: End) {
        self.log.extend(output.into_iter().map(LogLine::Output));
        self.log.push(LogLine::Ended(end));
    }

    /// Closes the job: reads the installation again if it changed anything, and tells the window
    /// how the job ended.
    fn finish(
        &mut self,
        job: Job,
        result: io::Result<ExitStatus>,
        output: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        // The job is over for everything that showed it, whatever is made of how it ended.
        cx.notify();
        let succeeded = result
            .as_ref()
            .is_ok_and(|status| job.success_codes.contains(&status.code().unwrap_or(-1)));
        let mut done = job.done.clone();
        match job.after {
            After::Updates if succeeded => {
                self.updates = core::toolchain::parse_check(&output.join("\n"));
                done = summarise_updates(&self.updates);
            }
            // A command that was cancelled may already have changed part of the installation.
            After::Reload if succeeded || job.cancelled => self.refresh(cx),
            // … or, for a project, part of its lock file.
            After::ReloadProject if succeeded || job.cancelled => self.refresh_project(cx),
            After::ReloadToolchains if succeeded || job.cancelled => {
                self.updates.clear();
                self.refresh(cx);
            }
            _ => {}
        }

        let outcome = if job.cancelled {
            let undone = job.steps.len() + usize::from(!succeeded);
            let subject = if job.finished == 0 && undone <= 1 {
                job.subject.clone()
            } else {
                format!(
                    "{}（已完成 {} 个，未完成 {undone} 个）",
                    job.subject, job.finished
                )
            };
            Outcome::Cancelled(subject)
        } else if succeeded {
            Outcome::Done(done)
        } else {
            let reason = result
                .err()
                .map(|error| error.to_string())
                .or_else(|| core::process::explain(output.iter().map(String::as_str)))
                .unwrap_or_else(|| "命令没有成功结束".to_string());
            let message = if job.finished == 0 && job.steps.is_empty() {
                reason
            } else {
                format!(
                    "{reason}（{} 这一步没有完成，之后还有 {} 步）",
                    job.step.heading,
                    job.steps.len()
                )
            };
            Outcome::Failed { message, output }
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
) -> io::Result<(ExitStatus, Vec<String>)> {
    let started = cx
        .background_executor()
        .spawn(async move { core::process::start(&invocation) })
        .await;
    let command = match started {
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
                _ = this.update(cx, |this, cx| {
                    if let Some(job) = this.job.as_mut() {
                        job.output = output;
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

/// What to say about a check, in one line.
fn summarise_updates(updates: &[Update]) -> String {
    let outdated: Vec<&Update> = updates
        .iter()
        .filter(|update| update.version.is_some())
        .collect();
    match outdated.as_slice() {
        [] => "所有工具链都已是最新".to_string(),
        [one] => format!("{} 有可用更新", one.toolchain),
        many => format!("有 {} 个工具链可以更新", many.len()),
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
        format!(
            "，原文件备份为 {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        )
    })
}

/// What else went with a token: the old one in the configuration, `，并移除了 config.toml 里的旧
/// token`.
fn legacy_note(files: &registry::Files) -> String {
    files.config.as_ref().map_or_else(String::new, |written| {
        format!(
            "，并移除了 config.toml 里的旧 token{}",
            backup_note(written)
        )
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
    fn a_command_that_fails_ends_the_job_and_the_commands_after_it_are_not_run(
        cx: &mut TestAppContext,
    ) {
        let (state, events) = watched(cx);
        state.update(cx, |state, cx| {
            state.run(
                task(vec![
                    step("更新 a 1.0.0 → 1.1.0", "echo one"),
                    step(
                        "更新 b 2.0.0 → 2.1.0",
                        "echo started; echo 'error: could not compile `b`'; exit 101",
                    ),
                    step("更新 c 3.0.0 → 3.1.0", "echo three"),
                ]),
                SUCCESS,
                cx,
            )
        });

        let_job_end(cx, &state);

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
            ]
        );
        assert_eq!(
            events_of(&events, cx),
            [Event::JobEnded(Outcome::Failed {
                message: "error: could not compile `b`（更新 b 2.0.0 → 2.1.0 这一步没有完成，之后还有 1 步）"
                    .into(),
                output: vec!["started".into(), "error: could not compile `b`".into()],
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
                "正在更新全局包（1/2）".into(),
                Some("ripgrep".into()),
                vec![("更新 just 1.5.11 → 1.59.0".into(), Some("just".into()))],
            )
        );

        // Every crate with a newer version when none is named.
        let state = asked(cx, None);
        assert_eq!(
            state.read_with(cx, |state, _| plan(state)),
            (
                "正在更新全局包（1/3）".into(),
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
                "正在更新依赖（1/2）".into(),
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
                "正在更新依赖（1/2）".into(),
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
}
