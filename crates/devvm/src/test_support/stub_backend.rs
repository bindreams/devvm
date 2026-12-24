//! A backend whose answers a test scripts: whether `attach` finds a machine, and whether stopping it works. It
//! launches nothing; it is for the code that finds and ends machines through the backend.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::access::RequestError;
use crate::backend::fake::FakeStorage;
use crate::backend::{
    AwaitEndOutcome, AwaitGoneOutcome, Backend, Check, KillOutcome, Machine, MachineExit, MachineRecord, MachineSpec,
    RequestBounds, Storage,
};
use crate::{Error, ErrorKind, Network, Result};

/// What `attach` answers.
#[derive(Clone, Debug)]
pub enum Attach {
    /// A machine, whatever process the record names.
    Running,
    /// A machine at this call, then `Gone`: a VM that ends right after it was found.
    RunningOnce,
    /// `NotFound`: no such machine runs.
    Gone,
    /// This error.
    Fails(ErrorKind),
    /// This very error.
    FailsWith(Error),
}

/// A wait of a stop that the stub was given a deadline for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitKind {
    /// `await_gone`.
    Gone,
    /// `RequestBounds::sent` and `RequestBounds::answered` of `request_shutdown`.
    Sent,
    Answered,
    /// `await_end`.
    End,
    /// `kill`.
    Kill,
}

/// The deadlines given, in order.
type Deadlines = Arc<Mutex<Vec<(WaitKind, Option<Instant>)>>>;

/// Something a test does while a machine is being stopped.
type OnStop = Arc<Mutex<Option<Box<dyn FnMut() + Send>>>>;

pub struct StubBackend {
    attach: Mutex<Attach>,
    stop_fails: Mutex<Vec<(&'static str, Error)>>,
    gone: Mutex<AwaitGoneOutcome>,
    failure: Mutex<Option<Error>>,
    request: Mutex<std::result::Result<(), RequestError>>,
    end: Mutex<AwaitEndOutcome>,
    killed: Mutex<KillOutcome>,
    deadlines: Deadlines,
    calls: Arc<Mutex<Vec<String>>>,
    on_connect: OnStop,
    on_stop: OnStop,
    storage: FakeStorage,
}

impl StubBackend {
    pub fn new(attach: Attach) -> Arc<StubBackend> {
        StubBackend::answering(attach, FakeStorage::default())
    }

    /// A backend whose `attach` and storage calls fail as `Internal` with the text `why`; it launches nothing either.
    pub fn refusing(why: &str) -> Arc<StubBackend> {
        StubBackend::answering(
            Attach::FailsWith(Error::new(ErrorKind::Internal, why)),
            FakeStorage::refusing(why),
        )
    }

    fn answering(attach: Attach, storage: FakeStorage) -> Arc<StubBackend> {
        Arc::new(StubBackend {
            attach: Mutex::new(attach),
            stop_fails: Mutex::default(),
            gone: Mutex::new(AwaitGoneOutcome::Gone),
            failure: Mutex::default(),
            request: Mutex::new(Ok(())),
            end: Mutex::new(AwaitEndOutcome::Ended),
            killed: Mutex::new(KillOutcome::Ended),
            deadlines: Arc::default(),
            calls: Arc::new(Mutex::new(Vec::new())),
            on_connect: OnStop::default(),
            on_stop: OnStop::default(),
            storage,
        })
    }

    /// Runs `hook` each time a machine found by `attach` is shut down or killed, once the machine is counted dead.
    pub fn on_stop(&self, hook: impl FnMut() + Send + 'static) {
        *self.on_stop.lock().unwrap() = Some(Box::new(hook));
    }

    /// Runs `hook` each time a machine found by `attach` is asked to shut down, before the request is sent.
    pub fn on_connect(&self, hook: impl FnMut() + Send + 'static) {
        *self.on_connect.lock().unwrap() = Some(Box::new(hook));
    }

    /// Changes what `attach` answers from now on.
    pub fn answer(&self, attach: Attach) {
        *self.attach.lock().unwrap() = attach;
    }

    /// From now on `request_shutdown`, `await_end` and `kill` of the machines found fail (and are still counted).
    pub fn fail_stops(&self) {
        self.fail(&["request_shutdown", "await_end", "kill"]);
    }

    /// From now on `calls` of the machines found fail (and are still counted).
    pub fn fail(&self, calls: &[&'static str]) {
        *self.stop_fails.lock().unwrap() = calls
            .iter()
            .map(|call| {
                let error = Error::new(ErrorKind::Io, format!("the stub machine refuses to {call}"));
                (*call, error)
            })
            .collect();
    }

    /// From now on `call` of the machines found fails with `error` too.
    pub fn fail_with(&self, call: &'static str, error: Error) {
        self.stop_fails.lock().unwrap().push((call, error));
    }

    /// From now on `await_end_by` of the machines found answers `StillRunning`.
    pub fn never_end(&self) {
        self.end_as(AwaitEndOutcome::StillRunning);
    }

    /// From now on `await_end_by` of the machines found answers `outcome`.
    pub fn end_as(&self, outcome: AwaitEndOutcome) {
        *self.end.lock().unwrap() = outcome;
    }

    /// From now on `await_gone_by` answers `outcome`.
    pub fn gone_as(&self, outcome: AwaitGoneOutcome) {
        *self.gone.lock().unwrap() = outcome;
    }

    /// The next `take_failure` answers `error`, and later ones answer `None`.
    pub fn gone_with(&self, error: Error) {
        *self.failure.lock().unwrap() = Some(error);
    }

    /// From now on `kill` of the machines found, if it does not fail, answers `outcome`.
    pub fn kill_as(&self, outcome: KillOutcome) {
        *self.killed.lock().unwrap() = outcome;
    }

    /// From now on `request_shutdown` of the machines found, if it does not fail otherwise, fails with `error`.
    pub fn fail_request(&self, error: RequestError) {
        *self.request.lock().unwrap() = Err(error);
    }

    fn awaited_gone(&self, deadline: Option<Instant>) {
        self.calls.lock().unwrap().push("await_gone".to_owned());
        self.deadlines.lock().unwrap().push((WaitKind::Gone, deadline));
    }

    /// The deadlines the waits were given so far, in order.
    pub fn deadlines(&self) -> Vec<(WaitKind, Option<Instant>)> {
        self.deadlines.lock().unwrap().clone()
    }

    /// `attach`, `await_gone`, `request_shutdown`, `await_end` and `kill` calls so far, in order.
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl Backend for StubBackend {
    fn launch(&self, _spec: &MachineSpec) -> Result<Box<dyn Machine>> {
        Err(Error::new(ErrorKind::Internal, "the stub backend launches nothing"))
    }

    fn attach(&self, rec: &MachineRecord) -> Result<Box<dyn Machine>> {
        self.calls.lock().unwrap().push("attach".to_owned());
        let mut attach = self.attach.lock().unwrap();
        let answer = attach.clone();
        if let Attach::RunningOnce = answer {
            *attach = Attach::Gone;
        }
        drop(attach);
        match answer {
            Attach::Running | Attach::RunningOnce => Ok(Box::new(StubMachine {
                record: rec.clone(),
                fails: self.stop_fails.lock().unwrap().clone(),
                request: self.request.lock().unwrap().clone(),
                end: self.end.lock().unwrap().clone(),
                killed: *self.killed.lock().unwrap(),
                deadlines: self.deadlines.clone(),
                calls: self.calls.clone(),
                on_connect: self.on_connect.clone(),
                on_stop: self.on_stop.clone(),
            })),
            Attach::Gone => Err(Error::new(ErrorKind::NotFound, "the stub machine is gone")),
            Attach::Fails(kind) => Err(Error::new(kind, "the stub backend cannot look")),
            Attach::FailsWith(error) => Err(error),
        }
    }

    /// Counted as an `await_gone`; answers as [`StubBackend::gone_as`] says, `Gone` by default.
    fn await_gone_by(&self, _rec: &MachineRecord, deadline: Instant) -> Result<AwaitGoneOutcome> {
        self.awaited_gone(Some(deadline));
        Ok(*self.gone.lock().unwrap())
    }

    /// As [`StubBackend::gone_with`] says, `None` by default.
    fn take_failure(&self, _rec: &MachineRecord) -> Option<Error> {
        self.failure.lock().unwrap().take()
    }

    /// Counted; a wait without a bound sees the end, whatever [`StubBackend::gone_as`] says.
    fn await_gone(&self, _rec: &MachineRecord) -> Result<()> {
        self.awaited_gone(None);
        Ok(())
    }

    fn storage(&self) -> &dyn Storage {
        &self.storage
    }

    /// The stub's machines leave no files.
    fn sweep(&self, _warn: &mut dyn FnMut(String)) {}

    fn check_available(&self) -> Result<()> {
        Ok(())
    }

    fn check_network(&self, _network: Network) -> Result<()> {
        Ok(())
    }

    fn checks(&self) -> Vec<Check> {
        Vec::new()
    }

    fn can_save_memory(&self) -> bool {
        false
    }
}

struct StubMachine {
    record: MachineRecord,
    fails: Vec<(&'static str, Error)>,
    request: std::result::Result<(), RequestError>,
    end: AwaitEndOutcome,
    killed: KillOutcome,
    deadlines: Deadlines,
    calls: Arc<Mutex<Vec<String>>>,
    on_connect: OnStop,
    on_stop: OnStop,
}

impl StubMachine {
    fn stop(&self, call: &str) -> Result<()> {
        self.calls.lock().unwrap().push(call.to_owned());
        if let Some(hook) = self.on_stop.lock().unwrap().as_mut() {
            hook();
        }
        match self.fails.iter().find(|(failing, _)| *failing == call) {
            Some((_, error)) => Err(error.clone()),
            None => Ok(()),
        }
    }
}

impl Machine for StubMachine {
    fn record(&self) -> MachineRecord {
        self.record.clone()
    }

    fn serial_log(&self) -> &Path {
        &self.record.serial_log
    }

    fn resume(&mut self) -> Result<()> {
        Err(Error::new(
            ErrorKind::Internal,
            "a stub machine was found, not launched",
        ))
    }

    fn release(&mut self) -> Result<()> {
        Ok(())
    }

    fn try_wait(&self) -> Result<Option<MachineExit>> {
        Err(Error::new(
            ErrorKind::Internal,
            "a stub machine was found, not launched: its exit status is not this process's to read",
        ))
    }

    fn request_shutdown(
        &mut self,
        bounds: RequestBounds,
        before_send: &mut dyn FnMut(),
    ) -> std::result::Result<(), RequestError> {
        self.deadlines
            .lock()
            .unwrap()
            .extend([(WaitKind::Sent, bounds.sent), (WaitKind::Answered, bounds.answered)]);
        if let Some(hook) = self.on_connect.lock().unwrap().as_mut() {
            hook();
        }
        before_send();
        self.stop("request_shutdown").map_err(RequestError::unanswered)?;
        self.request.clone()
    }

    /// Counted; a wait without a bound sees the end, a failed one if [`StubBackend::end_as`] says so.
    fn await_end(&mut self) -> Result<()> {
        self.deadlines.lock().unwrap().push((WaitKind::End, None));
        self.stop("await_end")?;
        match &self.end {
            AwaitEndOutcome::Failed(error) => Err(error.clone()),
            AwaitEndOutcome::Ended | AwaitEndOutcome::StillRunning | AwaitEndOutcome::ProcessRemains => Ok(()),
        }
    }

    /// Counted as an `await_end`.
    fn await_end_by(&mut self, deadline: Instant) -> Result<AwaitEndOutcome> {
        self.deadlines.lock().unwrap().push((WaitKind::End, Some(deadline)));
        self.stop("await_end")?;
        Ok(self.end.clone())
    }

    fn kill(&mut self, deadline: Option<Instant>) -> Result<KillOutcome> {
        self.deadlines.lock().unwrap().push((WaitKind::Kill, deadline));
        self.stop("kill")?;
        Ok(self.killed)
    }
}
