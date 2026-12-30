//! Shows the login screen, logs people in and starts over after they leave.

use std::{
    io::{self, BufReader},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    sync::mpsc::{Receiver, Sender, channel},
    thread,
    time::{Duration, Instant},
};

use rdm::messages::{
    Class, DisplayKind, FromGreeter, FromSession, PowerAction, SessionPlan, ToGreeter, ToSession, receive, send,
};
use rustix::net::sockopt::socket_peercred;
use tracing::{info, warn};

use crate::{
    accounts::{self, Memory},
    desktops::{self, Installed},
    worker::Worker,
};

/// How long the login screen may take to give the screen back.
const GREETER_PATIENCE: Duration = Duration::from_secs(5);
/// Longer than a session itself waits for its desktop.
const SESSION_PATIENCE: Duration = Duration::from_secs(25);
/// A login screen that ends sooner has not worked.
const SHORT_LIFE: Duration = Duration::from_secs(10);
const MAX_SHORT_LIVES: u32 = 3;
const MAX_NAME_BYTES: usize = 256;

pub enum Event {
    Session(u64, FromSession),
    SessionEnded(u64),
    GreeterCame(UnixStream),
    /// What a login screen sent, with the number of its connection.
    Greeter(u64, FromGreeter),
    GreeterLeft(u64),
}

pub struct Settings {
    pub session_program: PathBuf,
    pub greeter_account: String,
    pub greeter_uid: u32,
    pub greeter_command: String,
    pub terminal: u32,
    pub memory_file: PathBuf,
    /// Variables for the login screen and all desktops, such as the language.
    pub variables: Vec<(String, String)>,
    pub power: fn(PowerAction) -> Result<(), String>,
}

/// A login that is under way.
struct Login {
    worker: Worker,
    account: String,
    desktop: Installed,
    is_accepted: bool,
}

struct Greeter {
    /// The number of the connection.
    id: u64,
    stream: UnixStream,
}

pub struct Manager {
    settings: Settings,
    memory: Memory,
    desktops: Vec<Installed>,
    events: Sender<Event>,
    received: Receiver<Event>,
    last_id: u64,
    greeter: Option<Greeter>,
    login: Option<Login>,
}

/// Reports every login screen that connects.
fn listen(listener: UnixListener, greeter_uid: u32, events: Sender<Event>) -> io::Result<()> {
    thread::Builder::new().name("greeters".to_owned()).spawn(move || {
        for stream in listener.incoming() {
            let checked = stream.and_then(|stream| Ok((socket_peercred(&stream)?, stream)));
            match checked {
                Ok((peer, stream)) if peer.uid.as_raw() == greeter_uid => {
                    if events.send(Event::GreeterCame(stream)).is_err() {
                        break;
                    }
                }
                Ok((peer, _)) => warn!(uid = peer.uid.as_raw(), "Another account tried to be the login screen"),
                Err(error) => warn!(%error, "A login screen could not connect"),
            }
        }
    })?;
    Ok(())
}

impl Manager {
    pub fn new(settings: Settings, listener: UnixListener) -> io::Result<Self> {
        let (events, received) = channel();
        listen(listener, settings.greeter_uid, events.clone())?;
        Ok(Self {
            memory: Memory::load(&settings.memory_file),
            settings,
            desktops: Vec::new(),
            events,
            received,
            last_id: 0,
            greeter: None,
            login: None,
        })
    }

    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    fn start_session(&mut self, plan: SessionPlan) -> io::Result<Worker> {
        let id = self.next_id();
        Worker::start(&self.settings.session_program, id, plan, self.events.clone())
    }

    /// Shows login screens and desktops in turn until the login screen does not work.
    pub fn run(&mut self) -> Result<(), String> {
        let mut short_lives = 0;
        loop {
            let started = Instant::now();
            match self.welcome() {
                Ok(Some(login)) => {
                    short_lives = 0;
                    self.keep_session(login);
                }
                Ok(None) if started.elapsed() > SHORT_LIFE => short_lives = 0,
                Ok(None) => short_lives += 1,
                Err(error) => return Err(format!("could not start the login screen: {error}")),
            }
            if short_lives >= MAX_SHORT_LIVES {
                return Err("the login screen stops again and again".to_owned());
            }
        }
    }

    /// Shows the login screen and returns the login that was accepted, or nothing if the screen ended.
    fn welcome(&mut self) -> io::Result<Option<Login>> {
        self.desktops = desktops::installed();
        let mut screen = self.start_session(SessionPlan {
            class: Class::Greeter,
            account: self.settings.greeter_account.clone(),
            terminal: self.settings.terminal,
            command: self.settings.greeter_command.clone(),
            display: DisplayKind::Wayland,
            desktop_names: "RUNOME:GNOME".to_owned(),
            variables: self.settings.variables.clone(),
        })?;
        let mut is_over = false;
        while !is_over && !self.login.as_ref().is_some_and(|login| login.is_accepted) {
            let Ok(event) = self.received.recv() else {
                break;
            };
            match event {
                Event::Session(id, FromSession::Accepted) if id == screen.id() => screen.send(&ToSession::Open),
                Event::Session(id, _) if id == screen.id() => info!("The login screen starts"),
                Event::SessionEnded(id) if id == screen.id() => is_over = true,
                other => self.react(other),
            }
        }
        // The login screen leaves by itself after the welcome, which looks better than being stopped.
        let login = self.login.take();
        self.greeter = None;
        screen.finish(GREETER_PATIENCE);
        match login {
            Some(login) if login.is_accepted => Ok(Some(login)),
            Some(login) => {
                login.worker.finish(GREETER_PATIENCE);
                Ok(None)
            }
            None => Ok(None),
        }
    }

    fn tell_greeter(&mut self, message: &ToGreeter) {
        if let Some(greeter) = &mut self.greeter
            && let Err(error) = send(&mut greeter.stream, message)
        {
            warn!(%error, "The login screen does not listen any more");
            self.greeter = None;
        }
    }

    fn react(&mut self, event: Event) {
        match event {
            Event::GreeterCame(stream) => {
                if let Err(error) = self.greet(stream) {
                    warn!(%error, "A login screen could not be followed");
                }
            }
            Event::Greeter(id, message) if self.greeter.as_ref().is_some_and(|greeter| greeter.id == id) => {
                self.answer_greeter(message);
            }
            Event::GreeterLeft(id) if self.greeter.as_ref().is_some_and(|greeter| greeter.id == id) => {
                self.greeter = None;
                self.cancel();
            }
            Event::Session(id, message) if self.login.as_ref().is_some_and(|login| login.worker.id() == id) => {
                self.follow_login(message);
            }
            Event::SessionEnded(id) if self.login.as_ref().is_some_and(|login| login.worker.id() == id) => {
                self.cancel();
                self.tell_greeter(&ToGreeter::Refused("The login stopped. Try again.".to_owned()));
            }
            // These belong to a process or connection that is gone already.
            Event::Greeter(..) | Event::GreeterLeft(_) | Event::Session(..) | Event::SessionEnded(_) => {}
        }
    }

    /// Follows a new login screen and tells it what can be chosen.
    fn greet(&mut self, stream: UnixStream) -> io::Result<()> {
        // The next login screen replaces the last one, whose login ends with it.
        self.cancel();
        let id = self.next_id();
        let mut from = BufReader::new(stream.try_clone()?);
        let events = self.events.clone();
        thread::Builder::new().name("greeter".to_owned()).spawn(move || {
            loop {
                let message = receive::<FromGreeter>(&mut from).unwrap_or_else(|error| {
                    // A login screen that ends early may leave messages unread.
                    if error.kind() != io::ErrorKind::ConnectionReset {
                        warn!(%error, "The login screen cannot be understood");
                    }
                    None
                });
                let is_last = message.is_none();
                let event = message.map_or(Event::GreeterLeft(id), |message| Event::Greeter(id, message));
                if events.send(event).is_err() || is_last {
                    break;
                }
            }
        })?;
        self.greeter = Some(Greeter { id, stream });
        let desktops = self.desktops.iter().map(|installed| installed.desktop.clone());
        let last_desktops = self.memory.desktops.iter();
        let choices = ToGreeter::Choices {
            accounts: accounts::list(),
            desktops: desktops.collect(),
            last_account: self.memory.last_account.clone(),
            last_desktops: last_desktops
                .map(|(account, desktop)| (account.clone(), desktop.clone()))
                .collect(),
        };
        self.tell_greeter(&choices);
        Ok(())
    }

    fn answer_greeter(&mut self, message: FromGreeter) {
        match message {
            FromGreeter::Begin { account, desktop } => {
                self.cancel();
                if let Err(reason) = self.begin(account, &desktop) {
                    self.tell_greeter(&ToGreeter::Refused(reason));
                }
            }
            FromGreeter::Answer(answer) => {
                if let Some(login) = &mut self.login {
                    login.worker.send(&ToSession::Answer(answer));
                }
            }
            FromGreeter::Cancel => self.cancel(),
            FromGreeter::Power(action) => {
                if let Err(error) = (self.settings.power)(action) {
                    warn!(%error, ?action, "The computer did not react");
                    self.tell_greeter(&ToGreeter::Tell("That is not possible right now.".to_owned()));
                }
            }
        }
    }

    fn begin(&mut self, account: String, desktop: &str) -> Result<(), String> {
        let is_name = !account.is_empty() && account.len() <= MAX_NAME_BYTES && !account.contains(char::is_control);
        if !is_name {
            return Err("Enter the name of an account.".to_owned());
        }
        let known = self.desktops.iter().find(|installed| installed.desktop.id == desktop);
        let Some(desktop) = known.cloned() else {
            return Err("Choose a desktop that is installed.".to_owned());
        };
        let plan = SessionPlan {
            class: Class::User,
            account: account.clone(),
            terminal: self.settings.terminal,
            command: desktop.command.clone(),
            display: desktop.display,
            desktop_names: desktop.names.clone(),
            variables: self.settings.variables.clone(),
        };
        let worker = self.start_session(plan).map_err(|error| {
            warn!(%error, "A login could not start");
            "The login could not start. The system log says why.".to_owned()
        })?;
        self.login = Some(Login {
            worker,
            account,
            desktop,
            is_accepted: false,
        });
        Ok(())
    }

    fn follow_login(&mut self, message: FromSession) {
        match message {
            FromSession::Ask { text, is_secret } => self.tell_greeter(&ToGreeter::Ask { text, is_secret }),
            FromSession::Tell(text) => self.tell_greeter(&ToGreeter::Tell(text)),
            FromSession::Refused(text) => {
                self.cancel();
                self.tell_greeter(&ToGreeter::Refused(text));
            }
            FromSession::Accepted => {
                if let Some(login) = &mut self.login {
                    login.is_accepted = true;
                }
                self.tell_greeter(&ToGreeter::Welcome);
            }
            FromSession::Opened => {}
        }
    }

    /// Gives up the login that is under way.
    fn cancel(&mut self) {
        if let Some(login) = self.login.take() {
            // A login rule can take its time, so another thread waits for it.
            let waiting = thread::Builder::new()
                .name("cancelled login".to_owned())
                .spawn(move || login.worker.finish(GREETER_PATIENCE));
            if let Err(error) = waiting {
                warn!(%error, "Nobody waits for a cancelled login");
            }
        }
    }

    /// Opens the desktop and waits until the user leaves it.
    fn keep_session(&mut self, mut login: Login) {
        self.memory.remember(&login.account, &login.desktop.desktop.id);
        if let Err(error) = self.memory.save(&self.settings.memory_file) {
            warn!(%error, "The next login screen does not know the last choice");
        }
        info!(desktop = login.desktop.desktop.id, "A desktop starts");
        let id = login.worker.id();
        login.worker.send(&ToSession::Open);
        while let Ok(event) = self.received.recv() {
            if matches!(event, Event::SessionEnded(ended) if ended == id) {
                break;
            }
        }
        let is_success = login.worker.finish(SESSION_PATIENCE);
        info!(is_success, "A desktop ended");
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    use rdm::messages::Desktop;
    use zeroize::Zeroizing;

    use super::*;

    /// Stands in for the program that logs in, where the only right answer is "open".
    const FAKE_SESSION: &str = r#"#!/bin/sh
read -r plan
case "$plan" in *'"class":"Greeter"'*) echo '"Accepted"'; read -r open; echo '"Opened"'; read -r gone; exit 0;; esac
echo '{"Ask":{"text":"Password","is_secret":true}}'
read -r answer
[ "$answer" = '{"Answer":"open"}' ] || { echo '{"Refused":"No"}'; exit 1; }
echo '"Accepted"'
read -r open && echo '"Opened"' && echo "$plan" > "$0.opened"
"#;

    struct Rig {
        folder: PathBuf,
        manager: Manager,
    }

    fn rig(name: &str) -> Rig {
        let folder = std::env::temp_dir().join(format!("rdm-{name}-{}", std::process::id()));
        fs::create_dir_all(&folder).expect("the folder for temporary files is writable");
        let program = folder.join("session");
        fs::write(&program, FAKE_SESSION).expect("the folder is ours");
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).expect("the file is ours");
        let listener = UnixListener::bind(folder.join("socket")).expect("the name is free");
        let settings = Settings {
            session_program: program,
            greeter_account: "rdm".to_owned(),
            greeter_uid: rustix::process::getuid().as_raw(),
            greeter_command: "greeter".to_owned(),
            terminal: 1,
            memory_file: folder.join("memory"),
            variables: Vec::new(),
            power: |_| Err("this is a test".to_owned()),
        };
        let mut manager = Manager::new(settings, listener).expect("threads can start");
        manager.desktops = vec![Installed {
            desktop: Desktop {
                id: "runome".to_owned(),
                name: "RUNOME".to_owned(),
            },
            command: "runome-session".to_owned(),
            display: DisplayKind::Wayland,
            names: "RUNOME".to_owned(),
        }];
        Rig { folder, manager }
    }

    /// Lets the manager react until it has sent something to the login screen.
    fn next_answer(manager: &mut Manager, screen: &mut BufReader<UnixStream>) -> ToGreeter {
        const PATIENCE: Duration = Duration::from_secs(10);
        const TURN: Duration = Duration::from_millis(20);
        let deadline = Instant::now() + PATIENCE;
        screen
            .get_ref()
            .set_read_timeout(Some(TURN))
            .expect("the time is not zero");
        while Instant::now() < deadline {
            if let Ok(event) = manager.received.recv_timeout(TURN) {
                manager.react(event);
            }
            if let Ok(Some(message)) = receive(screen) {
                return message;
            }
        }
        panic!("the manager did not answer");
    }

    fn connect(folder: &Path) -> BufReader<UnixStream> {
        BufReader::new(UnixStream::connect(folder.join("socket")).expect("the manager listens"))
    }

    fn begin(desktop: &str) -> FromGreeter {
        FromGreeter::Begin {
            account: "amy".to_owned(),
            desktop: desktop.to_owned(),
        }
    }

    #[test]
    fn a_login_needs_the_right_answer() {
        let Rig { folder, mut manager } = rig("login");
        let mut screen = connect(&folder);
        assert!(matches!(
            next_answer(&mut manager, &mut screen),
            ToGreeter::Choices { .. }
        ));
        for (answer, is_right) in [("wrong", false), ("open", true)] {
            send(screen.get_mut(), &begin("runome")).expect("the manager listens");
            assert!(matches!(
                next_answer(&mut manager, &mut screen),
                ToGreeter::Ask { is_secret: true, .. }
            ));
            let answer = FromGreeter::Answer(Zeroizing::new(answer.to_owned()));
            send(screen.get_mut(), &answer).expect("the manager listens");
            let decision = next_answer(&mut manager, &mut screen);
            assert_eq!(decision == ToGreeter::Welcome, is_right, "{decision:?}");
        }
        let login = manager.login.take().expect("the login was accepted");
        assert!(
            !folder.join("session.opened").exists(),
            "the desktop waits for the login screen to end"
        );
        manager.keep_session(login);
        let plan = fs::read_to_string(folder.join("session.opened")).expect("the desktop was started");
        assert!(plan.contains("runome-session"));
        assert_eq!(manager.memory.last_account.as_deref(), Some("amy"));
        fs::remove_dir_all(folder).expect("the folder is ours");
    }

    #[test]
    fn a_login_ends_with_its_screen() {
        let Rig { folder, mut manager } = rig("leave");
        let mut first = connect(&folder);
        next_answer(&mut manager, &mut first);
        send(first.get_mut(), &begin("missing")).expect("the manager listens");
        assert!(matches!(next_answer(&mut manager, &mut first), ToGreeter::Refused(_)));
        send(first.get_mut(), &begin("runome")).expect("the manager listens");
        next_answer(&mut manager, &mut first);
        assert!(manager.login.is_some());
        let mut second = connect(&folder);
        assert!(matches!(
            next_answer(&mut manager, &mut second),
            ToGreeter::Choices { .. }
        ));
        assert!(manager.login.is_none());
        fs::remove_dir_all(folder).expect("the folder is ours");
    }
}
