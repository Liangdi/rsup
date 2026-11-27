//! The shared state every page reads: the installation as last seen, and the work in flight.

use std::{collections::HashMap, io, path::PathBuf, sync::Arc, time::Duration};

use gpui_kit::{Context, EventEmitter};

use crate::core::{
    self, Choice, Snapshot, ToolchainDetails, Update, config_toml, toolchain::CHECK_SUCCESS_CODES,
};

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

/// What the rest of the window reacts to.
#[derive(Debug)]
pub enum Event {
    /// A command that changes the installation has ended.
    JobEnded(Outcome),
    /// Something succeeded or failed, in a message worth showing.
    Notice { message: String, error: bool },
}

/// What is done once a command has worked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    /// Reads the installation again.
    Reload,
    /// Reads the installation again, and forgets which toolchains had updates: they just changed.
    ReloadToolchains,
    /// Reads the toolchain updates the command reports.
    Updates,
}

/// A command that changes the installation while the status bar shows what it writes.
pub struct Job {
    /// What is being done, with "正在" in front, for the status bar: "正在安装工具链 nightly".
    pub title: String,
    /// The same without "正在", for when the user ends the job: "安装工具链 nightly".
    subject: String,
    /// What to say once it worked.
    done: String,
    /// What the command has written so far, oldest line first.
    pub output: Vec<String>,
    command: Option<Arc<core::process::Running>>,
    /// The exit codes that mean the command worked.
    success_codes: &'static [i32],
    cancelled: bool,
    after: After,
}

/// What a job is before its command starts.
struct Task {
    /// What is being done, without "正在": the status bar adds it, a cancellation reports it.
    subject: String,
    done: String,
    after: After,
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
    /// The command changing the installation right now.
    job: Option<Job>,
    /// What the last `rustup check` said about each toolchain.
    pub updates: Vec<Update>,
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
        };
        this.refresh(cx);
        this
    }

    /// The command changing the installation right now.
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

    /// Reads the whole installation again in the background.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refreshing = true;
        self.details.clear();
        cx.notify();

        load(cx, Snapshot::load, |this, snapshot: Snapshot, cx| {
            this.snapshot = Some(snapshot);
            this.refreshing = false;
            this.measure_disk_usage(cx);
        });
    }

    /// Makes an installed toolchain the default one.
    pub fn set_default_toolchain(&mut self, toolchain: &str, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        self.run(
            Task {
                subject: format!("把 {toolchain} 设为默认工具链"),
                done: format!("{toolchain} 已设为默认工具链"),
                after: After::Reload,
            },
            snapshot.rustup().set_default(toolchain),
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
            Task {
                subject: format!("安装工具链 {name}"),
                done: format!("工具链 {name} 安装完成"),
                after: After::ReloadToolchains,
            },
            invocation,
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
            Task {
                subject: format!("更新工具链 {toolchain}"),
                done: format!("工具链 {toolchain} 已更新"),
                after: After::ReloadToolchains,
            },
            snapshot.rustup().update(toolchain),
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
            Task {
                subject: "更新全部工具链".into(),
                done: "工具链已全部更新".into(),
                after: After::ReloadToolchains,
            },
            snapshot.rustup().update_all(),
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
            Task {
                subject: "检查工具链更新".into(),
                // Replaced by what the check reports.
                done: String::new(),
                after: After::Updates,
            },
            // `rustup check` exits with 100 once it finds an update.
            snapshot.rustup().check(),
            CHECK_SUCCESS_CODES,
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
                message: "没有找到 cargo：已安装的工具链都不带 cargo，无法卸载全局包".into(),
                error: true,
            });
            return;
        };
        self.run(
            Task {
                subject: format!("卸载 {name}"),
                done: format!("{name} 已卸载"),
                after: After::Reload,
            },
            core::crates_meta::uninstall(&cargo, cargo_home, name),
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
                if let Some(snapshot) = self.snapshot.as_mut() {
                    snapshot.config = Ok(Some(written.config));
                }
                let backup = written.backup.as_ref().map_or_else(String::new, |path| {
                    format!(
                        "，原文件备份为 {}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    )
                });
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

    /// Starts `invocation` and follows its output until it ends.
    ///
    /// One command changes the installation at a time: rustup would make the others wait anyway.
    fn run(
        &mut self,
        task: Task,
        invocation: core::process::Invocation,
        success_codes: &'static [i32],
        cx: &mut Context<Self>,
    ) {
        if self.job.is_some() {
            return;
        }
        self.job = Some(Job {
            title: format!("正在{}", task.subject),
            subject: task.subject,
            done: task.done,
            output: Vec::new(),
            command: None,
            success_codes,
            cancelled: false,
            after: task.after,
        });
        cx.notify();

        cx.spawn(async move |this, cx| {
            let started = cx
                .background_executor()
                .spawn(async move { core::process::start(&invocation) })
                .await;
            let command = match started {
                Ok(command) => Arc::new(command),
                Err(error) => {
                    _ = this.update(cx, |this, cx| this.end_job(Err(error), cx));
                    return;
                }
            };
            _ = this.update(cx, |this, _| {
                if let Some(job) = this.job.as_mut() {
                    job.command = Some(command.clone());
                }
            });

            let ended = loop {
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
                    Ok((Some(status), output)) => break Ok((status, output)),
                    Err(error) => break Err(error),
                }
            };
            _ = this.update(cx, |this, cx| this.end_job(ended, cx));
        })
        .detach();
    }

    /// Records how the command ended, reads the installation again if it changed anything, and
    /// tells the window.
    fn end_job(
        &mut self,
        ended: io::Result<(std::process::ExitStatus, Vec<String>)>,
        cx: &mut Context<Self>,
    ) {
        let Some(job) = self.job.take() else {
            return;
        };
        let (result, output) = match ended {
            Ok((status, output)) => (Ok(status), output),
            Err(error) => (Err(error), job.output),
        };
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
            After::ReloadToolchains if succeeded || job.cancelled => {
                self.updates.clear();
                self.refresh(cx);
            }
            _ => {}
        }

        let outcome = if job.cancelled {
            Outcome::Cancelled(job.subject.clone())
        } else if succeeded {
            Outcome::Done(done)
        } else {
            Outcome::Failed {
                message: result
                    .err()
                    .map(|error| error.to_string())
                    .or_else(|| core::process::explain(output.iter().map(String::as_str)))
                    .unwrap_or_else(|| "命令没有成功结束".to_string()),
                output,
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
