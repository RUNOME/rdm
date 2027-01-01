//! Shows the login screen, logs people in and keeps their desktops, of which several can run at once.

use std::{
    io::{self, BufReader},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    sync::mpsc::{Receiver, Sender, channel},
    thread,
    time::{Duration, Instant},
};

use rdm::messages::{
    Account, Class, DisplayKind, FromGreeter, FromSession, SessionPlan, ToGreeter, ToSession, receive, send,
};
use rustix::net::sockopt::socket_peercred;
use tracing::{error, info, warn};

use crate::{
    accounts::{self, Memory},
    computer::Computer,
    configuration::Configuration,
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
/// How long a login screen may take to report, which a hanging graphics driver would delay forever.
const SCREEN_PATIENCE: Duration = Duration::from_secs(30);
const MAX_NAME_BYTES: usize = 256;
/// Text consoles for more than one desktop, after those that the system gives to text logins.
const SPARE_TERMINALS: std::ops::RangeInclusive<u32> = 7..=12;

pub enum Event {
    Session(u64, FromSession),
    SessionEnded(u64),
    GreeterCame(UnixStream),
    /// The time is over in which the login screen of this process had to report.
    GreeterDue(u64),
    /// What a login screen sent, with the number of its connection.
    Greeter(u64, FromGreeter),
    GreeterLeft(u64),
    /// A desktop asked for the login screen, to let somebody else in.
    ScreenWanted,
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
    pub configuration: Configuration,
}

/// A login that is under way.
struct Login {
    worker: Worker,
    account: String,
    desktop: Installed,
    terminal: u32,
}

/// A desktop that somebody uses.
struct Running {
    worker: Worker,
    account: String,
    terminal: u32,
}

/// The process that shows the login screen.
struct Screen {
    worker: Worker,
    terminal: u32,
    started: Instant,
    has_reported: bool,
}

/// The connection to the login screen.
struct Greeter {
    id: u64,
    stream: UnixStream,
}

pub struct Manager {
    settings: Settings,
    computer: Box<dyn Computer>,
    memory: Memory,
    desktops: Vec<Installed>,
    events: Sender<Event>,
    received: Receiver<Event>,
    last_id: u64,
    screen: Option<Screen>,
    greeter: Option<Greeter>,
    login: Option<Login>,
    sessions: Vec<Running>,
    /// How many login screens in a row ended too soon.
    short_lives: u32,
}

/// Returns the variables of a session in the language that its user chose.
fn in_language(variables: &[(String, String)], language: Option<String>) -> Vec<(String, String)> {
    let Some(language) = language else {
        return variables.to_vec();
    };
    let is_other = |name: &str| !["LANG", "LANGUAGE"].contains(&name);
    let others = variables.iter().filter(|(name, _)| is_other(name)).cloned();
    others.chain([("LANG".to_owned(), language)]).collect()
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
    pub fn new(settings: Settings, computer: Box<dyn Computer>, listener: UnixListener) -> io::Result<Self> {
        let (events, received) = channel();
        listen(listener, settings.greeter_uid, events.clone())?;
        Ok(Self {
            memory: Memory::load(&settings.memory_file),
            settings,
            computer,
            desktops: desktops::installed(),
            events,
            received,
            last_id: 0,
            screen: None,
            greeter: None,
            login: None,
            sessions: Vec::new(),
            short_lives: 0,
        })
    }

    /// Returns where other parts of the login manager report what happens.
    pub fn events(&self) -> Sender<Event> {
        self.events.clone()
    }

    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    fn start_session(&mut self, plan: SessionPlan) -> io::Result<Worker> {
        let id = self.next_id();
        Worker::start(&self.settings.session_program, id, plan, self.events.clone())
    }

    /// Shows login screens and desktops until the login screen does not work.
    pub fn run(&mut self) -> Result<(), String> {
        if let Some(account) = self.settings.configuration.automatic_account.clone() {
            self.show_terminal(self.settings.terminal);
            self.let_in(account);
        }
        if self.login.is_none() {
            self.show_login_screen()?;
        }
        while let Ok(event) = self.received.recv() {
            self.react(event)?;
        }
        Ok(())
    }

    fn react(&mut self, event: Event) -> Result<(), String> {
        match event {
            Event::ScreenWanted => self.show_login_screen()?,
            Event::GreeterCame(stream) => {
                if let Err(error) = self.greet(stream) {
                    warn!(%error, "A login screen could not be followed");
                }
            }
            Event::GreeterDue(id) => self.stop_silent_screen(id)?,
            Event::Greeter(id, message) if self.greeter.as_ref().is_some_and(|greeter| greeter.id == id) => {
                self.answer_greeter(message);
            }
            Event::GreeterLeft(id) if self.greeter.as_ref().is_some_and(|greeter| greeter.id == id) => {
                self.greeter = None;
                self.cancel();
            }
            Event::Session(id, message) => self.follow_process(id, message),
            Event::SessionEnded(id) => self.process_ended(id)?,
            // These belong to a connection that is gone already.
            Event::Greeter(..) | Event::GreeterLeft(_) => {}
        }
        Ok(())
    }

    fn follow_process(&mut self, id: u64, message: FromSession) {
        if let Some(screen) = self.screen.as_mut().filter(|screen| screen.worker.id() == id) {
            match message {
                FromSession::Accepted => screen.worker.send(&ToSession::Open),
                _ => info!("The login screen starts"),
            }
        } else if self.login.as_ref().is_some_and(|login| login.worker.id() == id) {
            self.follow_login(message);
        }
    }

    fn process_ended(&mut self, id: u64) -> Result<(), String> {
        if let Some(screen) = self.screen.take_if(|screen| screen.worker.id() == id) {
            return self.screen_ended(screen);
        }
        if self.login.as_ref().is_some_and(|login| login.worker.id() == id) {
            self.cancel();
            self.refuse("The login stopped. Try again.".to_owned());
            // A login without a password has no screen that could show the problem.
            return if self.screen.is_none() {
                self.show_login_screen()
            } else {
                Ok(())
            };
        }
        if let Some(index) = self.sessions.iter().position(|running| running.worker.id() == id) {
            let running = self.sessions.remove(index);
            return self.session_ended(running);
        }
        Ok(())
    }

    fn show_terminal(&self, number: u32) {
        if let Err(error) = self.computer.show_terminal(number) {
            warn!(%error, number, "The console may not be in view");
        }
    }

    /// Returns a text console that no desktop uses.
    fn free_terminal(&self) -> Option<u32> {
        let is_free = |number: &u32| self.sessions.iter().all(|running| running.terminal != *number);
        [self.settings.terminal]
            .into_iter()
            .chain(SPARE_TERMINALS)
            .find(is_free)
    }

    /// Brings the login screen to the front, beside the desktops that run.
    fn show_login_screen(&mut self) -> Result<(), String> {
        if let Some(screen) = &self.screen {
            self.show_terminal(screen.terminal);
            return Ok(());
        }
        let Some(terminal) = self.free_terminal() else {
            warn!("There is no room for another desktop");
            return Ok(());
        };
        self.desktops = desktops::installed();
        self.show_terminal(terminal);
        let plan = SessionPlan {
            class: Class::Greeter,
            account: self.settings.greeter_account.clone(),
            terminal,
            command: self.settings.greeter_command.clone(),
            display: DisplayKind::Wayland,
            desktop_names: "RUNOME:GNOME".to_owned(),
            variables: self.settings.variables.clone(),
        };
        let worker = self.start_session(plan);
        let worker = worker.map_err(|error| format!("could not start the login screen: {error}"))?;
        let (id, events) = (worker.id(), self.events.clone());
        self.screen = Some(Screen {
            worker,
            terminal,
            started: Instant::now(),
            has_reported: false,
        });
        let wait = move || {
            thread::sleep(SCREEN_PATIENCE);
            // Nobody waits for this any more when the manager is gone.
            let _ = events.send(Event::GreeterDue(id));
        };
        let waiter = thread::Builder::new().name("patience".to_owned()).spawn(wait);
        waiter.map_err(|error| format!("could not watch the login screen: {error}"))?;
        Ok(())
    }

    /// Ends a login screen that hangs before it can be used.
    fn stop_silent_screen(&mut self, id: u64) -> Result<(), String> {
        let is_silent = |screen: &mut Screen| screen.worker.id() == id && !screen.has_reported;
        let Some(screen) = self.screen.take_if(is_silent) else {
            return Ok(());
        };
        error!("The login screen hangs, so it is stopped");
        self.screen_ended(screen)
    }

    /// Starts the login screen again, or goes back to a desktop if it does not work.
    fn screen_ended(&mut self, screen: Screen) -> Result<(), String> {
        self.greeter = None;
        self.cancel();
        let is_short = screen.started.elapsed() < SHORT_LIFE || !screen.has_reported;
        screen.worker.finish(GREETER_PATIENCE);
        self.short_lives = if is_short { self.short_lives + 1 } else { 0 };
        if self.short_lives < MAX_SHORT_LIVES {
            return self.show_login_screen();
        }
        self.short_lives = 0;
        let Some(running) = self.sessions.last() else {
            return Err("the login screen stops again and again".to_owned());
        };
        error!("The login screen does not work, so a desktop that runs comes back");
        self.show_terminal(running.terminal);
        Ok(())
    }

    /// Returns to the login screen if the desktop that ended was in view.
    fn session_ended(&mut self, running: Running) -> Result<(), String> {
        let shown = self.computer.shown_terminal();
        let was_in_view = shown.is_none_or(|shown| shown == running.terminal);
        let is_success = running.worker.finish(SESSION_PATIENCE);
        info!(is_success, "A desktop ended");
        if was_in_view || self.sessions.is_empty() {
            return self.show_login_screen();
        }
        Ok(())
    }

    fn tell_greeter(&mut self, message: &ToGreeter) {
        if let Some(greeter) = &mut self.greeter
            && let Err(error) = send(&mut greeter.stream, message)
        {
            warn!(%error, "The login screen does not listen any more");
            self.greeter = None;
        }
    }

    fn refuse(&mut self, reason: String) {
        self.tell_greeter(&ToGreeter::Refused(reason));
    }

    /// Returns the desktop that somebody used last or chose in the settings.
    fn usual_desktop(&self, account: &str) -> Option<String> {
        let last = self.memory.desktops.get(account).cloned();
        let chosen = last.or_else(|| accounts::details(account).desktop);
        chosen.filter(|id| self.desktops.iter().any(|installed| installed.desktop.id == *id))
    }

    /// Lists what the login screen offers.
    fn choices(&self) -> ToGreeter {
        let is_logged_in = |name: &str| self.sessions.iter().any(|running| running.account == name);
        let accounts: Vec<Account> = accounts::list()
            .into_iter()
            .map(|account| Account {
                is_logged_in: is_logged_in(&account.name),
                ..account
            })
            .collect();
        let usual = |account: &Account| Some((account.name.clone(), self.usual_desktop(&account.name)?));
        ToGreeter::Choices {
            last_desktops: accounts.iter().filter_map(usual).collect(),
            accounts,
            desktops: self
                .desktops
                .iter()
                .map(|installed| installed.desktop.clone())
                .collect(),
            last_account: self.memory.last_account.clone(),
            // Whoever switches users expects that nobody else gets in meanwhile.
            timed_login: self
                .settings
                .configuration
                .timed_login
                .clone()
                .filter(|_| self.sessions.is_empty()),
        }
    }

    /// Follows a new login screen and tells it what can be chosen.
    fn greet(&mut self, stream: UnixStream) -> io::Result<()> {
        // The next login screen replaces the last one, whose login ends with it.
        self.cancel();
        // A login screen that hangs must not hold up the desktops of others.
        stream.set_write_timeout(Some(GREETER_PATIENCE))?;
        if let Some(screen) = &mut self.screen {
            screen.has_reported = true;
        }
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
        self.tell_greeter(&self.choices());
        Ok(())
    }

    fn answer_greeter(&mut self, message: FromGreeter) {
        match message {
            FromGreeter::Begin { account, desktop } => {
                self.cancel();
                if let Err(reason) = self.begin(account, &desktop, Class::User) {
                    self.refuse(reason);
                }
            }
            FromGreeter::Answer(answer) => {
                if let Some(login) = &mut self.login {
                    login.worker.send(&ToSession::Answer(answer));
                }
            }
            FromGreeter::Cancel => self.cancel(),
            FromGreeter::TimeIsUp => {
                let timed_login = self.settings.configuration.timed_login.clone();
                if let Some(timed_login) = timed_login.filter(|_| self.sessions.is_empty()) {
                    self.cancel();
                    self.let_in(timed_login.account);
                }
            }
            FromGreeter::Power(action) => {
                if let Err(error) = self.computer.change_power(action) {
                    warn!(%error, ?action, "The computer did not react");
                    self.tell_greeter(&ToGreeter::Tell("That is not possible right now.".to_owned()));
                }
            }
        }
    }

    /// Logs somebody in without a password, as the owner of the computer wants it.
    fn let_in(&mut self, account: String) {
        let first = self.desktops.first().map(|installed| installed.desktop.id.clone());
        let desktop = self.usual_desktop(&account).or(first).unwrap_or_default();
        if let Err(reason) = self.begin(account, &desktop, Class::Automatic) {
            warn!(reason, "Nobody is logged in without a password");
            self.refuse(reason);
        }
    }

    fn begin(&mut self, account: String, desktop: &str, class: Class) -> Result<(), String> {
        let is_name = !account.is_empty() && account.len() <= MAX_NAME_BYTES && !account.contains(char::is_control);
        if !is_name {
            return Err("Enter the name of an account.".to_owned());
        }
        let known = self.desktops.iter().find(|installed| installed.desktop.id == desktop);
        let Some(desktop) = known.cloned() else {
            return Err("Choose a desktop that is installed.".to_owned());
        };
        let terminal = self
            .screen
            .as_ref()
            .map_or(self.settings.terminal, |screen| screen.terminal);
        let plan = SessionPlan {
            class,
            account: account.clone(),
            terminal,
            command: desktop.command.clone(),
            display: desktop.display,
            desktop_names: desktop.names.clone(),
            variables: in_language(&self.settings.variables, accounts::details(&account).language),
        };
        let worker = self.start_session(plan).map_err(|error| {
            warn!(%error, "A login could not start");
            "The login could not start. The system log says why.".to_owned()
        })?;
        self.login = Some(Login {
            worker,
            account,
            desktop,
            terminal,
        });
        Ok(())
    }

    fn follow_login(&mut self, message: FromSession) {
        match message {
            FromSession::Ask { text, is_secret } => self.tell_greeter(&ToGreeter::Ask { text, is_secret }),
            FromSession::Tell(text) => self.tell_greeter(&ToGreeter::Tell(text)),
            FromSession::Refused(text) => {
                // The end of the process brings the login screen back if there is none.
                if self.screen.is_some() {
                    self.cancel();
                }
                self.refuse(text);
            }
            FromSession::Accepted => {
                self.tell_greeter(&ToGreeter::Welcome);
                self.enter();
            }
            FromSession::Opened => {}
        }
    }

    /// Closes the login screen and shows the desktop of whoever was let in.
    fn enter(&mut self) {
        let Some(login) = self.login.take() else {
            return;
        };
        self.greeter = None;
        self.short_lives = 0;
        if let Some(screen) = self.screen.take() {
            // The login screen leaves by itself after the welcome, which looks better than being stopped.
            screen.worker.finish(GREETER_PATIENCE);
        }
        match self.sessions.iter().find(|running| running.account == login.account) {
            Some(running) => {
                self.bring_back(running);
                give_up(login.worker);
            }
            None => self.open(login),
        }
    }

    /// Shows a desktop that runs already, since its user proved who they are.
    fn bring_back(&self, running: &Running) {
        info!("A desktop comes back");
        self.show_terminal(running.terminal);
        if let Err(error) = self.computer.unlock_session(running.worker.process()) {
            warn!(%error, "The desktop stays locked");
        }
    }

    fn open(&mut self, mut login: Login) {
        self.memory.remember(&login.account, &login.desktop.desktop.id);
        if let Err(error) = self.memory.save(&self.settings.memory_file) {
            warn!(%error, "The next login screen does not know the last choice");
        }
        info!(desktop = login.desktop.desktop.id, "A desktop starts");
        login.worker.send(&ToSession::Open);
        self.sessions.push(Running {
            worker: login.worker,
            account: login.account,
            terminal: login.terminal,
        });
    }

    /// Gives up the login that is under way.
    fn cancel(&mut self) {
        if let Some(login) = self.login.take() {
            give_up(login.worker);
        }
    }
}

/// Ends a login that is not needed, on another thread because a login rule can take its time.
fn give_up(worker: Worker) {
    let waiting = thread::Builder::new()
        .name("cancelled login".to_owned())
        .spawn(move || worker.finish(GREETER_PATIENCE));
    if let Err(error) = waiting {
        warn!(%error, "Nobody waits for a cancelled login");
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::Path,
        sync::{Arc, Mutex},
    };

    use rdm::messages::{Desktop, PowerAction, TimedLogin};
    use zeroize::Zeroizing;

    use super::*;

    /// Stands in for the program that logs in, where the only right answer is "open".
    const FAKE_SESSION: &str = r#"#!/bin/sh
read -r plan
case "$plan" in
*'"class":"Greeter"'*) echo '"Accepted"'; read -r open; echo '"Opened"'; read -r gone; exit 0;;
*'"class":"Automatic"'*) echo '"Accepted"'; read -r open && echo '"Opened"' && echo "$plan" > "$0.opened"; read -r gone; exit 0;;
esac
echo '{"Ask":{"text":"Password","is_secret":true}}'
read -r answer
[ "$answer" = '{"Answer":"open"}' ] || { echo '{"Refused":"No"}'; exit 1; }
echo '"Accepted"'
read -r open && echo '"Opened"' && echo "$plan" > "$0.opened" && read -r gone
"#;

    /// Notes what the login manager asks the computer for.
    #[derive(Clone, Default)]
    struct FakeComputer(Arc<Mutex<Vec<String>>>);

    impl FakeComputer {
        fn note(&self, text: String) {
            self.0.lock().expect("no test stops while it writes").push(text);
        }

        /// Returns what was asked for since the last time.
        fn notes(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().expect("no test stops while it writes"))
        }
    }

    impl Computer for FakeComputer {
        fn change_power(&self, _: PowerAction) -> Result<(), String> {
            Err("this is a test".to_owned())
        }

        fn show_terminal(&self, number: u32) -> Result<(), String> {
            self.note(format!("show {number}"));
            Ok(())
        }

        fn shown_terminal(&self) -> Option<u32> {
            None
        }

        fn unlock_session(&self, _: u32) -> Result<(), String> {
            self.note("unlock".to_owned());
            Ok(())
        }
    }

    /// How long a test waits for the manager.
    const PATIENCE: Duration = Duration::from_secs(10);
    const TURN: Duration = Duration::from_millis(20);

    struct Rig {
        folder: PathBuf,
        manager: Manager,
        computer: FakeComputer,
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
            configuration: Configuration::default(),
        };
        let computer = FakeComputer::default();
        let mut manager = Manager::new(settings, Box::new(computer.clone()), listener).expect("threads can start");
        manager.desktops = vec![Installed {
            desktop: Desktop {
                id: "runome".to_owned(),
                name: "RUNOME".to_owned(),
            },
            command: "runome-session".to_owned(),
            display: DisplayKind::Wayland,
            names: "RUNOME".to_owned(),
        }];
        Rig {
            folder,
            manager,
            computer,
        }
    }

    /// Lets the manager react until it has sent something to the login screen.
    fn next_answer(manager: &mut Manager, screen: &mut BufReader<UnixStream>) -> ToGreeter {
        let deadline = Instant::now() + PATIENCE;
        screen
            .get_ref()
            .set_read_timeout(Some(TURN))
            .expect("the time is not zero");
        while Instant::now() < deadline {
            if let Ok(event) = manager.received.recv_timeout(TURN) {
                manager.react(event).expect("the login screen works");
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

    /// Logs somebody in with the right answer, with a login screen that the manager started before.
    fn log_in(rig: &mut Rig, account: &str) {
        let mut screen = connect(&rig.folder);
        next_answer(&mut rig.manager, &mut screen);
        let begin = FromGreeter::Begin {
            account: account.to_owned(),
            desktop: "runome".to_owned(),
        };
        send(screen.get_mut(), &begin).expect("the manager listens");
        next_answer(&mut rig.manager, &mut screen);
        let answer = FromGreeter::Answer(Zeroizing::new("open".to_owned()));
        send(screen.get_mut(), &answer).expect("the manager listens");
        assert_eq!(next_answer(&mut rig.manager, &mut screen), ToGreeter::Welcome);
    }

    /// Lets the manager react until something is the way it should be.
    fn wait_until(manager: &mut Manager, is_reached: impl Fn(&Manager) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !is_reached(manager) {
            assert!(Instant::now() < deadline, "the manager did not get there");
            if let Ok(event) = manager.received.recv_timeout(TURN) {
                manager.react(event).expect("the login screen works");
            }
        }
    }

    #[test]
    fn a_login_needs_the_right_answer() {
        let Rig {
            folder, mut manager, ..
        } = rig("login");
        manager.show_login_screen().expect("the login screen starts");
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
            assert!(manager.sessions.is_empty());
            let answer = FromGreeter::Answer(Zeroizing::new(answer.to_owned()));
            send(screen.get_mut(), &answer).expect("the manager listens");
            let decision = next_answer(&mut manager, &mut screen);
            assert_eq!(decision == ToGreeter::Welcome, is_right, "{decision:?}");
        }
        let opened = folder.join("session.opened");
        wait_until(&mut manager, |_| opened.exists());
        let plan = fs::read_to_string(opened).expect("the desktop was started");
        assert!(plan.contains("runome-session"));
        assert_eq!(manager.sessions.len(), 1);
        assert_eq!(manager.memory.last_account.as_deref(), Some("amy"));
        fs::remove_dir_all(folder).expect("the folder is ours");
    }

    #[test]
    fn a_login_ends_with_its_screen() {
        let Rig {
            folder, mut manager, ..
        } = rig("leave");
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

    #[test]
    fn two_people_use_the_computer_in_turn() {
        let mut rig = rig("switch");
        rig.manager.show_login_screen().expect("the login screen starts");
        log_in(&mut rig, "amy");
        rig.manager.react(Event::ScreenWanted).expect("the login screen starts");
        rig.manager
            .react(Event::ScreenWanted)
            .expect("the login screen is there");
        log_in(&mut rig, "bob");
        let terminals = rig.manager.sessions.iter().map(|running| running.terminal);
        assert_eq!(terminals.collect::<Vec<_>>(), [1, 7]);
        assert_eq!(rig.computer.notes(), ["show 1", "show 7", "show 7"]);

        rig.manager.react(Event::ScreenWanted).expect("the login screen starts");
        log_in(&mut rig, "amy");
        assert_eq!(rig.manager.sessions.len(), 2, "the desktop that runs is used again");
        assert_eq!(rig.computer.notes(), ["show 8", "show 1", "unlock"]);

        rig.manager.sessions[1].worker.close();
        wait_until(&mut rig.manager, |manager| {
            manager.sessions.len() == 1 && manager.screen.is_some()
        });
        assert_eq!(rig.manager.sessions[0].account, "amy");
        fs::remove_dir_all(rig.folder).expect("the folder is ours");
    }

    #[test]
    fn a_timed_login_needs_no_answer_but_an_empty_computer() {
        let mut rig = rig("timed");
        rig.manager.settings.configuration.timed_login = Some(TimedLogin {
            account: "amy".to_owned(),
            seconds: 1,
        });
        rig.manager.show_login_screen().expect("the login screen starts");
        let mut screen = connect(&rig.folder);
        let choices = next_answer(&mut rig.manager, &mut screen);
        assert!(matches!(
            choices,
            ToGreeter::Choices {
                timed_login: Some(_),
                ..
            }
        ));
        send(screen.get_mut(), &FromGreeter::TimeIsUp).expect("the manager listens");
        assert_eq!(next_answer(&mut rig.manager, &mut screen), ToGreeter::Welcome);

        rig.manager.react(Event::ScreenWanted).expect("the login screen starts");
        let mut screen = connect(&rig.folder);
        let choices = next_answer(&mut rig.manager, &mut screen);
        assert!(matches!(choices, ToGreeter::Choices { timed_login: None, .. }));
        rig.manager.answer_greeter(FromGreeter::TimeIsUp);
        assert!(rig.manager.login.is_none());
        fs::remove_dir_all(rig.folder).expect("the folder is ours");
    }

    #[test]
    fn a_broken_login_screen_leads_back_to_a_desktop() {
        let mut rig = rig("broken");
        rig.manager.show_login_screen().expect("the login screen starts");
        log_in(&mut rig, "amy");
        rig.manager.react(Event::ScreenWanted).expect("the login screen starts");
        for _ in 0..MAX_SHORT_LIVES {
            let screen = rig.manager.screen.take().expect("the login screen was started again");
            rig.manager.screen_ended(screen).expect("a desktop runs");
        }
        assert!(rig.manager.screen.is_none());
        assert_eq!(rig.computer.notes().last().map(String::as_str), Some("show 1"));
        rig.manager.sessions.clear();
        rig.manager.short_lives = MAX_SHORT_LIVES - 1;
        rig.manager.show_login_screen().expect("the login screen starts");
        let screen = rig.manager.screen.take().expect("the login screen was started");
        assert!(rig.manager.screen_ended(screen).is_err(), "text logins take over");
        fs::remove_dir_all(rig.folder).expect("the folder is ours");
    }

    #[test]
    fn a_login_screen_that_hangs_is_replaced() {
        let mut rig = rig("silent");
        let started = |rig: &Rig| rig.manager.screen.as_ref().expect("a login screen runs").worker.id();
        rig.manager.show_login_screen().expect("the login screen starts");
        let first = started(&rig);
        rig.manager.react(Event::GreeterDue(first)).expect("another one starts");
        let second = started(&rig);
        assert_ne!(first, second);
        rig.manager.screen.as_mut().expect("a login screen runs").has_reported = true;
        rig.manager
            .react(Event::GreeterDue(first))
            .expect("the time of an old one is over");
        rig.manager
            .react(Event::GreeterDue(second))
            .expect("this one has reported");
        assert_eq!(started(&rig), second);
        fs::remove_dir_all(rig.folder).expect("the folder is ours");
    }

    #[test]
    fn a_desktop_speaks_the_language_of_its_user() {
        let variable = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        let common = [variable("LANG", "C.UTF-8"), variable("XKB_DEFAULT_LAYOUT", "us")];
        let german = in_language(&common, Some("de_DE.UTF-8".to_owned()));
        assert_eq!(
            german,
            [variable("XKB_DEFAULT_LAYOUT", "us"), variable("LANG", "de_DE.UTF-8")]
        );
        assert_eq!(in_language(&common, None), common);
    }
}
