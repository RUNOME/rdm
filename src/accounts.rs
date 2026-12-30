//! The people who can log in and what they chose last.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use rdm::messages::Account;
use serde::{Deserialize, Serialize};
use tracing::warn;

const ACCOUNTS_FILE: &str = "/etc/passwd";
const LIMITS_FILE: &str = "/etc/login.defs";
/// The numbers of people's accounts where the computer does not say otherwise.
const DEFAULT_NUMBERS: (u32, u32) = (1000, 60000);
/// Shells of accounts that belong to services.
const CLOSED_SHELLS: [&str; 2] = ["nologin", "false"];

/// Returns the lowest and highest number of accounts for people.
fn number_range(limits: &str) -> (u32, u32) {
    let limit = |name: &str| {
        limits.lines().find_map(|line| {
            let mut words = line.split_whitespace();
            (words.next()? == name).then(|| words.next()?.parse().ok())?
        })
    };
    let (lowest, highest) = DEFAULT_NUMBERS;
    (limit("UID_MIN").unwrap_or(lowest), limit("UID_MAX").unwrap_or(highest))
}

fn parse(accounts: &str, (lowest, highest): (u32, u32)) -> Vec<Account> {
    let account = |line: &str| {
        let fields: Vec<&str> = line.split(':').collect();
        let [name, _, number, _, details, _, shell] = fields[..] else {
            return None;
        };
        let number: u32 = number.parse().ok()?;
        let is_closed = shell
            .rsplit('/')
            .next()
            .is_some_and(|shell| CLOSED_SHELLS.contains(&shell));
        if is_closed || !(lowest..=highest).contains(&number) {
            return None;
        }
        let full_name = details.split(',').next().unwrap_or_default().trim();
        Some(Account {
            name: name.to_owned(),
            full_name: if full_name.is_empty() { name } else { full_name }.to_owned(),
        })
    };
    let mut accounts: Vec<Account> = accounts.lines().filter_map(account).collect();
    accounts.sort_by_key(|account| account.full_name.to_lowercase());
    accounts
}

/// Lists the accounts of this computer, where accounts from a network are left out.
pub fn list() -> Vec<Account> {
    let limits = fs::read_to_string(LIMITS_FILE).unwrap_or_default();
    match fs::read_to_string(ACCOUNTS_FILE) {
        Ok(accounts) => parse(&accounts, number_range(&limits)),
        Err(error) => {
            warn!(%error, "The accounts cannot be listed, so names have to be typed");
            Vec::new()
        }
    }
}

/// What was chosen at earlier logins.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Memory {
    pub last_account: Option<String>,
    /// The desktop each account used last.
    pub desktops: BTreeMap<String, String>,
}

impl Memory {
    pub fn load(file: &Path) -> Self {
        match fs::read(file) {
            Ok(text) => serde_json::from_slice(&text).unwrap_or_else(|error| {
                warn!(%error, "The last choices cannot be read, so they start over");
                Self::default()
            }),
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    warn!(%error, "The last choices cannot be read");
                }
                Self::default()
            }
        }
    }

    pub fn remember(&mut self, account: &str, desktop: &str) {
        self.last_account = Some(account.to_owned());
        self.desktops.insert(account.to_owned(), desktop.to_owned());
    }

    /// Writes a new file first, so that a power cut leaves the old one or the new one.
    pub fn save(&self, file: &Path) -> io::Result<()> {
        let mut new_name = file.as_os_str().to_owned();
        new_name.push(".new");
        let new_file = PathBuf::from(new_name);
        fs::write(&new_file, serde_json::to_vec(self)?)?;
        fs::File::open(&new_file)?.sync_all()?;
        fs::rename(new_file, file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_people_are_listed() {
        let text = "root:x:0:0::/root:/bin/bash\nzoe:x:1001:1001:Zoe Z,Room 1,,:/home/zoe:/bin/bash\n\
                    amy:x:1000:1000::/home/amy:/usr/bin/fish\nweb:x:1002:1002::/srv:/usr/bin/nologin\nbroken\n\
                    nobody:x:65534:65534::/:/bin/sh\n";
        let accounts = parse(text, number_range("# UID_MIN 5\nUID_MIN\t\t 1000\nUID_MAX 60000\n"));
        let names: Vec<_> = accounts.iter().map(|account| account.full_name.as_str()).collect();
        assert_eq!(names, ["amy", "Zoe Z"]);
    }

    #[test]
    fn choices_are_kept() {
        let file = std::env::temp_dir().join(format!("rdm-memory-{}", std::process::id()));
        let mut memory = Memory::load(&file);
        assert_eq!(memory, Memory::default());
        memory.remember("amy", "runome");
        memory.save(&file).expect("the folder for temporary files is writable");
        assert_eq!(Memory::load(&file), memory);
        fs::write(&file, "{").expect("the file is ours");
        assert_eq!(Memory::load(&file), Memory::default());
        fs::remove_file(file).expect("the file is ours");
    }
}
