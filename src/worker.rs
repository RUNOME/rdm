//! The process that logs somebody in and keeps their session.

use std::{
    io::{self, BufReader},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::Sender,
    thread,
    time::{Duration, Instant},
};

use rdm::messages::{FromSession, SessionPlan, ToSession, receive, send};
use tracing::{error, warn};

use crate::manager::Event;

const STOP_CHECK_INTERVAL: Duration = Duration::from_millis(20);

pub struct Worker {
    /// Tells the events of this process from those of an earlier one.
    id: u64,
    child: Child,
    /// The process ends its session when this closes.
    input: Option<ChildStdin>,
}

impl Worker {
    pub fn start(program: &Path, id: u64, plan: SessionPlan, events: Sender<Event>) -> io::Result<Self> {
        let mut child = Command::new(program)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take();
        let output = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
        thread::Builder::new().name("session".to_owned()).spawn(move || {
            let mut output = BufReader::new(output);
            loop {
                let message = receive::<FromSession>(&mut output).unwrap_or_else(|error| {
                    warn!(%error, "A session cannot be followed any more");
                    None
                });
                let is_last = message.is_none();
                let event = message.map_or(Event::SessionEnded(id), |message| Event::Session(id, message));
                if events.send(event).is_err() || is_last {
                    break;
                }
            }
        })?;
        let mut worker = Self { id, child, input };
        worker.send(&ToSession::Prepare(plan));
        Ok(worker)
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Returns the number of the process, which belongs to the session once that is open.
    pub fn process(&self) -> u32 {
        self.child.id()
    }

    pub fn send(&mut self, message: &ToSession) {
        let sent = self.input.as_mut().map(|input| send(input, message));
        if let Some(Err(error)) = sent {
            // The end of the process is reported on its own.
            warn!(%error, "A session does not listen any more");
        }
    }

    /// Asks the process to end its session.
    pub fn close(&mut self) {
        self.input = None;
    }

    /// Waits for the process, by force after some time, and returns whether all went well.
    pub fn finish(mut self, patience: Duration) -> bool {
        self.close();
        let deadline = Instant::now() + patience;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if Instant::now() < deadline => thread::sleep(STOP_CHECK_INTERVAL),
                Ok(None) => {
                    warn!("A session did not end, so it is killed");
                    if let Err(error) = self.child.kill().and_then(|()| self.child.wait()) {
                        error!(%error, "Could not kill a session");
                    }
                    return false;
                }
                Err(error) => {
                    error!(%error, "Could not wait for a session");
                    return false;
                }
            }
        }
    }
}
