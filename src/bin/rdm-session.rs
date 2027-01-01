//! Logs one user in and keeps the session open until the desktop ends.
//!
//! The login manager starts one of these for each login, so a fault in a login rule cannot stop the manager.

use std::{
    env,
    ffi::{CStr, CString},
    fs::OpenOptions,
    io::{self, BufReader, Stdin},
    os::unix::process::CommandExt,
    process::{self, Child, Command, ExitCode, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError, channel},
    thread,
    time::{Duration, Instant},
};

use nix::unistd::{Uid, User, initgroups, setgid, setuid};
use pam_client2::{Context, ConversationHandler, ErrorCode, Flag, Session};
use rdm::messages::{Class, DisplayKind, FromSession, SessionPlan, ToSession, receive, send};
use rustix::process::{
    Pid, Signal, ioctl_tiocsctty, kill_process, kill_process_group, setsid, test_kill_process_group,
};
use tracing::{debug, error, warn};
use tracing_subscriber::EnvFilter;

const USER_RULES: &str = "rdm-password";
const GREETER_RULES: &str = "rdm-greeter";
/// For accounts that need no password, as the owner of the computer decided.
const AUTOMATIC_RULES: &str = "rdm-autologin";
/// Tells this program to become the user instead of logging one in.
const LAUNCH: &str = "--launch";
/// Tells this program to start an X server and a desktop on it, as the user.
const WITH_X11: &str = "--x11";
const LOGIN_SHELL: &str = "login-shell";
/// A login shell whose input is the text console, which only an X server needs.
const CONSOLE_SHELL: &str = "console-shell";
const DIRECT: &str = "direct";
const SEAT: &str = "seat0";
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/bin:/usr/sbin:/bin:/sbin";
/// The exit status of a login that nobody waits for any more.
const CANCELLED: i32 = 2;
/// How long a desktop may take to close its programs.
const STOP_TIME: Duration = Duration::from_secs(10);
/// How long programs that outlive the desktop may take to end.
const LEFTOVER_TIME: Duration = Duration::from_secs(3);
const LEFTOVER_CHECK_INTERVAL: Duration = Duration::from_millis(20);

#[path = "../x11.rs"]
mod x11;

type AnyError = Box<dyn std::error::Error>;

fn tell(message: &FromSession) -> io::Result<()> {
    send(&mut io::stdout().lock(), message)
}

/// Passes the questions of the login rules on to the manager.
struct Conversation {
    input: BufReader<Stdin>,
}

impl Conversation {
    fn ask(&mut self, prompt: &CStr, is_secret: bool) -> Result<CString, ErrorCode> {
        let text = prompt.to_string_lossy().trim().trim_end_matches(':').to_owned();
        tell(&FromSession::Ask { text, is_secret }).map_err(|_| ErrorCode::CONV_ERR)?;
        match receive(&mut self.input) {
            Ok(Some(ToSession::Answer(answer))) => CString::new(answer.as_bytes()).map_err(|_| ErrorCode::CONV_ERR),
            // The login rules would count an error as a wrong password and lock the account after a few.
            _ => process::exit(CANCELLED),
        }
    }

    fn show(message: &CStr) {
        let text = message.to_string_lossy().trim().to_owned();
        if let Err(error) = tell(&FromSession::Tell(text)) {
            warn!(%error, "A message of the login rules is lost");
        }
    }
}

impl ConversationHandler for Conversation {
    fn prompt_echo_on(&mut self, prompt: &CStr) -> Result<CString, ErrorCode> {
        self.ask(prompt, false)
    }

    fn prompt_echo_off(&mut self, prompt: &CStr) -> Result<CString, ErrorCode> {
        self.ask(prompt, true)
    }

    fn text_info(&mut self, message: &CStr) {
        Self::show(message);
    }

    fn error_msg(&mut self, message: &CStr) {
        Self::show(message);
    }
}

/// Returns what the user reads after a failed login, which never says whether the account exists.
fn refusal(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::ACCT_EXPIRED => "This account has expired.",
        ErrorCode::MAXTRIES => "There were too many wrong attempts. Try again later.",
        ErrorCode::AUTH_ERR | ErrorCode::USER_UNKNOWN | ErrorCode::PERM_DENIED => {
            "Sorry, that didn’t work. Please try again."
        }
        _ => "The login is not possible right now. The system log says why.",
    }
}

/// Checks who logs in and whether they may.
fn check(context: &mut Context<Conversation>, class: Class) -> Result<(), pam_client2::Error> {
    if class == Class::Greeter {
        return Ok(());
    }
    context.authenticate(Flag::NONE)?;
    match context.acct_mgmt(Flag::NONE) {
        Err(error) if error.code() == ErrorCode::NEW_AUTHTOK_REQD => context.chauthtok(Flag::CHANGE_EXPIRED_AUTHTOK),
        other => other,
    }
}

/// Lists what the login rules have to know before the session opens.
fn session_variables(plan: &SessionPlan) -> Vec<(String, String)> {
    let class = match plan.class {
        Class::Greeter => "greeter",
        Class::User | Class::Automatic => "user",
    };
    let kind = match plan.display {
        DisplayKind::Wayland => "wayland",
        DisplayKind::X11 => "x11",
    };
    let mut variables = vec![
        ("XDG_SEAT".to_owned(), SEAT.to_owned()),
        ("XDG_VTNR".to_owned(), plan.terminal.to_string()),
        ("XDG_SESSION_TYPE".to_owned(), kind.to_owned()),
        ("XDG_SESSION_CLASS".to_owned(), class.to_owned()),
    ];
    if let Some(first) = plan.desktop_names.split(':').find(|name| !name.is_empty()) {
        variables.push(("XDG_SESSION_DESKTOP".to_owned(), first.to_owned()));
        variables.push(("XDG_CURRENT_DESKTOP".to_owned(), plan.desktop_names.clone()));
    }
    variables.extend(plan.variables.iter().cloned());
    variables
}

fn terminal_file(number: u32) -> String {
    format!("/dev/tty{number}")
}

/// Starts the desktop as the user, through this program because only a new process can change its user safely.
fn start(plan: &SessionPlan, account: &str, session: &Session<Conversation>) -> io::Result<Child> {
    let kind = match (plan.class, plan.display) {
        (Class::Greeter, _) => DIRECT,
        (Class::User | Class::Automatic, DisplayKind::Wayland) => LOGIN_SHELL,
        (Class::User | Class::Automatic, DisplayKind::X11) => CONSOLE_SHELL,
    };
    let own_program = env::current_exe()?;
    let line = match plan.display {
        DisplayKind::Wayland => plan.command.clone(),
        DisplayKind::X11 => format!(
            "{} {WITH_X11} {} {}",
            own_program.display(),
            plan.terminal,
            plan.command
        ),
    };
    let mut command = Command::new(own_program);
    command
        .args([LAUNCH, account, &terminal_file(plan.terminal), &line, kind])
        .env_clear()
        .stdin(Stdio::null())
        // The output is where this program talks to the manager.
        .stdout(io::stderr());
    for (name, value) in session.envlist().iter_tuples() {
        command.env(name, value);
    }
    command.spawn()
}

/// Ends the desktop when the manager is gone, and by force if it does not react.
fn stop_with_manager(mut input: BufReader<Stdin>, pid: Pid, ended: &Receiver<()>) {
    // The manager sends nothing any more, so this returns only when it is gone.
    if let Ok(Some(_)) = receive::<ToSession>(&mut input) {
        warn!("The login manager sent an unexpected message, so the desktop ends");
    }
    for signal in [Signal::TERM, Signal::KILL] {
        if let Err(error) = kill_process(pid, signal) {
            warn!(%error, "The desktop could not be stopped");
            return;
        }
        if ended.recv_timeout(STOP_TIME) != Err(RecvTimeoutError::Timeout) {
            return;
        }
    }
}

/// Ends what outlives the first process of a desktop, which may be a wrapper that passes no signals on.
fn end_leftovers(group: Pid) {
    for signal in [Signal::TERM, Signal::KILL] {
        // The only error here means that nothing is left.
        if kill_process_group(group, signal).is_err() {
            return;
        }
        let deadline = Instant::now() + LEFTOVER_TIME;
        while Instant::now() < deadline {
            if test_kill_process_group(group).is_err() {
                return;
            }
            thread::sleep(LEFTOVER_CHECK_INTERVAL);
        }
    }
    warn!("Some programs of the desktop still run");
}

/// Waits for the desktop to end while watching the manager.
fn follow(mut child: Child) -> io::Result<bool> {
    let (end, ended) = channel();
    let pid = Pid::from_child(&child);
    thread::Builder::new()
        .name("manager watch".to_owned())
        .spawn(move || stop_with_manager(BufReader::new(io::stdin()), pid, &ended))?;
    let status = child.wait()?;
    if end.send(()).is_err() {
        debug!("Nobody waits for the end of the desktop");
    }
    end_leftovers(pid);
    if !status.success() {
        warn!(%status, "The desktop ended with an error");
    }
    Ok(status.success())
}

fn serve() -> Result<ExitCode, AnyError> {
    let mut input = BufReader::new(io::stdin());
    let Some(ToSession::Prepare(plan)) = receive(&mut input)? else {
        return Err("the login manager has to say who logs in".into());
    };
    let rules = match plan.class {
        Class::Greeter => GREETER_RULES,
        Class::User => USER_RULES,
        Class::Automatic => AUTOMATIC_RULES,
    };
    let mut context = Context::new(rules, Some(&plan.account), Conversation { input })
        .map_err(|error| error.into_without_payload())?;
    context.set_tty(Some(&terminal_file(plan.terminal)))?;
    for (name, value) in session_variables(&plan) {
        context.putenv(format!("{name}={value}"))?;
    }
    if let Err(error) = check(&mut context, plan.class) {
        warn!(%error, "A login was refused");
        tell(&FromSession::Refused(refusal(error.code()).to_owned()))?;
        return Ok(ExitCode::FAILURE);
    }
    // The login rules may turn what was typed into another account name.
    let account = context.user()?;
    tell(&FromSession::Accepted)?;
    let Some(ToSession::Open) = receive(&mut context.conversation_mut().input)? else {
        // The user changed their mind.
        return Ok(ExitCode::SUCCESS);
    };
    let session = context.open_session(Flag::NONE)?;
    let child = start(&plan, &account, &session)?;
    tell(&FromSession::Opened)?;
    let is_success = follow(child)?;
    Ok(if is_success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Becomes the user and turns into the desktop, so this returns only after an error.
fn launch(account: &str, terminal: &str, command: &str, kind: &str) -> Result<ExitCode, AnyError> {
    let user = User::from_name(account)?.ok_or("the account does not exist")?;
    setsid()?;
    let terminal = OpenOptions::new().read(true).write(true).open(terminal)?;
    ioctl_tiocsctty(&terminal)?;
    initgroups(&CString::new(user.name.as_str())?, user.gid)?;
    setgid(user.gid)?;
    setuid(user.uid)?;
    if !user.uid.is_root() && setuid(Uid::from_raw(0)).is_ok() {
        return Err("the rights of the system were not given up".into());
    }
    if let Err(error) = env::set_current_dir(&user.dir) {
        warn!(%error, folder = %user.dir.display(), "The home folder cannot be used");
        env::set_current_dir("/")?;
    }
    let mut program = if kind == DIRECT {
        let mut words = command.split_whitespace();
        let mut program = Command::new(words.next().ok_or("there is no command")?);
        program.args(words);
        program
    } else {
        let mut shell = Command::new(&user.shell);
        // A login shell reads the profile of the user first.
        shell.args(["-l", "-c", &format!("exec {command}")]);
        shell
    };
    if kind == CONSOLE_SHELL {
        program.stdin(terminal);
    }
    program
        .env("HOME", &user.dir)
        .env("USER", &user.name)
        .env("LOGNAME", &user.name)
        .env("SHELL", &user.shell);
    if env::var_os("PATH").is_none() {
        program.env("PATH", DEFAULT_PATH);
    }
    Err(program.exec().into())
}

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_env("RUNOME_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .without_time()
        .init();
    let arguments: Vec<String> = env::args().skip(1).collect();
    let words: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let result = match words[..] {
        [] => serve(),
        [LAUNCH, account, terminal, command, kind] => launch(account, terminal, command, kind),
        [WITH_X11, terminal, ref desktop @ ..] => match x11::run(terminal, desktop) {
            Ok(true) => Ok(ExitCode::SUCCESS),
            Ok(false) => Ok(ExitCode::FAILURE),
            Err(error) => Err(error.into()),
        },
        _ => Err("this program is started by rdm, the login manager".into()),
    };
    result.unwrap_or_else(|error| {
        error!(%error, "The session could not go on");
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_outlives_the_desktop() {
        let obedient = "tail -f /dev/null &";
        let stubborn = "trap '' TERM; tail -f /dev/null &";
        for script in [obedient, stubborn] {
            let mut wrapper = Command::new("sh")
                .args(["-c", script])
                .process_group(0)
                .spawn()
                .expect("the shell starts");
            let group = Pid::from_child(&wrapper);
            wrapper.wait().expect("the shell ends");
            assert!(test_kill_process_group(group).is_ok(), "nothing was left by {script}");
            end_leftovers(group);
            assert!(test_kill_process_group(group).is_err(), "something is left by {script}");
        }
    }
}
