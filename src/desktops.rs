//! The desktops that are installed on this computer.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use rdm::messages::Desktop;
use tracing::warn;

const FOLDERS: [&str; 2] = ["/usr/local/share/wayland-sessions", "/usr/share/wayland-sessions"];
/// The desktop that is chosen unless the user takes another one.
const OWN_DESKTOP: &str = "runome";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub desktop: Desktop,
    pub command: String,
    /// Names for the programs of the session, separated by colons.
    pub names: String,
}

/// Reads one description of a desktop, or nothing if it is hidden or broken.
fn parse(id: &str, text: &str, has_program: impl Fn(&str) -> bool) -> Option<Installed> {
    let mut values = BTreeMap::new();
    let mut is_entry = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            is_entry = line == "[Desktop Entry]";
        } else if is_entry && let Some((key, value)) = line.split_once('=') {
            values.insert(key.trim(), value.trim());
        }
    }
    let is_set = |key: &str| values.get(key) == Some(&"true");
    let is_missing = values.get("TryExec").is_some_and(|program| !has_program(program));
    if is_set("Hidden") || is_set("NoDisplay") || is_missing {
        return None;
    }
    let names = values.get("DesktopNames").copied().unwrap_or_default();
    Some(Installed {
        desktop: Desktop {
            id: id.to_owned(),
            name: (*values.get("Name")?).to_owned(),
        },
        command: (*values.get("Exec")?).to_owned(),
        names: names
            .split(';')
            .filter(|name| !name.is_empty())
            .collect::<Vec<_>>()
            .join(":"),
    })
}

fn is_installed(program: &str) -> bool {
    const PROGRAM_FOLDERS: [&str; 2] = ["/usr/local/bin", "/usr/bin"];
    // An absolute program replaces the folder it is joined to.
    PROGRAM_FOLDERS
        .iter()
        .any(|folder| Path::new(folder).join(program).is_file())
}

fn files_in(folder: &str) -> Vec<PathBuf> {
    match fs::read_dir(folder) {
        Ok(entries) => entries.filter_map(|entry| Some(entry.ok()?.path())).collect(),
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                warn!(%error, folder, "The desktops cannot be listed");
            }
            Vec::new()
        }
    }
}

/// Lists the desktops with the own one first and the rest by name.
pub fn installed() -> Vec<Installed> {
    let mut found: BTreeMap<String, Installed> = BTreeMap::new();
    for file in FOLDERS.iter().flat_map(|folder| files_in(folder)) {
        let is_description = file.extension().is_some_and(|ending| ending == "desktop");
        let Some(id) = file
            .file_stem()
            .and_then(|name| name.to_str())
            .filter(|_| is_description)
        else {
            continue;
        };
        match fs::read_to_string(&file) {
            // The first folder counts when both know a desktop.
            Ok(text) if !found.contains_key(id) => {
                found.extend(parse(id, &text, is_installed).map(|desktop| (id.to_owned(), desktop)));
            }
            Ok(_) => {}
            Err(error) => warn!(%error, file = %file.display(), "A desktop cannot be read"),
        }
    }
    let mut desktops: Vec<Installed> = found.into_values().collect();
    desktops.sort_by_key(|installed| {
        let is_other = installed.desktop.id != OWN_DESKTOP;
        (is_other, installed.desktop.name.to_lowercase())
    });
    desktops
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENTRY: &str = "[Desktop Entry]\nName=RUNOME\nExec=runome-session --a b\nTryExec=runome-session\n\
                         DesktopNames=RUNOME;GNOME;\n[Other]\nName=Wrong\n";

    #[test]
    fn a_description_is_read() {
        let installed = parse("runome", ENTRY, |_| true).expect("the entry is whole");
        assert_eq!(installed.desktop.name, "RUNOME");
        assert_eq!(installed.command, "runome-session --a b");
        assert_eq!(installed.names, "RUNOME:GNOME");
    }

    #[test]
    fn desktops_that_cannot_start_are_left_out() {
        assert_eq!(parse("runome", ENTRY, |_| false), None);
        assert_eq!(
            parse("x", &format!("{ENTRY}[Desktop Entry]\nHidden=true\n"), |_| true),
            None
        );
        assert_eq!(parse("x", "[Desktop Entry]\nName=Only\n", |_| true), None);
    }
}
