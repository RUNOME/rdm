//! Runs a desktop that needs an X server, as the user and only as long as both live.

use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{Sender, channel},
    thread,
    time::{Duration, Instant},
};

use nix::sys::signal::{SigSet, Signal as Caught};
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process, waitid};
use tracing::warn;

const SERVER: &str = "Xorg";
/// Shares the display with programs that the system starts for the user.
const ENVIRONMENT_PROGRAM: &str = "dbus-update-activation-environment";
const KEY_NAME: &[u8] = b"MIT-MAGIC-COOKIE-1";
const KEY_BYTES: usize = 16;
/// Says that a key fits every computer and display.
const ANY_HOST: u16 = 0xFFFF;
/// How long a program may take to end before it is stopped by force.
const END_TIME: Duration = Duration::from_secs(4);
const LOOK_INTERVAL: Duration = Duration::from_millis(50);

/// What ends a session.
enum Ended {
    Desktop,
    Server,
    /// The login manager wants the session to end.
    Asked,
}

/// Returns the content of a key file, where each text has its length in front.
fn key_file(key: &[u8; KEY_BYTES]) -> Vec<u8> {
    let mut content = ANY_HOST.to_be_bytes().to_vec();
    // The address and the number of the display stay empty and fit all.
    for part in [&[][..], &[], KEY_NAME, key] {
        content.extend(u16::try_from(part.len()).unwrap_or_default().to_be_bytes());
        content.extend(part);
    }
    content
}

/// Writes a new key that only the user can read, without which nobody can use the display.
fn write_key(folder: &Path) -> io::Result<PathBuf> {
    let mut key = [0; KEY_BYTES];
    File::open("/dev/urandom")?.read_exact(&mut key)?;
    let file = folder.join("rdm-xauthority");
    match fs::remove_file(&file) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut opened = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&file)?;
    opened.write_all(&key_file(&key))?;
    Ok(file)
}

/// Asks a program to end and stops it by force if it does not.
fn end(child: &mut Child, name: &str) -> io::Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    kill_process(Pid::from_child(child), Signal::TERM)?;
    let start = Instant::now();
    while start.elapsed() < END_TIME {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        thread::sleep(LOOK_INTERVAL);
    }
    warn!(name, "A program did not end in time and is stopped");
    child.kill()?;
    child.wait().map(drop)
}

/// Reports the end of a program and leaves its result for whoever started it.
fn report_end(child: &Child, ended: &Sender<Ended>, event: Ended) {
    let (pid, ended) = (Pid::from_child(child), ended.clone());
    thread::spawn(move || {
        if let Err(error) = waitid(WaitId::Pid(pid), WaitIdOptions::EXITED | WaitIdOptions::NOWAIT) {
            warn!(%error, "The end of a program was not seen");
        }
        // Nobody listens any more when something else ended first.
        ended.send(event).unwrap_or_default();
    });
}

/// Waits until the desktop or its display ends, or until somebody asks for the end.
fn follow(server: &Child, desktop: &mut Child, signals: SigSet) -> io::Result<bool> {
    let (sender, ended) = channel();
    report_end(server, &sender, Ended::Server);
    report_end(desktop, &sender, Ended::Desktop);
    thread::spawn(move || {
        if let Err(error) = signals.wait() {
            warn!(%error, "The end of the session cannot be asked for");
            return;
        }
        // Nobody listens any more when something else ended first.
        sender.send(Ended::Asked).unwrap_or_default();
    });
    match ended.recv().map_err(io::Error::other)? {
        Ended::Desktop => Ok(desktop.wait()?.success()),
        Ended::Asked => Ok(true),
        Ended::Server => {
            warn!("The X server ended before the desktop");
            Ok(false)
        }
    }
}

fn with_display(server: &mut Child, key: &Path, desktop: &mut Command, signals: SigSet) -> io::Result<bool> {
    let output = server
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("the X server is silent"))?;
    let mut number = String::new();
    // A server that fails closes its output, which leaves the number empty.
    BufReader::new(output).read_line(&mut number)?;
    let number = number.trim();
    if number.is_empty() {
        return Err(io::Error::other("the X server did not start"));
    }
    let display = format!(":{number}");
    let shared = Command::new(ENVIRONMENT_PROGRAM)
        .args(["--systemd", "DISPLAY", "XAUTHORITY"])
        .env("DISPLAY", &display)
        .env("XAUTHORITY", key)
        .status();
    if !shared.as_ref().is_ok_and(|status| status.success()) {
        warn!(?shared, "Programs of the system do not know the display");
    }
    let mut desktop = desktop.env("DISPLAY", &display).env("XAUTHORITY", key).spawn()?;
    let result = follow(server, &mut desktop, signals);
    end(&mut desktop, "desktop")?;
    result
}

/// Runs a desktop on a server and returns whether it ended well.
fn run_on(server: &mut Command, desktop: &mut Command, folder: &Path) -> io::Result<bool> {
    let mut signals = SigSet::empty();
    for signal in [Caught::SIGTERM, Caught::SIGHUP, Caught::SIGINT] {
        signals.add(signal);
    }
    // New programs start without this, so only the thread that waits gets the signals.
    signals.thread_block()?;
    let key = write_key(folder)?;
    let mut server = server
        .args(["-displayfd", "1", "-nolisten", "tcp", "-noreset", "-auth"])
        .arg(&key)
        .stdout(Stdio::piped())
        .spawn()?;
    let result = with_display(&mut server, &key, desktop, signals);
    end(&mut server, "X server")?;
    fs::remove_file(&key)?;
    result
}

/// Runs a desktop on a display of its own at a text console.
pub fn run(terminal: &str, words: &[&str]) -> io::Result<bool> {
    let missing = |text: &str| io::Error::new(io::ErrorKind::NotFound, text.to_owned());
    let folder = env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| missing("the session has no folder for its files"))?;
    let (program, arguments) = words.split_first().ok_or_else(|| missing("there is no command"))?;
    let mut server = Command::new(SERVER);
    server.args([
        &format!("vt{terminal}"),
        "-keeptty",
        "-novtswitch",
        "-background",
        "none",
    ]);
    // The server keeps the text console as its input, without which its wrapper refuses to start.
    let mut desktop = Command::new(program);
    desktop.args(arguments).stdin(Stdio::null());
    run_on(&mut server, &mut desktop, Path::new(&folder))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_fits_every_display() {
        let content = key_file(&[7; KEY_BYTES]);
        assert_eq!(content[..6], [0xFF, 0xFF, 0, 0, 0, 0]);
        assert_eq!(content[6..8], [0, 18]);
        assert_eq!(content[8..26], *KEY_NAME);
        assert_eq!(content[26..], [&[0, 16][..], &[7; KEY_BYTES]].concat());
    }

    /// Starts nothing where the server without a screen is not installed.
    fn run_hidden(script: &str) -> Option<io::Result<bool>> {
        const HIDDEN_SERVER: &str = "/usr/bin/Xvfb";
        if !Path::new(HIDDEN_SERVER).is_file() {
            eprintln!("{HIDDEN_SERVER} is missing, so this was not tested");
            return None;
        }
        let name = format!("rdm-x11-{}-{}", std::process::id(), script.len());
        let folder = env::temp_dir().join(name);
        fs::create_dir(&folder).expect("the folder is new");
        let result = run_on(
            &mut Command::new(HIDDEN_SERVER),
            Command::new("sh").args(["-c", script]),
            &folder,
        );
        fs::remove_dir(&folder).expect("the key is gone, so the folder is empty");
        Some(result)
    }

    #[test]
    fn a_desktop_gets_a_display_and_its_key() {
        let script = "test -n \"$DISPLAY\" && test -s \"$XAUTHORITY\" && test \"$(stat -c %a \"$XAUTHORITY\")\" = 600";
        if let Some(result) = run_hidden(script) {
            assert!(result.expect("the server starts"));
        }
    }

    #[test]
    fn a_failed_desktop_is_reported() {
        if let Some(result) = run_hidden("exit 3") {
            assert!(!result.expect("the server starts"));
        }
    }

    #[test]
    fn a_server_that_fails_is_an_error() {
        let folder = env::temp_dir().join(format!("rdm-x11-none-{}", std::process::id()));
        fs::create_dir(&folder).expect("the folder is new");
        let result = run_on(&mut Command::new("false"), &mut Command::new("true"), &folder);
        assert!(result.is_err());
        fs::remove_dir(&folder).expect("the key is gone, so the folder is empty");
    }
}
