//! The desktops that are installed on this computer.

use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
};

use rdm::messages::{Desktop, DisplayKind};
use tracing::warn;

use crate::keyfile::{is_on, section};

/// Where the descriptions are among the shared data.
const FOLDERS: [(DisplayKind, &str); 2] = [
    (DisplayKind::Wayland, "wayland-sessions"),
    (DisplayKind::X11, "xsessions"),
];
const USUAL_DATA_FOLDERS: &str = "/usr/local/share:/usr/share";
const USUAL_PROGRAM_FOLDERS: &str = "/usr/local/bin:/usr/bin";
/// Draws the windows of desktops for X11.
const X_SERVER: &str = "Xorg";
/// The desktop that is chosen unless the user takes another one.
const OWN_DESKTOP: &str = "runome";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub desktop: Desktop,
    pub command: String,
    pub display: DisplayKind,
    /// Names for the programs of the session, separated by colons.
    pub names: String,
}

/// Reads one description of a desktop, or nothing if it is hidden or broken.
fn parse(id: &str, display: DisplayKind, text: &str, has_program: impl Fn(&str) -> bool) -> Option<Installed> {
    let values = section(text, "Desktop Entry");
    let is_missing = values.get("TryExec").is_some_and(|program| !has_program(program));
    if is_on(&values, "Hidden") || is_on(&values, "NoDisplay") || is_missing {
        return None;
    }
    let names = values.get("DesktopNames").copied().unwrap_or_default();
    let name = *values.get("Name")?;
    let is_marked = display == DisplayKind::Wayland || name.contains("X11") || name.contains("Xorg");
    Some(Installed {
        desktop: Desktop {
            id: id.to_owned(),
            name: if is_marked {
                name.to_owned()
            } else {
                format!("{name} (X11)")
            },
        },
        display,
        command: (*values.get("Exec")?).to_owned(),
        names: names
            .split(';')
            .filter(|name| !name.is_empty())
            .collect::<Vec<_>>()
            .join(":"),
    })
}

/// Returns the folders in a variable, or the usual ones if the system does not name any.
fn folders(variable: &str, usual: &str) -> Vec<PathBuf> {
    let named = env::var_os(variable).filter(|folders| !folders.is_empty());
    env::split_paths(&named.unwrap_or_else(|| usual.into())).collect()
}

fn is_installed(program: &str) -> bool {
    // An absolute program replaces the folder it is joined to.
    folders("PATH", USUAL_PROGRAM_FOLDERS)
        .into_iter()
        .chain(env::split_paths(USUAL_PROGRAM_FOLDERS))
        .any(|folder| folder.join(program).is_file())
}

fn files_in(folder: &Path) -> Vec<PathBuf> {
    match fs::read_dir(folder) {
        Ok(entries) => entries.filter_map(|entry| Some(entry.ok()?.path())).collect(),
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                warn!(%error, folder = %folder.display(), "The desktops cannot be listed");
            }
            Vec::new()
        }
    }
}

/// Lists the desktops with the own one first and the rest by name.
pub fn installed() -> Vec<Installed> {
    let mut found: BTreeMap<String, Installed> = BTreeMap::new();
    let has_x_server = is_installed(X_SERVER);
    let shared = folders("XDG_DATA_DIRS", USUAL_DATA_FOLDERS);
    let usable = FOLDERS
        .iter()
        .filter(|(display, _)| has_x_server || *display == DisplayKind::Wayland);
    let places = usable.flat_map(|(display, name)| shared.iter().map(move |folder| (*display, folder.join(name))));
    let files = places.flat_map(|(display, folder)| files_in(&folder).into_iter().map(move |file| (display, file)));
    for (display, file) in files {
        let is_description = file.extension().is_some_and(|ending| ending == "desktop");
        let Some(id) = file
            .file_stem()
            .and_then(|name| name.to_str())
            .filter(|_| is_description)
        else {
            continue;
        };
        // Some desktops have the same name in both kinds.
        let id = match display {
            DisplayKind::Wayland => id.to_owned(),
            DisplayKind::X11 => format!("{id}-x11"),
        };
        match fs::read_to_string(&file) {
            // The first folder counts when both know a desktop.
            Ok(text) if !found.contains_key(&id) => {
                found.extend(parse(&id, display, &text, is_installed).map(|desktop| (id, desktop)));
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
        let installed = parse("runome", DisplayKind::Wayland, ENTRY, |_| true).expect("the entry is whole");
        assert_eq!(installed.desktop.name, "RUNOME");
        assert_eq!(installed.command, "runome-session --a b");
        assert_eq!(installed.names, "RUNOME:GNOME");
    }

    #[test]
    fn the_usual_folders_count_when_the_system_names_none() {
        let usual = [PathBuf::from("/usr/local/share"), PathBuf::from("/usr/share")];
        assert_eq!(folders("RDM_TEST_NOT_SET", USUAL_DATA_FOLDERS), usual);
        assert!(is_installed("sh"));
        assert!(!is_installed("no-such-program"));
    }

    #[test]
    fn desktops_for_x11_say_so_once() {
        let name = |text: &str| parse("x", DisplayKind::X11, text, |_| true).map(|installed| installed.desktop.name);
        assert_eq!(name("[Desktop Entry]\nName=i3\nExec=i3\n").as_deref(), Some("i3 (X11)"));
        let marked = "[Desktop Entry]\nName=Plasma (X11)\nExec=x\n";
        assert_eq!(name(marked).as_deref(), Some("Plasma (X11)"));
    }

    #[test]
    fn desktops_that_cannot_start_are_left_out() {
        assert_eq!(parse("runome", DisplayKind::Wayland, ENTRY, |_| false), None);
        assert_eq!(
            parse(
                "x",
                DisplayKind::Wayland,
                &format!("{ENTRY}[Desktop Entry]\nHidden=true\n"),
                |_| true
            ),
            None
        );
        assert_eq!(
            parse("x", DisplayKind::Wayland, "[Desktop Entry]\nName=Only\n", |_| true),
            None
        );
    }
}
