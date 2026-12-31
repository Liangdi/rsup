//! The command line: checking and updating global packages and the current project's dependencies
//! without opening the window.
//!
//! Everything that talks to registries or runs cargo lives in `core`; this module only chooses
//! what to ask about, prints the answer, and reports the outcome through the exit code.

use std::{
    borrow::Cow,
    ffi::OsStr,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
};

use crate::{
    core::{
        self, CrateUpdates, Snapshot, crate_updates,
        process::{self, Invocation},
        project::{self, Cargo, Project, updates},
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
    /// Opens the window on the project in `PathBuf`; only the GUI handles it.
    Open(PathBuf),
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
/// `Ok(None)` means no command was given, so the caller opens the window as before. A single
/// argument that names a directory, or that is a non-UTF-8 path, also opens the window on that
/// directory's project: `rsup <目录>`.
pub fn parse<T: AsRef<OsStr>>(args: &[T]) -> Result<Option<Command>, String> {
    let Some(first) = args.first() else {
        return Ok(None);
    };
    let first = first.as_ref();
    if let Some(name) = first.to_str() {
        match name {
            "check" | "update" => return parse_scope(name, &args[1..]),
            "help" | "--help" | "-h" => return Ok(Some(Command::Help)),
            "--version" | "-V" => return Ok(Some(Command::Version)),
            _ => {}
        }
    }
    let shown = first.to_string_lossy();
    if shown.starts_with('-') {
        return Err(tr!("cli.unknown_command", command = shown));
    }
    if args.len() > 1 {
        return Err(tr!("cli.too_many_arguments"));
    }
    let directory = PathBuf::from(first);
    if directory.is_dir() {
        return Ok(Some(Command::Open(directory)));
    }
    // A path that is not there is a missing directory; a bare word is a mistyped command.
    let path_like = directory.is_absolute()
        || shown.contains('/')
        || shown.contains(std::path::MAIN_SEPARATOR)
        || shown.starts_with('.');
    if path_like {
        Err(tr!("cli.no_directory", path = directory.display()))
    } else {
        Err(tr!("cli.unknown_command", command = shown))
    }
}

/// The options of `check` and `update`, which take the same ones.
fn parse_scope<T: AsRef<OsStr>>(name: &str, rest: &[T]) -> Result<Option<Command>, String> {
    let mut scope = Scope::default();
    let mut default_scope = true;
    for arg in rest {
        let arg = arg.as_ref();
        let shown = arg.to_string_lossy();
        match shown.as_ref() {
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
            option if option.starts_with('-') => {
                return Err(tr!("cli.unknown_option", option = option));
            }
            _ if scope.directory.is_none() => scope.directory = Some(PathBuf::from(arg)),
            _ => return Err(tr!("cli.too_many_arguments")),
        }
    }
    if default_scope {
        scope.global = true;
        scope.project = true;
    }
    Ok(Some(if name == "check" {
        Command::Check(scope)
    } else {
        Command::Update(scope)
    }))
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
        Command::Open(directory) => {
            crate::ui::launch(Some(directory));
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
            outcome.has_updates |= crate_updates::outdated(crates, &found.updates)
                .next()
                .is_some();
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
    println!("{}", tr!("cli.project.title", path = loaded.root.display()));
    let config = project::configuration(&loaded.root, ctx.global_config());
    match updates::check(&loaded.project, config.as_ref(), ctx.credentials()) {
        Err(reason) => {
            eprintln!("{}", tr!("cli.check.failed", reason = reason));
            true
        }
        Ok(found) => {
            let failed = report_project(&loaded.project, &found);
            outcome.has_updates |= updates::outdated(&loaded.project.dependencies, &found.found)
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
        let Some(update) = found
            .found
            .iter()
            .find(|update| update.is_about(dependency))
        else {
            continue;
        };
        match update.reach_for(dependency) {
            Some(updates::Reach::Update(next)) => {
                outdated += 1;
                println!(
                    "{}",
                    tr!(
                        "cli.update.line",
                        name = dependency.name,
                        from = dependency.locked.as_deref().unwrap_or_default(),
                        to = next
                    )
                );
            }
            Some(updates::Reach::Upgrade(latest)) => {
                beyond += 1;
                let unlocked = tr!("project.version.unlocked");
                println!(
                    "{}",
                    tr!(
                        "cli.beyond.line",
                        name = dependency.name,
                        from = dependency.locked.as_deref().unwrap_or(&unlocked),
                        to = latest
                    )
                );
            }
            None => {}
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
        update_global(
            ctx,
            checked.and_then(|outcome| outcome.global.as_ref()),
            &mut failures,
        );
    }
    if scope.project {
        update_project(
            ctx,
            checked.and_then(|outcome| outcome.project.as_ref()),
            &mut failures,
        );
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
    for (krate, change) in crate_updates::outdated(crates, &found.updates) {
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
                failures.push(crate_updates::update_failed(&krate.name, &reason));
                continue;
            }
        };
        println!(
            "{}",
            crate_updates::update_heading(&krate.name, &krate.version, &change.latest)
        );
        match execute(&invocation) {
            Ok(true) => {
                updated += 1;
                println!(
                    "{}",
                    crate_updates::update_done(&krate.name, &change.latest)
                );
            }
            Ok(false) => failures.push(crate_updates::update_failed(
                &krate.name,
                &tr!("cli.command.failed"),
            )),
            Err(reason) => failures.push(crate_updates::update_failed(&krate.name, &reason)),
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
    println!("{}", tr!("cli.project.title", path = loaded.root.display()));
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
    let outdated: Vec<_> = updates::outdated(&loaded.project.dependencies, &found.found).collect();
    let mut updated = 0;
    for (dependency, _, next) in &outdated {
        let invocation = updates::update(&cargo, &loaded.project, dependency);
        println!(
            "{}",
            updates::update_heading(
                &dependency.name,
                dependency.locked.as_deref().unwrap_or_default(),
                next
            )
        );
        match execute(&invocation) {
            Ok(true) => {
                updated += 1;
                println!("{}", updates::update_done(&dependency.name));
            }
            Ok(false) => failures.push(updates::update_failed(
                &dependency.name,
                &tr!("cli.command.failed"),
            )),
            Err(reason) => failures.push(updates::update_failed(&dependency.name, &reason)),
        }
    }
    let beyond = updates::beyond(&loaded.project.dependencies, &found.found).count();
    if beyond > 0 {
        println!("{}", tr!("cli.update.beyond_hint", count = beyond));
    }
    if updated == 0 && failures.is_empty() {
        println!("{}", tr!("cli.current"));
    }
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
    use crate::tr;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn no_arguments_opens_the_window() {
        assert_eq!(parse::<String>(&[]), Ok(None));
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

    #[test]
    fn a_directory_is_understood_as_the_project_to_open() {
        let directory = std::env::temp_dir();
        assert_eq!(
            parse(&args(&[directory.to_str().unwrap()])),
            Ok(Some(Command::Open(directory.clone())))
        );

        // A path that is not there is told apart from a mistyped command.
        let missing = directory.join("rsup-no-such-directory");
        assert_eq!(
            parse(&args(&[missing.to_str().unwrap()])),
            Err(tr!("cli.no_directory", path = missing.display()))
        );
        // Only one directory can be opened.
        let shown = directory.to_str().unwrap();
        assert_eq!(
            parse(&args(&[shown, shown])),
            Err(tr!("cli.too_many_arguments"))
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_directory_that_is_not_utf8_is_kept_as_it_is() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt as _};

        let directory = std::env::temp_dir().join(OsString::from_vec(b"rsup-dir-\xff".to_vec()));
        std::fs::create_dir_all(&directory).unwrap();
        let raw: Vec<OsString> = vec![directory.clone().into_os_string()];

        assert_eq!(parse(&raw), Ok(Some(Command::Open(directory.clone()))));

        std::fs::remove_dir_all(&directory).unwrap();
    }

    /// `args()` panics on such an argument; one that is not UTF-8 is reported instead.
    #[cfg(unix)]
    #[test]
    fn an_argument_that_is_not_utf8_is_reported_and_does_not_panic() {
        use std::os::unix::ffi::OsStringExt as _;

        let raw = vec![std::ffi::OsString::from_vec(b"rsup-\xff".to_vec())];
        assert!(parse(&raw).is_err());
    }
}
