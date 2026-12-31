//! Running external commands off the UI thread.

use std::{
    ffi::{OsStr, OsString},
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crate::tr;

/// Upper bound for one `rustup` / `rustc` invocation that only reports; they normally finish in
/// milliseconds.
const TIMEOUT: Duration = Duration::from_secs(15);

/// The most lines a [`Running`] command keeps of its output.
const OUTPUT_LINES: usize = 5_000;

/// How long after a command has exited its output is still waited for.
const DRAIN_TIME: Duration = Duration::from_secs(1);

/// What a finished command left behind. A non-zero exit is not an error in itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// A command and where to run it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// The working directory; the process's own when `None`.
    pub directory: Option<PathBuf>,
    /// What the command is to find in its environment, over what rsup itself has.
    pub env: Vec<(String, OsString)>,
    /// How long a command followed as a job may run; `None` when it may take as long as it needs.
    pub timeout: Option<Duration>,
}

impl Invocation {
    pub fn new(program: impl Into<PathBuf>, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            directory: None,
            env: Vec::new(),
            timeout: None,
        }
    }

    /// Runs the command in `directory` instead of wherever rsup itself was started.
    pub fn in_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.directory = Some(directory.into());
        self
    }

    /// Gives the command at most `timeout` to finish when it is followed as a job; one that
    /// takes longer is ended together with what it started.
    pub fn within(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Has the command find `name` set to `value` in its environment.
    pub fn with_env(mut self, name: &str, value: impl Into<OsString>) -> Self {
        self.env.push((name.to_string(), value.into()));
        self
    }

    /// Asks cargo to draw its progress bar whatever its output is.
    ///
    /// The bar is the one place cargo counts what is left of a build (`Building [  ] 12/25`), and
    /// it draws it only to a terminal unless told otherwise. `always` is only taken together with
    /// a width: without one cargo refuses to build at all, saying so.
    pub fn reporting_progress(self) -> Self {
        self.with_env("CARGO_TERM_PROGRESS_WHEN", "always")
            .with_env("CARGO_TERM_PROGRESS_WIDTH", "100")
    }
}

/// Runs `program` with `args` and waits for it to exit.
///
/// Fails only when the program cannot be started or does not finish within [`TIMEOUT`].
pub fn run(program: &Path, args: &[&str]) -> io::Result<CommandOutput> {
    run_within(&Invocation::new(program, args), TIMEOUT)
}

/// Runs `invocation`, wherever it says, and waits for it to exit.
///
/// Fails only when the program cannot be started or does not finish within `timeout`.
pub fn run_within(invocation: &Invocation, timeout: Duration) -> io::Result<CommandOutput> {
    let mut child = spawn(invocation)?;
    // Drain both pipes concurrently so a large output cannot block the child on a full pipe.
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            None => {
                kill_tree(&mut child);
                let _ = child.wait();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    tr!(
                        "core.process.timeout",
                        program = invocation.program.display(),
                        timeout = format!("{timeout:?}")
                    ),
                ));
            }
        }
    };

    Ok(CommandOutput {
        success: status.success(),
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

/// Runs `invocation` in the caller's own terminal, so its output and progress bar appear as they
/// happen. Used by the command line, where there is a terminal to write to.
pub fn run_inheriting(invocation: &Invocation) -> io::Result<ExitStatus> {
    let mut command = Command::new(&invocation.program);
    command.args(&invocation.args).stdin(Stdio::null());
    if let Some(directory) = &invocation.directory {
        command.current_dir(directory);
    }
    command.envs(invocation.env.iter().map(|(name, value)| (name, value)));
    hide_console_window(&mut command);
    command.status()
}

fn spawn(invocation: &Invocation) -> io::Result<Child> {
    let mut command = Command::new(&invocation.program);
    command
        .args(&invocation.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(directory) = &invocation.directory {
        command.current_dir(directory);
    }
    command.envs(invocation.env.iter().map(|(name, value)| (name, value)));
    hide_console_window(&mut command);
    // Its own process group, so that killing it can take everything it started with it: cargo
    // and rustup run rustc and downloads of their own, which a kill of the child alone leaves
    // running in the background.
    isolate_process_group(&mut command);
    command.spawn()
}

/// Ends `child` and every process it started.
fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        // SAFETY: `kill` is given a negative pid, which is the process group the child leads
        // (`isolate_process_group`), and the number every Unix gives SIGKILL.
        const SIGKILL: i32 = 9;
        let pid = child.id() as i32;
        if pid > 0 {
            unsafe { kill(-pid, SIGKILL) };
        }
    }
    #[cfg(windows)]
    {
        // Windows has no process group to signal: `taskkill /T` walks the tree itself.
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
}

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
fn isolate_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;

    command.process_group(0);
}

#[cfg(not(unix))]
fn isolate_process_group(_: &mut Command) {}

fn drain(pipe: Option<impl Read + Send + 'static>) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        clean(&String::from_utf8_lossy(&bytes), true)
    })
}

/// Takes ANSI escape sequences and control characters out of what a command wrote, leaving tabs
/// and, where `keep_newlines` is set, line breaks: rsup shows command output as plain text.
fn clean(text: &str, keep_newlines: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.peek().copied() {
                // CSI: parameters and intermediates up to a final byte in `@`..=`~`.
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC: a title or link, ended by BEL or ESC `\`.
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\u{7}' {
                            break;
                        }
                        if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Any other escape takes the character after it as part of itself.
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\t' => out.push(c),
            '\n' | '\r' if keep_newlines => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// A command that has been started and reports its output while it runs.
pub struct Running {
    state: Mutex<RunningState>,
    output: Arc<Output>,
}

/// What a running command has written so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Written {
    /// The lines kept, oldest first.
    pub lines: Vec<String>,
    /// How many lines have been written in all: those not in `lines` were dropped from the front
    /// of the list to keep it short.
    pub count: usize,
}

/// What a [`Running`] command has written, and how much of it may still be coming.
struct Output {
    /// The lines so far, oldest first.
    lines: Mutex<Vec<String>>,
    /// How many lines have been written in all, of which `lines` keeps the last
    /// [`OUTPUT_LINES`].
    written: AtomicUsize,
    /// How many of the command's output streams are still open.
    open: AtomicUsize,
}

enum RunningState {
    Running(Child),
    Ended {
        status: ExitStatus,
        /// When the command was seen to exit.
        since: Instant,
    },
}

/// Starts `invocation` without waiting for it to end.
pub fn start(invocation: &Invocation) -> io::Result<Running> {
    let mut child = spawn(invocation)?;
    let output = Arc::new(Output {
        lines: Mutex::new(Vec::new()),
        written: AtomicUsize::new(0),
        open: AtomicUsize::new(0),
    });
    let streams = Arc::downgrade(&output);
    collect(child.stdout.take(), &streams);
    collect(child.stderr.take(), &streams);
    Ok(Running {
        state: Mutex::new(RunningState::Running(child)),
        output,
    })
}

impl Running {
    /// The lines the command has written so far, oldest first.
    pub fn output(&self) -> Written {
        let lines = self
            .output
            .lines
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Written {
            lines: lines.clone(),
            count: self.output.written.load(Ordering::Acquire),
        }
    }

    /// `Ok(None)` while the command runs, then how it ended, every time it is asked.
    ///
    /// The end is reported once the command's streams have closed, so that [`Self::output`] is
    /// complete by then. A stream that a process the command started keeps open holds the end
    /// back for at most [`DRAIN_TIME`].
    pub fn poll(&self) -> io::Result<Option<ExitStatus>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            match &mut *state {
                RunningState::Ended { status, since } => {
                    let drained = self.output.open.load(Ordering::Acquire) == 0
                        || since.elapsed() >= DRAIN_TIME;
                    return if drained { Ok(Some(*status)) } else { Ok(None) };
                }
                RunningState::Running(child) => match child.try_wait()? {
                    Some(status) => {
                        *state = RunningState::Ended {
                            status,
                            since: Instant::now(),
                        }
                    }
                    None => return Ok(None),
                },
            }
        }
    }

    /// Ends the command, and whatever it started.
    pub fn kill(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let RunningState::Running(child) = &mut *state {
            kill_tree(child);
        }
    }
}

impl Drop for Running {
    /// A command outlives the window that started it only until it is closed.
    fn drop(&mut self) {
        self.kill();
    }
}

/// Copies what the command writes to `pipe` into `output`, line by line, until the pipe closes.
fn collect(pipe: Option<impl Read + Send + 'static>, output: &Weak<Output>) {
    let Some(mut reader) = pipe else {
        return;
    };
    let Some(count) = output.upgrade() else {
        return;
    };
    count.open.fetch_add(1, Ordering::Release);
    drop(count);
    let output = Weak::clone(output);
    thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        let mut rest = Vec::new();
        while let Ok(read) = reader.read(&mut chunk) {
            if read == 0 || output.upgrade().is_none() {
                break;
            }
            rest.extend_from_slice(&chunk[..read]);
            // A progress bar redraws with a carriage return, which ends a line here as well.
            while let Some(end) = rest.iter().position(|byte| matches!(byte, b'\n' | b'\r')) {
                keep_line(&output, rest.drain(..=end).collect());
            }
            // A line that never ends must not grow without bound.
            if rest.len() > 16 * 1024 {
                keep_line(&output, std::mem::take(&mut rest));
            }
        }
        keep_line(&output, rest);
        // Last, so that whoever sees no stream open also sees everything this one wrote.
        if let Some(count) = output.upgrade() {
            count.open.fetch_sub(1, Ordering::Release);
        }
    });
}

fn keep_line(output: &Weak<Output>, bytes: Vec<u8>) {
    let line = clean(&String::from_utf8_lossy(&bytes), false)
        .trim()
        .to_string();
    if line.is_empty() {
        return;
    }
    let Some(output) = output.upgrade() else {
        return;
    };
    let mut lines = output.lines.lock().unwrap_or_else(PoisonError::into_inner);
    if lines.len() == OUTPUT_LINES {
        lines.remove(0);
    }
    lines.push(line);
    // While the lines are held, so that no one reads fewer lines than were counted.
    output.written.fetch_add(1, Ordering::Release);
}

// CREATE_NO_WINDOW: a GUI app owns no console, so without this every child flashes one.
#[cfg(windows)]
fn hide_console_window(command: &mut Command) {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console_window(_: &mut Command) {}

/// The line that best explains a failure: rustup's `error: …` line when it prints one, otherwise
/// the last line it wrote.
pub fn explain<'a>(lines: impl Iterator<Item = &'a str>) -> Option<String> {
    let lines: Vec<&str> = lines
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines
        .iter()
        .find(|line| line.starts_with("error"))
        .or_else(|| lines.last())
        .map(|line| line.to_string())
}

impl CommandOutput {
    /// The error to report for a command that exited unsuccessfully.
    pub fn failure(&self) -> io::Error {
        io::Error::other(self.describe_failure())
    }

    fn describe_failure(&self) -> String {
        explain(self.stderr.lines().chain(self.stdout.lines()))
            .unwrap_or_else(|| tr!("core.process.status"))
    }
}

/// Names an executable the way the current platform does.
pub fn executable(stem: impl AsRef<OsStr>) -> PathBuf {
    let mut name = stem.as_ref().to_os_string();
    if cfg!(windows) {
        name.push(".exe");
    }
    name.into()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn wait_for_end(command: &Arc<Running>) -> ExitStatus {
        for _ in 0..500 {
            if let Some(status) = command.poll().unwrap() {
                return status;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("the command did not end");
    }

    #[cfg(unix)]
    #[test]
    fn captures_both_streams_and_the_exit_status() {
        let output = run(Path::new("sh"), &["-c", "echo out; echo err 1>&2; exit 3"]).unwrap();

        assert!(!output.success);
        assert_eq!(output.stdout.trim(), "out");
        assert_eq!(output.stderr.trim(), "err");
    }

    #[test]
    fn failure_prefers_the_error_line_and_falls_back_to_the_last_one() {
        let output = CommandOutput {
            success: false,
            stdout: String::new(),
            stderr: "info: setting up\nerror: toolchain 'x' is not installed\n".into(),
        };
        assert_eq!(
            output.describe_failure(),
            "error: toolchain 'x' is not installed"
        );

        let output = CommandOutput {
            success: false,
            stdout: "something\nwent wrong\n".into(),
            stderr: String::new(),
        };
        assert_eq!(output.describe_failure(), "went wrong");

        let output = CommandOutput {
            success: false,
            stdout: String::new(),
            stderr: "\n".into(),
        };
        assert_eq!(output.describe_failure(), "命令以非零状态退出");
    }

    #[cfg(unix)]
    #[test]
    fn output_that_is_not_utf8_is_still_captured() {
        let output = run(Path::new("sh"), &["-c", "printf '\\xff\\xfe ok'"]).unwrap();

        assert_eq!(output.stdout, "\u{fffd}\u{fffd} ok");
    }

    #[test]
    fn a_program_that_cannot_be_started_is_an_error() {
        let error = run(Path::new("/nonexistent/rsup-no-such-program"), &[]).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::NotFound);

        let error = start(&Invocation::new("/nonexistent/rsup-no-such-program", &[]))
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn a_running_command_reports_its_output_and_how_it_ended() {
        let command = Arc::new(
            start(&Invocation::new(
                "sh",
                &["-c", "echo out; echo err 1>&2; sleep 0.2; echo last"],
            ))
            .unwrap(),
        );
        assert_eq!(command.poll().unwrap(), None);

        let status = wait_for_end(&command);

        assert!(status.success());
        // Both streams feed one list, so only the order within a stream is fixed.
        let output = command.output().lines;
        assert_eq!(output.last().map(String::as_str), Some("last"));
        assert!(output.contains(&"err".to_string()));
        assert_eq!(
            output
                .iter()
                .filter(|line| *line != "err")
                .collect::<Vec<_>>(),
            ["out", "last"]
        );
        assert_eq!(command.poll().unwrap(), Some(status));
    }

    #[test]
    fn asking_cargo_for_its_progress_bar_always_comes_with_the_width_it_wants() {
        // `always` on its own makes cargo refuse to build at all, saying a width is required.
        assert_eq!(
            Invocation::new("cargo", &["install", "fnm"]).reporting_progress(),
            Invocation {
                program: "cargo".into(),
                args: vec!["install".into(), "fnm".into()],
                directory: None,
                env: vec![
                    ("CARGO_TERM_PROGRESS_WHEN".into(), "always".into()),
                    ("CARGO_TERM_PROGRESS_WIDTH".into(), "100".into()),
                ],
                timeout: None,
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_writes_more_than_is_kept_still_says_how_many_lines_it_wrote() {
        let command = Arc::new(
            start(&Invocation::new(
                "sh",
                &[
                    "-c",
                    "i=0; while [ $i -lt 5100 ]; do i=$((i+1)); echo line$i; done",
                ],
            ))
            .unwrap(),
        );

        wait_for_end(&command);

        // The list drops its oldest lines once it is full, though what it counted of them is what
        // says how far reading has got.
        let written = command.output();
        assert_eq!(written.count, 5_100);
        assert_eq!(written.lines.len(), OUTPUT_LINES);
        assert_eq!(written.lines.first().map(String::as_str), Some("line101"));
        assert_eq!(written.lines.last().map(String::as_str), Some("line5100"));
    }

    #[cfg(unix)]
    #[test]
    fn a_bar_drawn_again_and_again_comes_as_lines_of_their_own() {
        // cargo redraws its bar with a carriage return, so every frame of it is a line to read.
        let command = Arc::new(
            start(&Invocation::new(
                "sh",
                &[
                    "-c",
                    "printf '    Building [=>  ] 1/25: a\r    Building [==>  ] 2/25: a\r'",
                ],
            ))
            .unwrap(),
        );

        wait_for_end(&command);

        assert_eq!(
            command.output().lines,
            ["Building [=>  ] 1/25: a", "Building [==>  ] 2/25: a"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_end_is_reported_once_everything_the_command_wrote_has_been_read() {
        let command = Arc::new(
            start(&Invocation::new(
                "sh",
                &["-c", "sleep 0.15; echo first; echo second 1>&2"],
            ))
            .unwrap(),
        );
        assert_eq!(command.poll().unwrap(), None);

        wait_for_end(&command);

        // Written just before exiting, so it was never there to be read while the command ran.
        let output = command.output().lines;
        assert!(output.contains(&"first".to_string()), "{output:?}");
        assert!(output.contains(&"second".to_string()), "{output:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_stream_a_leftover_process_holds_open_delays_the_end_a_little() {
        let command =
            Arc::new(start(&Invocation::new("sh", &["-c", "(sleep 3) & echo started"])).unwrap());
        let started = Instant::now();

        wait_for_end(&command);

        assert!(started.elapsed() < DRAIN_TIME + Duration::from_secs(1));
        assert_eq!(command.output().lines, ["started"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_command_given_a_time_limit_ends_once_it_is_past() {
        let quick = run_within(
            &Invocation::new("sh", &["-c", "echo done"]),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(quick.stdout.trim(), "done");

        let slow = run_within(
            &Invocation::new("sh", &["-c", "sleep 30"]),
            Duration::from_millis(200),
        )
        .err()
        .unwrap();
        assert_eq!(slow.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn escape_sequences_and_control_characters_are_taken_out() {
        assert_eq!(
            clean("\u{1b}[31merror\u{1b}[0m: bad\u{7}\tline", false),
            "error: bad\tline"
        );
        assert_eq!(clean("a\u{1b}]0;title\u{7}b", false), "ab");
        assert_eq!(clean("a\nb\rc", true), "a\nb\rc");
        assert_eq!(clean("a\nb", false), "ab");
    }

    #[cfg(unix)]
    #[test]
    fn a_command_s_coloured_output_is_captured_without_the_colours() {
        let output = run(
            Path::new("sh"),
            &["-c", "printf '\\033[31merror\\033[0m: bad\\007\\n'"],
        )
        .unwrap();

        assert_eq!(output.stdout.trim_end(), "error: bad");
    }

    #[cfg(unix)]
    #[test]
    fn a_running_command_can_be_killed() {
        let command = start(&Invocation::new("sh", &["-c", "echo started; sleep 30"])).unwrap();
        thread::sleep(Duration::from_millis(100));

        command.kill();

        assert!(!wait_for_end(&Arc::new(command)).success());
    }

    #[cfg(unix)]
    #[test]
    fn killing_a_command_also_ends_what_it_started() {
        let dir = std::env::temp_dir().join(format!("rsup-process-tree-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("pid");
        // The shell starts a long-running grandchild and keeps its pid, then waits on it.
        let script = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let command = Arc::new(start(&Invocation::new("sh", &["-c", &script])).unwrap());

        let mut pid = String::new();
        for _ in 0..500 {
            if let Ok(read) = std::fs::read_to_string(&pid_file)
                && !read.trim().is_empty()
            {
                pid = read.trim().to_string();
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!pid.is_empty(), "the grandchild never wrote its pid");

        command.kill();
        wait_for_end(&command);

        let alive = || {
            Command::new("kill")
                .args(["-0", &pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        };
        for _ in 0..200 {
            if !alive() {
                std::fs::remove_dir_all(dir).unwrap();
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = Command::new("kill").args(["-9", &pid]).status();
        std::fs::remove_dir_all(dir).unwrap();
        panic!("the grandchild {pid} outlived the command that started it");
    }

    #[cfg(unix)]
    #[test]
    fn a_command_runs_in_the_directory_it_is_given() {
        let command = Invocation::new("sh", &["-c", "pwd"]).in_directory("/");

        assert_eq!(
            run_lines(&command).unwrap(),
            std::fs::canonicalize("/").unwrap().display().to_string()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_command_finds_in_its_environment_what_it_was_given() {
        let command = Invocation::new("sh", &["-c", "printf \"%s|%s|\" \"$RSUP_PROBE\" \"$PATH\""])
            .with_env("RSUP_PROBE", "given");

        assert!(run_lines(&command).unwrap().starts_with("given|"));
        assert!(
            run_lines(&command).unwrap().contains(":/"),
            "the rest is still there"
        );
    }

    #[cfg(unix)]
    fn run_lines(command: &Invocation) -> io::Result<String> {
        let running = start(command)?;
        let running = Arc::new(running);
        wait_for_end(&running);
        Ok(running.output().lines.join("\n"))
    }
}
