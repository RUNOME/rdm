//! The login manager of the RUNOME desktop.

mod accounts;
mod desktops;
mod manager;
mod worker;

use std::{
    env, fs, io,
    os::unix::{
        fs::{PermissionsExt, chown},
        net::UnixListener,
    },
    path::{Path, PathBuf},
    process::ExitCode,
};

use nix::unistd::{User, geteuid};
use rdm::messages::{GREETER_SOCKET, PowerAction};
use tracing::{error, warn};
use tracing_subscriber::EnvFilter;

use crate::manager::{Manager, Settings};

const HELP: &str = "rdm, the login manager of the RUNOME desktop

Usage: rdm [options]

  --terminal NUMBER  Use this text console, which is 1 without the option
  --greeter COMMAND  Show this login screen instead of runome-shell --greeter
  --help             Show this text

The system starts this program as the service rdm.service.";

const GREETER_ACCOUNT: &str = "rdm";
const SESSION_PROGRAM: &str = "rdm-session";
/// Where the session program is when it is not next to this one.
const LIBRARY_FOLDER: &str = "/usr/lib/rdm";
const MEMORY_FILE: &str = "/var/lib/rdm/choices.json";
const KEYBOARD_FILE: &str = "/etc/vconsole.conf";
const TERMINALS: std::ops::RangeInclusive<u32> = 1..=63;
/// What the system says about the language, which every session needs.
const LANGUAGE_VARIABLES: [&str; 8] = [
    "LANG",
    "LANGUAGE",
    "LC_TIME",
    "LC_NUMERIC",
    "LC_MONETARY",
    "LC_MEASUREMENT",
    "LC_PAPER",
    "LC_COLLATE",
];
/// Names of the keyboard in the settings of the computer, with what desktops look for.
const KEYBOARD_VARIABLES: [(&str, &str); 4] = [
    ("XKBLAYOUT", "XKB_DEFAULT_LAYOUT"),
    ("XKBVARIANT", "XKB_DEFAULT_VARIANT"),
    ("XKBMODEL", "XKB_DEFAULT_MODEL"),
    ("XKBOPTIONS", "XKB_DEFAULT_OPTIONS"),
];

type AnyError = Box<dyn std::error::Error>;

#[derive(Debug, PartialEq)]
struct Options {
    terminal: u32,
    greeter: String,
    is_help: bool,
}

fn parse_options(arguments: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        terminal: 1,
        greeter: "runome-shell --greeter".to_owned(),
        is_help: false,
    };
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--help" | "-h" => options.is_help = true,
            "--greeter" => options.greeter = arguments.next().ok_or("--greeter needs a command")?,
            "--terminal" => {
                let number = arguments.next().and_then(|value| value.parse().ok());
                let number = number.filter(|number| TERMINALS.contains(number));
                options.terminal = number.ok_or("--terminal needs a number from 1 to 63")?;
            }
            unknown => return Err(format!("Unknown option {unknown}, see --help")),
        }
    }
    Ok(options)
}

/// Returns the keyboard of the computer the way desktops expect it.
fn keyboard_variables(file: &str) -> Vec<(String, String)> {
    let value_of = |wanted: &str| {
        let mut values = file.lines().filter_map(|line| line.trim().split_once('='));
        let (_, value) = values.find(|(name, _)| *name == wanted)?;
        Some(value.trim_matches(['"', '\'']).to_owned()).filter(|value| !value.is_empty())
    };
    let known = |(from, to): &(&str, &str)| Some(((*to).to_owned(), value_of(from)?));
    KEYBOARD_VARIABLES.iter().filter_map(known).collect()
}

fn common_variables() -> Vec<(String, String)> {
    let language = LANGUAGE_VARIABLES
        .iter()
        .filter_map(|name| Some(((*name).to_owned(), env::var(name).ok()?)));
    // Most computers without this file have the usual keyboard.
    let keyboard = fs::read_to_string(KEYBOARD_FILE).unwrap_or_default();
    language.chain(keyboard_variables(&keyboard)).collect()
}

fn session_program() -> io::Result<PathBuf> {
    let own = env::current_exe()?;
    let own_folder = own.parent().unwrap_or(Path::new("/"));
    let mut places = [own_folder, Path::new(LIBRARY_FOLDER)]
        .map(|folder| folder.join(SESSION_PROGRAM))
        .into_iter();
    places
        .find(|program| program.is_file())
        .ok_or_else(|| io::Error::other(format!("{SESSION_PROGRAM} is not installed in {LIBRARY_FOLDER}")))
}

/// Opens the place where only the login screen can connect.
fn open_socket(greeter: &User) -> io::Result<UnixListener> {
    const OWNER_ONLY: u32 = 0o600;
    let path = Path::new(GREETER_SOCKET);
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(OWNER_ONLY))?;
    chown(path, Some(greeter.uid.as_raw()), Some(greeter.gid.as_raw()))?;
    Ok(listener)
}

fn change_power(action: PowerAction) -> Result<(), String> {
    let method = match action {
        PowerAction::Suspend => "Suspend",
        PowerAction::Restart => "Reboot",
        PowerAction::PowerOff => "PowerOff",
    };
    zbus::block_on(async {
        let bus = zbus::Connection::system().await?;
        let is_interactive = false;
        let logind = "org.freedesktop.login1";
        bus.call_method(
            Some(logind),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            method,
            &is_interactive,
        )
        .await
        .map(drop)
    })
    .or_else(|error: zbus::Error| {
        if is_in_progress(&error) {
            return Ok(());
        }
        Err(error.to_string())
    })
}

/// Returns whether the computer already does what it was asked for, such as after closing the lid.
fn is_in_progress(error: &zbus::Error) -> bool {
    const IN_PROGRESS: &str = "org.freedesktop.login1.OperationInProgress";
    matches!(error, zbus::Error::MethodError(name, ..) if name.as_str() == IN_PROGRESS)
}

/// Brings the text console to the front, on which the login screen appears.
fn show_terminal(number: u32) -> zbus::Result<()> {
    zbus::block_on(async {
        let bus = zbus::Connection::system().await?;
        let logind = "org.freedesktop.login1";
        let seat = "org.freedesktop.login1.Seat";
        bus.call_method(
            Some(logind),
            "/org/freedesktop/login1/seat/seat0",
            Some(seat),
            "SwitchTo",
            &number,
        )
        .await
        .map(drop)
    })
}

fn run(options: Options) -> Result<(), AnyError> {
    if !geteuid().is_root() {
        return Err("only the system can start the login manager, see --help".into());
    }
    let greeter = User::from_name(GREETER_ACCOUNT)?
        .ok_or_else(|| format!("the account {GREETER_ACCOUNT} is missing, which systemd-sysusers creates"))?;
    let listener = open_socket(&greeter)?;
    if let Err(error) = show_terminal(options.terminal) {
        warn!(%error, "The login screen may be on a console that is not shown");
    }
    let settings = Settings {
        session_program: session_program()?,
        greeter_account: greeter.name,
        greeter_uid: greeter.uid.as_raw(),
        greeter_command: options.greeter,
        terminal: options.terminal,
        memory_file: MEMORY_FILE.into(),
        variables: common_variables(),
        power: change_power,
    };
    Manager::new(settings, listener)?.run()?;
    Ok(())
}

fn main() -> ExitCode {
    let options = match parse_options(env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    if options.is_help {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let filter = EnvFilter::try_from_env("RUNOME_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .without_time()
        .init();
    match run(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            error!(%error, "The login manager stopped");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_checked() {
        let parse = |line: &str| parse_options(line.split_whitespace().map(str::to_owned));
        assert_eq!(parse("--terminal 7").map(|options| options.terminal), Ok(7));
        for wrong in ["--terminal 0", "--terminal x", "--terminal", "--greeter", "--what"] {
            assert!(parse(wrong).is_err(), "{wrong} was accepted");
        }
    }

    #[test]
    fn the_keyboard_of_the_computer_is_used() {
        let file = "KEYMAP=de\nXKBLAYOUT=\"de\"\n XKBVARIANT=nodeadkeys\nXKBMODEL=\n";
        let expected = [("XKB_DEFAULT_LAYOUT", "de"), ("XKB_DEFAULT_VARIANT", "nodeadkeys")];
        let expected = expected.map(|(name, value)| (name.to_owned(), value.to_owned()));
        assert_eq!(keyboard_variables(file), expected);
    }

    /// Returns what a call gives when the other side answers with an error.
    fn refusal(name: &str) -> zbus::Error {
        let call = zbus::Message::method_call("/", "Suspend").build(&());
        let call = call.expect("the call is valid");
        let answer = zbus::Message::error(&call.header(), name).build(&("no",));
        answer.expect("the answer is valid").into()
    }

    #[test]
    fn a_computer_that_already_goes_to_sleep_did_what_was_asked() {
        assert!(is_in_progress(&refusal("org.freedesktop.login1.OperationInProgress")));
        assert!(!is_in_progress(&refusal(
            "org.freedesktop.login1.SleepVerbNotSupported"
        )));
    }
}
