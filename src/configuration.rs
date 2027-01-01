//! What the owner of the computer decided about logins, in the words that GDM uses.

use std::{fs, io, path::Path};

use rdm::messages::TimedLogin;
use tracing::warn;

use crate::keyfile::{is_on, section, text};

const DEFAULT_WAIT_SECONDS: u32 = 30;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Configuration {
    /// Who is logged in without a password when the computer starts.
    pub automatic_account: Option<String>,
    /// Who is logged in without a password when nobody uses the login screen for some time.
    pub timed_login: Option<TimedLogin>,
}

fn parse(file: &str) -> Configuration {
    let values = section(file, "daemon");
    let account = |switch: &str, name: &str| {
        let account = text(&values, name).filter(|_| is_on(&values, switch));
        account.map(str::to_owned)
    };
    let wait = text(&values, "TimedLoginDelay").and_then(|seconds| seconds.parse().ok());
    Configuration {
        automatic_account: account("AutomaticLoginEnable", "AutomaticLogin"),
        timed_login: account("TimedLoginEnable", "TimedLogin").map(|account| TimedLogin {
            account,
            seconds: wait.unwrap_or(DEFAULT_WAIT_SECONDS),
        }),
    }
}

/// Reads the configuration, where a missing file means that everybody needs a password.
pub fn load(file: &Path) -> Configuration {
    match fs::read_to_string(file) {
        Ok(text) => parse(&text),
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                warn!(%error, file = %file.display(), "The configuration cannot be read");
            }
            Configuration::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_without_a_password_needs_a_name_and_a_switch() {
        let file = "[daemon]\nAutomaticLoginEnable=true\nAutomaticLogin=amy\nTimedLoginEnable=false\nTimedLogin=amy\n";
        let configuration = parse(file);
        assert_eq!(configuration.automatic_account.as_deref(), Some("amy"));
        assert_eq!(configuration.timed_login, None);
        assert_eq!(parse("[daemon]\nAutomaticLoginEnable=true\n"), Configuration::default());
        assert_eq!(
            parse("[security]\nAutomaticLoginEnable=true\nAutomaticLogin=amy\n"),
            Configuration::default()
        );
    }

    #[test]
    fn a_timed_login_has_its_own_wait() {
        let seconds = |wait: &str| {
            let file = format!("[daemon]\nTimedLoginEnable=true\nTimedLogin=amy\n{wait}\n");
            parse(&file).timed_login.map(|login| login.seconds)
        };
        assert_eq!(seconds("TimedLoginDelay=5"), Some(5));
        assert_eq!(seconds("TimedLoginDelay=soon"), Some(DEFAULT_WAIT_SECONDS));
    }
}
