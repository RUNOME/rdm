//! Lets desktops ask for the login screen while they keep running, in the way that GDM offers it.

use std::{io, sync::mpsc::Sender, thread};

use tracing::{info, warn};
use zbus::{ObjectPath, connection::Builder, fdo};

use crate::manager::Event;

const NAME: &str = "org.gnome.DisplayManager";
const PATH: &str = "/org/gnome/DisplayManager/LocalDisplayFactory";
const DISPLAY_PATH: &str = "/org/gnome/DisplayManager/Displays/login";

struct LoginScreens {
    events: Sender<Event>,
}

#[zbus::interface(name = "org.gnome.DisplayManager.LocalDisplayFactory")]
impl LoginScreens {
    /// Shows the login screen beside the sessions that run.
    fn create_transient_display(&self) -> fdo::Result<ObjectPath<'static>> {
        self.events
            .send(Event::ScreenWanted)
            .map_err(|_| fdo::Error::Failed("the login manager is about to stop".to_owned()))?;
        Ok(ObjectPath::from_static_str_unchecked(DISPLAY_PATH))
    }
}

/// Serves desktops for as long as the login manager runs.
pub fn start(events: Sender<Event>) -> io::Result<()> {
    thread::Builder::new().name("switching".to_owned()).spawn(move || {
        let served = zbus::block_on(async {
            let bus = Builder::system()
                .serve_at(PATH, LoginScreens { events })
                .name(NAME)
                .build()
                .await?;
            info!("Desktops can ask for the login screen");
            bus.closed().await;
            zbus::Result::Ok(())
        });
        if let Err(error) = served {
            warn!(%error, "Desktops cannot ask for the login screen");
        }
    })?;
    Ok(())
}
