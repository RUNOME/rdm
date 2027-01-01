//! Messages that are sent as one line of JSON each.

use std::{
    io::{self, BufRead, Read, Write},
    path::PathBuf,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use zeroize::{Zeroize, Zeroizing};

/// Where the login manager waits for the login screen.
pub const GREETER_SOCKET: &str = "/run/rdm/greeter.sock";
/// Room for a long password or the list of many accounts.
const MAX_LINE_BYTES: u64 = 256 * 1024;

/// Somebody who can log in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub name: String,
    /// The name people use, which is the account name without a better one.
    pub full_name: String,
    pub picture: Option<PathBuf>,
    /// Whether a desktop of this account runs already.
    pub is_logged_in: bool,
}

/// Somebody who is logged in without a password when nobody uses the login screen for some time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimedLogin {
    pub account: String,
    pub seconds: u32,
}

/// A desktop to log in to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Desktop {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PowerAction {
    Suspend,
    Restart,
    PowerOff,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToGreeter {
    /// The first message, with everything the user can choose.
    Choices {
        accounts: Vec<Account>,
        desktops: Vec<Desktop>,
        last_account: Option<String>,
        /// The desktop each account used last, as pairs of account and desktop.
        last_desktops: Vec<(String, String)>,
        timed_login: Option<TimedLogin>,
    },
    /// A question that needs an answer.
    Ask { text: String, is_secret: bool },
    /// Something to show that needs no answer.
    Tell(String),
    /// The login failed, so it starts over.
    Refused(String),
    /// The login worked, so the login screen has to close.
    Welcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromGreeter {
    Begin {
        account: String,
        desktop: String,
    },
    Answer(Zeroizing<String>),
    Cancel,
    /// Nobody used the login screen for as long as the timed login waits.
    TimeIsUp,
    Power(PowerAction),
}

/// What kind of session a process keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Class {
    /// The login screen, which needs no password.
    Greeter,
    User,
    /// Somebody the owner of the computer lets in without a password.
    Automatic,
}

/// What draws the windows of a desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayKind {
    Wayland,
    /// Needs an X server that is started first.
    X11,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPlan {
    pub class: Class,
    pub account: String,
    /// The number of the text console to use.
    pub terminal: u32,
    /// The command line of the desktop or login screen.
    pub command: String,
    pub display: DisplayKind,
    /// The names of the desktop for its programs, separated by colons.
    pub desktop_names: String,
    /// More variables for the programs of the session.
    pub variables: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToSession {
    Prepare(SessionPlan),
    Answer(Zeroizing<String>),
    /// Starts the desktop after the login was accepted.
    Open,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromSession {
    Ask { text: String, is_secret: bool },
    Tell(String),
    Refused(String),
    Accepted,
    Opened,
}

/// Sends one message and wipes the bytes afterwards, since they can hold a password.
pub fn send(to: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    let mut line = Zeroizing::new(serde_json::to_vec(message)?);
    line.push(b'\n');
    to.write_all(&line)?;
    to.flush()
}

/// Waits for the next message, or returns nothing at the end.
pub fn receive<T: DeserializeOwned>(from: &mut impl BufRead) -> io::Result<Option<T>> {
    let mut line = Vec::new();
    let result = from.take(MAX_LINE_BYTES).read_until(b'\n', &mut line);
    let message = match result {
        Ok(0) => Ok(None),
        Ok(_) if !line.ends_with(b"\n") => Err(io::Error::other("a message is too long or was cut off")),
        // The text of the error could repeat parts of the message.
        Ok(_) => serde_json::from_slice(&line)
            .map(Some)
            .map_err(|_| io::Error::other("a message cannot be understood")),
        Err(error) => Err(error),
    };
    line.zeroize();
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_arrive_as_they_were_sent() {
        let sent = [
            FromGreeter::Answer(Zeroizing::new("two\nlines \"and\" ünicode".to_owned())),
            FromGreeter::Cancel,
        ];
        let mut bytes = Vec::new();
        for message in &sent {
            send(&mut bytes, message).expect("memory takes everything");
        }
        let mut from = bytes.as_slice();
        for message in sent {
            assert_eq!(receive(&mut from).expect("the message is whole"), Some(message));
        }
        assert_eq!(receive::<FromGreeter>(&mut from).expect("the end is clean"), None);
    }

    #[test]
    fn broken_messages_are_refused_without_repeating_them() {
        for text in ["{\"Answer\":\"secret", "{\"Answer\":[\"secret\"]}\n"] {
            let error = receive::<FromGreeter>(&mut text.as_bytes()).expect_err("the message is broken");
            assert!(!error.to_string().contains("secret"));
        }
    }
}
