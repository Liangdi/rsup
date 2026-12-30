//! The command line: checking and updating global packages and the current project's dependencies
//! without opening the window.
//!
//! Everything that talks to registries or runs cargo lives in `core`; this module only chooses
//! what to ask about, prints the answer, and reports the outcome through the exit code.

use std::{
    borrow::Cow,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
};

use crate::{
    core::{
        self, CrateUpdate, CrateUpdates, Snapshot, crate_updates,
        process::{self, Invocation},
        project::{self, Cargo, Dependency, DependencyUpdate, Project, updates},
    },
    tr,
};

/// What `rsup` was asked to do on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Check(Scope),
    Update(Scope),
    Help,
    Version,
}

/// Which parts of the installation a command covers. Both are on by default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scope {
    pub global: bool,
    pub project: bool,
    /// The directory to look for a Cargo project in, when one was given.
    pub directory: Option<PathBuf>,
    /// Answer yes to the prompt after `check` without asking.
    pub yes: bool,
}

/// Parses the arguments after the program name.
///
/// `Ok(None)` means no command was given, so the caller opens the window as before; `rsup <目录>`
/// still opens the window with that project.
pub fn parse(args: &[String]) -> Result<Option<Command>, String> {
    let Some(first) = args.first() else {
        return Ok(None);
    };
    match first.as_str() {
        "check" | "update" => {
            let mut scope = Scope::default();
            let mut default_scope = true;
            for arg in &args[1..] {
                match arg.as_str() {
                    "--global" | "-g" => {
                        default_scope = false;
                        scope.global = true;
                    }
                    "--project" | "-p" => {
                        default_scope = false;
                        scope.project = true;
                    }
                    "--yes" | "-y" => scope.yes = true,
                    "--help" | "-h" => return Ok(Some(Command::Help)),
                    "--version" | "-V" => return Ok(Some(Command::Version)),
                    _ if arg.starts_with('-') => {
                        return Err(tr!("cli.unknown_option", option = arg));
                    }
                    _ if scope.directory.is_none() => scope.directory = Some(PathBuf::from(arg)),
                    _ => return Err(tr!("cli.too_many_arguments")),
                }
            }
            if default_scope {
                scope.global = true;
                scope.project = true;
            }
            Ok(Some(if first == "check" {
                Command::Check(scope)
            } else {
                Command::Update(scope)
            }))
        }
        "help" | "--help" | "-h" => Ok(Some(Command::Help)),
        "--version" | "-V" => Ok(Some(Command::Version)),
        _ => Err(tr!("cli.unknown_command", command = first)),
    }
}

/// The help shown for `rsup help`, `rsup --help`, and a usage error.
pub fn usage() -> String {
    let mut lines = vec![
        tr!("cli.title", version = env!("CARGO_PKG_VERSION")),
        tr!("cli.usage"),
        String::new(),
        tr!("cli.commands"),
    ];
    for (command, key) in [
        ("check", "cli.check.desc"),
        ("update", "cli.update.desc"),
        ("help", "cli.help.desc"),
    ] {
        lines.push(format!("  {command:<8}{}", tr!(key)));
    }
    lines.push(String::new());
    lines.push(tr!("cli.options"));
    for (option, key) in [
        ("-g, --global", "cli.option.global"),
        ("-p, --project", "cli.option.project"),
        ("-y, --yes", "cli.option.yes"),
        ("-h, --help", "cli.option.help"),
        ("-V, --version", "cli.option.version"),
    ] {
        lines.push(format!("  {option:<15}{}", tr!(key)));
    }
    lines.push(String::new());
    lines.push(tr!("cli.gui.hint"));
    lines.join("\n")
}

/// Runs a parsed command and returns the process's exit code.
pub fn run(command: Command) -> ExitCode {
    match command {
        Command::Help => {
            println!("{}", usage());
            ExitCode::SUCCESS
        }
        Command::Version => {
            println!("rsup {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Command::Check(scope) => {
            let ctx = Context::load(&scope);
            let outcome = check(&scope, &ctx);
            if outcome.has_updates && confirm_update(scope.yes) {
                update_with(&scope, &ctx, Some(&outcome))
            } else {
                exit(outcome.failed)
            }
        }
        Command::Update(scope) => {
            let ctx = Context::load(&scope);
            update_with(&scope, &ctx, None)
        }
    }
}

/// What checking found, kept so that an interactive update can act on the same answer.
struct CheckOutcome {
    global: Option<CrateUpdates>,
    project: Option<updates::DependencyUpdates>,
    failed: bool,
    has_updates: bool,
}

/// Asks whether to apply the updates that were just reported, when a person is at the terminal.
/// `-y` answers yes; a redirected stdin answers no so that scripts do not hang.
fn confirm_update(yes: bool) -> bool {
    if yes {
        return true;
    }
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return false;
    }
    print!("{}", tr!("cli.prompt.update"));
    let _ = io::stdout().flush();
    let mut answer = String::new();
    if stdin.read_line(&mut answer).is_err() {
        return false;
    }
    matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes" | "是"
    )
}

/// The state a command works on, read once so that both the global and the project side see the
/// same installation.
struct Context {
    snapshot: Snapshot,
    config: Option<toml::Table>,
    credentials: Option<toml::Table>,
    project: ProjectLoad,
}

enum ProjectLoad {
    None,
    Failed(String),
    Loaded(Box<ProjectContext>),
}

struct ProjectContext {
    root: PathBuf,
    cargo: Option<Cargo>,
    project: Project,
}

impl Context {
    fn load(scope: &Scope) -> Self {
        let snapshot = Snapshot::load();
        let config = snapshot
            .config
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .and_then(core::CargoConfig::table);
        let credentials = snapshot
            .credentials
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .and_then(core::Credentials::table);
        let project = if scope.project {
            let start = scope
                .directory
                .clone()
                .or_else(|| std::env::current_dir().ok());
            match start.as_deref().and_then(project::find) {
                None => match &scope.directory {
                    Some(directory) => ProjectLoad::Failed(tr!(
                        "project.not_a_project",
                        path = directory.display()
                    )),
                    None if !scope.global => ProjectLoad::Failed(tr!("cli.project.none")),
                    None => ProjectLoad::None,
                },
                Some(root) => {
                    let info = project::describe(&root, &snapshot);
                    match info.project {
                        Ok(project) => ProjectLoad::Loaded(Box::new(ProjectContext {
                            root,
                            cargo: info.toolchain.cargo,
                            project,
                        })),
                        Err(reason) => ProjectLoad::Failed(reason),
                    }
                }
            }
        } else {
            ProjectLoad::None
        };
        Self {
            snapshot,
            config,
            credentials,
            project,
        }
    }

    fn global_config(&self) -> Option<&toml::Table> {
        self.config.as_ref()
    }

    fn credentials(&self) -> Option<&toml::Table> {
        self.credentials.as_ref()
    }
}

/// Runs the check on both halves, keeping what was found so an interactive update can use it.
fn check(scope: &Scope, ctx: &Context) -> CheckOutcome {
    let mut outcome = CheckOutcome {
        global: None,
        project: None,
        failed: false,
        has_updates: false,
    };
    if scope.global {
        outcome.failed |= check_global(ctx, &mut outcome);
    }
    if scope.project {
        outcome.failed |= check_project(ctx, &mut outcome);
    }
    outcome
}

fn check_global(ctx: &Context, outcome: &mut CheckOutcome) -> bool {
    println!("{}", tr!("cli.global.title"));
    let crates = match &ctx.snapshot.crates {
        Ok(crates) => crates,
        Err(reason) => {
            eprintln!("{}", tr!("cli.read_failed", reason = reason));
            return true;
        }
    };
    if crates.is_empty() {
        println!("{}", tr!("cli.global.empty"));
        return false;
    }
    match crate_updates::check(crates, ctx.global_config(), ctx.credentials()) {
        Err(reason) => {
            eprintln!("{}", tr!("cli.check.failed", reason = reason));
            true
        }
        Ok(found) => {
            let failed = report_global(&found);
            outcome.has_updates |= outdated_crates(crates, &found).next().is_some();
            outcome.global = Some(found);
            failed
        }
    }
}

fn report_global(found: &CrateUpdates) -> bool {
    for update in &found.updates {
        println!(
            "{}",
            tr!(
                "cli.update.line",
                name = update.name,
                from = update.installed,
                to = update.latest
            )
        );
    }
    if found.updates.is_empty() {
        println!("{}", tr!("cli.current"));
    }
    println!(
        "{}",
        tr!(
            "cli.global.summary",
            checked = found.checked,
            outdated = found.updates.len(),
            skipped = found.skipped
        )
    );
    for (name, reason) in &found.failed {
        println!("{}", tr!("cli.failed.line", name = name, reason = reason));
    }
    !found.failed.is_empty()
}

fn check_project(ctx: &Context, outcome: &mut CheckOutcome) -> bool {
    let loaded = match &ctx.project {
        ProjectLoad::Loaded(loaded) => loaded,
        ProjectLoad::None => {
            println!("{}", tr!("cli.project.none"));
            return false;
        }
        ProjectLoad::Failed(reason) => {
            eprintln!("{}", reason);
            return true;
        }
    };
    println!(
        "{}",
        tr!("cli.project.title", path = loaded.root.display())
    );
    let config = project::configuration(&loaded.root, ctx.global_config());
    match updates::check(&loaded.project, config.as_ref(), ctx.credentials()) {
        Err(reason) => {
            eprintln!("{}", tr!("cli.check.failed", reason = reason));
            true
        }
        Ok(found) => {
            let failed = report_project(&loaded.project, &found);
            outcome.has_updates |= outdated_dependencies(&loaded.project, &found)
                .next()
                .is_some();
            outcome.project = Some(found);
            failed
        }
    }
}

fn report_project(project: &Project, found: &updates::DependencyUpdates) -> bool {
    let mut outdated = 0;
    let mut beyond = 0;
    for dependency in &project.dependencies {
        let Some(update) = found.found.iter().find(|update| update.is_about(dependency)) else {
            continue;
        };
        let Some(locked) = dependency.locked.as_deref() else {
            continue;
        };
        if let Some(compatible) = update.update_for(locked) {
            outdated += 1;
            println!(
                "{}",
                tr!(
                    "cli.update.line",
                    name = dependency.name,
                    from = locked,
                    to = compatible
                )
            );
        } else if let Some(latest) = &update.latest {
            beyond += 1;
            println!(
                "{}",
                tr!(
                    "cli.beyond.line",
                    name = dependency.name,
                    from = locked,
                    to = latest
                )
            );
        }
    }
    if outdated == 0 && beyond == 0 {
        println!("{}", tr!("cli.current"));
    }
    println!(
        "{}",
        tr!(
            "cli.project.summary",
            checked = found.checked,
            outdated = outdated,
            beyond = beyond,
            skipped = found.skipped
        )
    );
    for (name, reason) in &found.failed {
        println!("{}", tr!("cli.failed.line", name = name, reason = reason));
    }
    !found.failed.is_empty()
}

/// Applies the updates, reusing the answers from `check` when the user just confirmed them.
fn update_with(scope: &Scope, ctx: &Context, checked: Option<&CheckOutcome>) -> ExitCode {
    let mut failures = Vec::new();
    if scope.global {
        update_global(ctx, checked.and_then(|outcome| outcome.global.as_ref()), &mut failures);
    }
    if scope.project {
        update_project(ctx, checked.and_then(|outcome| outcome.project.as_ref()), &mut failures);
    }
    for failure in &failures {
        eprintln!("{failure}");
    }
    if !failures.is_empty() {
        eprintln!("{}", tr!("cli.update.failed_count", count = failures.len()));
    } else {
        println!("{}", tr!("cli.update.done"));
    }
    exit(!failures.is_empty())
}

fn update_global(ctx: &Context, checked: Option<&CrateUpdates>, failures: &mut Vec<String>) {
    println!("{}", tr!("cli.global.title"));
    let crates = match &ctx.snapshot.crates {
        Ok(crates) => crates,
        Err(reason) => {
            failures.push(tr!("cli.read_failed", reason = reason));
            return;
        }
    };
    let found = match checked {
        Some(found) => Cow::Borrowed(found),
        None => match crate_updates::check(crates, ctx.global_config(), ctx.credentials()) {
            Ok(found) => Cow::Owned(found),
            Err(reason) => {
                failures.push(tr!("cli.check.failed", reason = reason));
                return;
            }
        },
    };
    for (name, reason) in &found.failed {
        failures.push(tr!("cli.check.failure", name = name, reason = reason));
    }
    let cargo = ctx
        .snapshot
        .cargo()
        .unwrap_or_else(|| process::executable("cargo"));
    let cargo_home = &ctx.snapshot.paths.cargo_home.path;
    let host = ctx.snapshot.host_triple.as_deref();
    let mut updated = 0;
    for (krate, change) in outdated_crates(crates, &found) {
        let invocation = match crate_updates::update(
            &cargo,
            cargo_home,
            krate,
            &change.latest,
            ctx.global_config(),
            host,
        ) {
            Ok(invocation) => invocation,
            Err(reason) => {
                failures.push(tr!(
                    "state.crates.update.failed",
                    name = krate.name,
                    reason = reason
                ));
                continue;
            }
        };
        println!(
            "{}",
            tr!(
                "state.crates.update.heading",
                name = krate.name,
                version = krate.version,
                latest = change.latest
            )
        );
        match execute(&invocation) {
            Ok(true) => {
                updated += 1;
                println!(
                    "{}",
                    tr!(
                        "state.crates.update.done",
                        name = krate.name,
                        latest = change.latest
                    )
                );
            }
            Ok(false) => failures.push(tr!(
                "state.crates.update.failed",
                name = krate.name,
                reason = tr!("cli.command.failed")
            )),
            Err(reason) => failures.push(tr!(
                "state.crates.update.failed",
                name = krate.name,
                reason = reason
            )),
        }
    }
    if updated == 0 && failures.is_empty() {
        println!("{}", tr!("cli.current"));
    }
}

fn update_project(
    ctx: &Context,
    checked: Option<&updates::DependencyUpdates>,
    failures: &mut Vec<String>,
) {
    let loaded = match &ctx.project {
        ProjectLoad::Loaded(loaded) => loaded,
        ProjectLoad::None => {
            println!("{}", tr!("cli.project.none"));
            return;
        }
        ProjectLoad::Failed(reason) => {
            failures.push(reason.clone());
            return;
        }
    };
    println!(
        "{}",
        tr!("cli.project.title", path = loaded.root.display())
    );
    let cargo = match &loaded.cargo {
        Some(cargo) => cargo.clone(),
        None => match ctx.snapshot.cargo() {
            Some(cargo) => Cargo {
                program: cargo,
                rustc: None,
            },
            None => {
                failures.push(tr!("state.cannot.update_dependencies"));
                return;
            }
        },
    };
    let config = project::configuration(&loaded.root, ctx.global_config());
    let found = match checked {
        Some(found) => Cow::Borrowed(found),
        None => match updates::check(&loaded.project, config.as_ref(), ctx.credentials()) {
            Ok(found) => Cow::Owned(found),
            Err(reason) => {
                failures.push(tr!("cli.check.failed", reason = reason));
                return;
            }
        },
    };
    for (name, reason) in &found.failed {
        failures.push(tr!("cli.check.failure", name = name, reason = reason));
    }
    let outdated: Vec<_> = outdated_dependencies(&loaded.project, &found).collect();
    let mut updated = 0;
    for (dependency, _, next) in &outdated {
        let invocation = updates::update(&cargo, &loaded.project, dependency);
        println!(
            "{}",
            tr!(
                "state.deps.update.heading",
                name = dependency.name,
                locked = dependency.locked.as_deref().unwrap_or(""),
                next = next
            )
        );
        match execute(&invocation) {
            Ok(true) => {
                updated += 1;
                println!("{}", tr!("state.deps.update.done", name = dependency.name));
            }
            Ok(false) => failures.push(tr!(
                "state.deps.update.failed",
                name = dependency.name,
                reason = tr!("cli.command.failed")
            )),
            Err(reason) => failures.push(tr!(
                "state.deps.update.failed",
                name = dependency.name,
                reason = reason
            )),
        }
    }
    let beyond = beyond_dependencies(&loaded.project, &found).count();
    if beyond > 0 {
        println!("{}", tr!("cli.update.beyond_hint", count = beyond));
    }
    if updated == 0 && failures.is_empty() {
        println!("{}", tr!("cli.current"));
    }
}

/// The crates whose installed version still matches what was checked, with the version to install.
fn outdated_crates<'a>(
    crates: &'a [core::InstalledCrate],
    found: &'a CrateUpdates,
) -> impl Iterator<Item = (&'a core::InstalledCrate, &'a CrateUpdate)> {
    found.updates.iter().filter_map(move |update| {
        let krate = crates.iter().find(|krate| krate.name == update.name)?;
        (krate.version == update.installed).then_some((krate, update))
    })
}

/// The dependencies whose lock file still holds the version that was checked, with the newest
/// version their requirement admits.
fn outdated_dependencies<'a>(
    project: &'a Project,
    found: &'a updates::DependencyUpdates,
) -> impl Iterator<Item = (&'a Dependency, &'a DependencyUpdate, &'a str)> {
    project.dependencies.iter().filter_map(move |dependency| {
        let update = found.found.iter().find(|update| update.is_about(dependency))?;
        let locked = dependency.locked.as_deref()?;
        update
            .update_for(locked)
            .map(|next| (dependency, update, next))
    })
}

/// The dependencies whose newest version needs a change to `Cargo.toml`, counted for the hint.
fn beyond_dependencies<'a>(
    project: &'a Project,
    found: &'a updates::DependencyUpdates,
) -> impl Iterator<Item = &'a Dependency> {
    project.dependencies.iter().filter(move |dependency| {
        let Some(update) = found.found.iter().find(|update| update.is_about(dependency)) else {
            return false;
        };
        let Some(locked) = dependency.locked.as_deref() else {
            return false;
        };
        update.update_for(locked).is_none() && update.latest.is_some()
    })
}

/// Runs cargo in the caller's terminal, returning whether it succeeded.
fn execute(invocation: &Invocation) -> Result<bool, String> {
    process::run_inheriting(invocation)
        .map(|status| status.success())
        .map_err(|error| error.to_string())
}

fn exit(failed: bool) -> ExitCode {
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn no_arguments_opens_the_window() {
        assert_eq!(parse(&[]), Ok(None));
    }

    #[test]
    fn check_and_update_cover_both_by_default() {
        for (name, expected) in [
            (
                "check",
                Command::Check(Scope {
                    global: true,
                    project: true,
                    directory: None,
                    yes: false,
                }),
            ),
            (
                "update",
                Command::Update(Scope {
                    global: true,
                    project: true,
                    directory: None,
                    yes: false,
                }),
            ),
        ] {
            assert_eq!(parse(&args(&[name])), Ok(Some(expected)));
        }
    }

    #[test]
    fn scope_flags_and_a_project_directory_are_understood() {
        assert_eq!(
            parse(&args(&["check", "--global"])),
            Ok(Some(Command::Check(Scope {
                global: true,
                project: false,
                directory: None,
                yes: false,
            })))
        );
        assert_eq!(
            parse(&args(&["update", "-p", "/srv/app"])),
            Ok(Some(Command::Update(Scope {
                global: false,
                project: true,
                directory: Some(PathBuf::from("/srv/app")),
                yes: false,
            })))
        );
        assert_eq!(
            parse(&args(&["check", "-g", "--project", "/srv/app"])),
            Ok(Some(Command::Check(Scope {
                global: true,
                project: true,
                directory: Some(PathBuf::from("/srv/app")),
                yes: false,
            })))
        );
    }

    #[test]
    fn yes_answers_the_prompt_without_changing_the_scope() {
        assert_eq!(
            parse(&args(&["check", "-y"])),
            Ok(Some(Command::Check(Scope {
                global: true,
                project: true,
                directory: None,
                yes: true,
            })))
        );
        assert_eq!(
            parse(&args(&["check", "--yes", "-p", "/srv/app"])),
            Ok(Some(Command::Check(Scope {
                global: false,
                project: true,
                directory: Some(PathBuf::from("/srv/app")),
                yes: true,
            })))
        );
    }

    #[test]
    fn help_and_version_are_recognised() {
        assert_eq!(parse(&args(&["help"])), Ok(Some(Command::Help)));
        assert_eq!(parse(&args(&["--help"])), Ok(Some(Command::Help)));
        assert_eq!(parse(&args(&["check", "-h"])), Ok(Some(Command::Help)));
        assert_eq!(parse(&args(&["--version"])), Ok(Some(Command::Version)));
        assert_eq!(parse(&args(&["-V"])), Ok(Some(Command::Version)));
    }

    #[test]
    fn a_wrong_command_or_option_is_rejected() {
        assert!(parse(&args(&["nope"])).is_err());
        assert!(parse(&args(&["check", "--nope"])).is_err());
        assert!(parse(&args(&["check", "/one", "/two"])).is_err());
    }

}
