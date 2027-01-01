//! What the login manager asks the system to do, through the service that keeps track of logins.

use std::{fs, time::Duration};

use rdm::messages::PowerAction;
use serde::Serialize;
use zbus::{OwnedObjectPath, Type, connection::Builder};

const LOGINS: &str = "org.freedesktop.login1";
const LOGINS_PATH: &str = "/org/freedesktop/login1";
const SEAT_PATH: &str = "/org/freedesktop/login1/seat/seat0";
/// Names the text console that is in view.
const SHOWN_TERMINAL_FILE: &str = "/sys/class/tty/tty0/active";
/// The login screen waits for the answers, so they must not take forever.
const PATIENCE: Duration = Duration::from_secs(10);

/// The system around the login manager, which tests replace.
pub trait Computer {
    fn change_power(&self, action: PowerAction) -> Result<(), String>;
    /// Brings a text console to the front.
    fn show_terminal(&self, number: u32) -> Result<(), String>;
    /// Returns the text console that is in view.
    fn shown_terminal(&self) -> Option<u32>;
    /// Opens the lock screen of the session that a process belongs to.
    fn unlock_session(&self, process: u32) -> Result<(), String>;
}

pub struct System;

/// Asks the service that keeps track of logins for something.
async fn ask(
    path: &str,
    interface: &str,
    method: &str,
    details: &(impl Serialize + Type),
) -> zbus::Result<zbus::Message> {
    let bus = Builder::system().method_timeout(PATIENCE).build().await?;
    bus.call_method(Some(LOGINS), path, Some(interface), method, details)
        .await
}

/// Returns whether the computer already does what it was asked for, such as after closing the lid.
fn is_in_progress(error: &zbus::Error) -> bool {
    const IN_PROGRESS: &str = "org.freedesktop.login1.OperationInProgress";
    matches!(error, zbus::Error::MethodError(name, ..) if name.as_str() == IN_PROGRESS)
}

fn terminal_number(name: &str) -> Option<u32> {
    name.trim().strip_prefix("tty")?.parse().ok()
}

impl Computer for System {
    fn change_power(&self, action: PowerAction) -> Result<(), String> {
        const IS_INTERACTIVE: bool = false;
        let method = match action {
            PowerAction::Suspend => "Suspend",
            PowerAction::Restart => "Reboot",
            PowerAction::PowerOff => "PowerOff",
        };
        let asked = zbus::block_on(ask(
            LOGINS_PATH,
            "org.freedesktop.login1.Manager",
            method,
            &IS_INTERACTIVE,
        ));
        match asked {
            Err(error) if !is_in_progress(&error) => Err(error.to_string()),
            _ => Ok(()),
        }
    }

    fn show_terminal(&self, number: u32) -> Result<(), String> {
        let asked = zbus::block_on(ask(SEAT_PATH, "org.freedesktop.login1.Seat", "SwitchTo", &number));
        asked.map(drop).map_err(|error| error.to_string())
    }

    fn shown_terminal(&self) -> Option<u32> {
        terminal_number(&fs::read_to_string(SHOWN_TERMINAL_FILE).ok()?)
    }

    fn unlock_session(&self, process: u32) -> Result<(), String> {
        let unlock = async {
            let manager = "org.freedesktop.login1.Manager";
            let found = ask(LOGINS_PATH, manager, "GetSessionByPID", &process).await?;
            let session: OwnedObjectPath = found.body().deserialize()?;
            ask(session.as_str(), "org.freedesktop.login1.Session", "Unlock", &()).await
        };
        zbus::block_on(unlock).map(drop).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn the_console_in_view_is_read_from_its_name() {
        assert_eq!(terminal_number("tty12\n"), Some(12));
        assert_eq!(terminal_number("ttyS0\n"), None);
    }
}
