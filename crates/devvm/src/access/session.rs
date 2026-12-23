//! The embedded SSH client: connect (with a pinned host key and the instance's client key, or the macOS builder's
//! password), the keepalive, the VM-exit watcher and the deadline. `exec` is in `exec.rs`, SFTP in `sftp.rs`.
//!
//! Every blocking method is a facade: the work runs on the runtime of `runtime.rs`, and the calling thread waits on a
//! channel.
//!
//! **What ends a wait.** Nothing here is synchronised by a bare delay. A wait ends when its real condition holds or on
//! one of these: the VM process is gone ([`VmExit`]); the keepalive finds the peer dead; the session's [`Deadline`]
//! passes, the failure bound of a guest that is booting or shutting down; the serial log shows, to a wait that watches it
//! ([`BootWait::watching`]), that a boot cannot finish ([`DeadEnd`]); the **handshake bound**, the failure bound of one
//! connection attempt to a guest that is supposed to be up. Each failure names what was awaited and the serial log.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use russh::client;
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use secrecy::{ExposeSecret, SecretString};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, sleep_until};

use self::watched::Watched;
use crate::access::runtime;
use crate::contain::VmProcess;
use crate::exit::Output;
use crate::progress::Progress;
use crate::{Error, ErrorKind, Result};

use crate::access::boot_log::{BootLog, DeadEnd};
pub(crate) use crate::access::exec::ExecEnd;
use crate::access::exec::{CommandLine, ExecChannel, OnceSent};
use crate::access::failure::{RequestError, WaitError};
use crate::access::sftp::Sftp;

pub(super) mod watched;

#[cfg(test)]
#[path = "session_tests.rs"]
pub(crate) mod session_tests;

/// The pause between two connection attempts of a booting guest, and between two readiness probes of a Windows one. It
/// paces the loop; it never ends it.
pub(crate) const RETRY_PAUSE: Duration = Duration::from_millis(200);

// Parameters ==========================================================================================================

/// Where and as whom to connect, and what to name in errors.
#[derive(Clone, Debug)]
pub(crate) struct SshTarget {
    pub addr: std::net::SocketAddr,
    pub user: String,
    /// The OpenSSH text of the private key.
    pub client_private: SecretString,
    /// The OpenSSH text of the host key the guest must present; any other is refused.
    pub host_public: String,
    /// Named in every VM-exit and deadline error.
    pub serial_log: PathBuf,
}

/// The macOS builder's login to the guest it has just installed, as its build-only account: [`SshTarget`] with a
/// password for the keys. Any host key is accepted, since devvm has never seen the guest's.
#[derive(Clone, Debug)]
pub(crate) struct PasswordTarget {
    pub addr: std::net::SocketAddr,
    pub user: String,
    /// Never stored or logged.
    pub password: SecretString,
    /// Named in every VM-exit and deadline error.
    pub serial_log: PathBuf,
}

/// SSH keepalive: after `interval` of silence a probe is sent, and the connection is dead once more than `max_missed`
/// probes went unanswered. [`SshSession::connect`] refuses a zero `interval` or `max_missed`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Keepalive {
    pub interval: Duration,
    pub max_missed: u32,
}

impl Keepalive {
    /// 5 s and 3 misses.
    pub(crate) const STANDARD: Keepalive = Keepalive {
        interval: Duration::from_secs(5),
        max_missed: 3,
    };

    /// How long one connection attempt to a guest that should be up may take: the time the keepalive would need to
    /// declare a silent peer dead, which is `max_missed + 1` silent intervals.
    ///
    /// Refuses (kind `internal`, naming the field) what would never fire or cannot be represented: an `interval` of 0
    /// (every probe would be missed at once), a `max_missed` of 0 (SSH reads it as "never give up on a silent peer"),
    /// and a pair whose product does not fit in a `Duration`.
    pub(crate) fn handshake_bound(self) -> Result<Duration> {
        if self.interval.is_zero() {
            return Err(Error::new(
                ErrorKind::Internal,
                "a keepalive with an interval of 0 would miss every probe at once; interval must be positive",
            ));
        }
        if self.max_missed == 0 {
            return Err(Error::new(
                ErrorKind::Internal,
                "a keepalive that tolerates no missed probes would never fire; max_missed must be at least 1",
            ));
        }
        self.max_missed
            .checked_add(1)
            .and_then(|silent_intervals| self.interval.checked_mul(silent_intervals))
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::Internal,
                    format!("a keepalive of {self:?} has a handshake bound too long to represent; lower max_missed or interval"),
                )
            })
    }
}

/// How the VM watcher ended.
#[derive(Clone, Debug)]
pub(crate) enum WatchEnd {
    /// The VM process is gone.
    Exited,
    /// The watcher could not tell: the failure it gives. A wait that cannot know whether the VM lives must not go on
    /// as if it did.
    Unwatched(Error),
}

impl WatchEnd {
    /// The watcher thread died without a verdict (it panicked).
    fn lost() -> WatchEnd {
        WatchEnd::Unwatched(Error::new(
            ErrorKind::Internal,
            "the thread that watches the VM process ended without a result",
        ))
    }
}

/// Fires when the VM process is gone, or when it can no longer be watched.
#[derive(Clone)]
pub(crate) struct VmExit {
    ended: Option<watch::Receiver<Option<WatchEnd>>>,
}

impl VmExit {
    /// Watches `process` from a thread that blocks in `VmProcess::wait`. The thread lives as long as the VM.
    pub(crate) fn watch(process: VmProcess) -> Result<VmExit> {
        VmExit::when(move || process.wait())
    }

    /// Fires when `wait`, which blocks until the VM is gone, returns. An `Err` is why the VM's end could not be
    /// observed; waits then end with it. Fails when the OS cannot start the thread.
    pub(crate) fn when(wait: impl FnOnce() -> Result<()> + Send + 'static) -> Result<VmExit> {
        let (sender, receiver) = watch::channel(None);
        std::thread::Builder::new()
            .name("devvm-vm-exit".to_owned())
            .spawn(move || {
                let end = match wait() {
                    Ok(()) => WatchEnd::Exited,
                    Err(why) => WatchEnd::Unwatched(why),
                };
                let _ = sender.send(Some(end));
            })
            .map_err(|e| Error::io(ErrorKind::Io, "cannot start the thread that watches the VM process", e))?;
        Ok(VmExit { ended: Some(receiver) })
    }

    /// A watcher that never fires: for a machine whose process is not watched.
    pub(crate) fn never() -> VmExit {
        VmExit { ended: None }
    }

    /// The watcher's verdict so far; `None` while the VM lives and for [`VmExit::never`].
    pub(crate) fn verdict(&self) -> Option<WatchEnd> {
        let receiver = self.ended.as_ref()?;
        // Closed first: a thread that sent its verdict did so before it dropped the sender.
        let closed = receiver.has_changed().is_err();
        match receiver.borrow().clone() {
            Some(end) => Some(end),
            None if closed => Some(WatchEnd::lost()),
            None => None,
        }
    }

    pub(crate) fn has_ended(&self) -> bool {
        self.verdict().is_some()
    }

    /// Resolves once the VM is gone or unwatchable; never for [`VmExit::never`].
    pub(crate) async fn gone(&self) -> WatchEnd {
        let Some(receiver) = &self.ended else {
            return std::future::pending().await;
        };
        let mut receiver = receiver.clone();
        loop {
            if let Some(end) = receiver.borrow_and_update().clone() {
                return end;
            }
            if receiver.changed().await.is_err() {
                return WatchEnd::lost();
            }
        }
    }
}

/// `duration` in units a person reads (`1h`, `1m 30s`).
pub(crate) fn humanly(duration: Duration) -> String {
    jiff::SignedDuration::try_from(duration).map_or_else(|_| format!("{duration:?}"), |signed| format!("{signed:#}"))
}

/// The failure bound of a wait, or of several waits in a row: a moment, and the time that led to it, which errors name.
#[derive(Clone, Debug)]
pub(crate) struct Deadline {
    limit: Duration,
    /// Waits in flight follow it, so whoever holds the sender can move it. [`Deadline::start`] keeps none.
    at: watch::Receiver<Instant>,
}

impl Deadline {
    /// The moment `limit` from now. Refuses (kind `internal`) a `limit` too long for the clock to represent.
    pub(crate) fn start(limit: Duration) -> Result<Deadline> {
        let at = Instant::now().checked_add(limit).ok_or_else(|| {
            Error::new(
                ErrorKind::Internal,
                format!("a time limit of {} is too long to represent; lower it", humanly(limit)),
            )
        })?;
        Ok(Deadline {
            limit,
            at: watch::channel(at).1,
        })
    }

    pub(crate) fn at(&self) -> Instant {
        *self.at.borrow()
    }

    pub(crate) fn has_passed(&self) -> bool {
        Instant::now() >= self.at()
    }

    pub(crate) fn limit(&self) -> Duration {
        self.limit
    }

    /// Resolves when the deadline passes.
    async fn passes(&self) {
        let mut at = self.at.clone();
        loop {
            let moment = *at.borrow_and_update();
            tokio::select! {
                biased;
                // An error is that nobody can move it any more.
                Ok(()) = at.changed() => {}
                () = sleep_until(moment.into()) => return,
            }
        }
    }
}

/// What ends the wait for a boot, or for several steps of one: its deadline, and the guest's console once it shows that
/// the boot cannot finish. One made from a [`Deadline`] has no console.
#[derive(Clone)]
pub(crate) struct BootWait {
    deadline: Deadline,
    console: Option<Arc<Mutex<Console>>>,
}

/// The console of a booting guest, which all clones of its [`BootWait`] read together.
struct Console {
    log: BootLog,
    progress: Arc<dyn Progress>,
    /// Whether a failed read was reported.
    told: bool,
}

/// What ended a [`BootWait`].
enum BootWaitEnd {
    /// The deadline passed, `limit` after it was started.
    Passed {
        limit: Duration,
    },
    DeadEnd(DeadEnd),
}

impl From<Deadline> for BootWait {
    fn from(deadline: Deadline) -> BootWait {
        BootWait {
            deadline,
            console: None,
        }
    }
}

impl Console {
    /// The dead end the console shows by now. A read that fails is no verdict, and the first one is a note to
    /// `progress`.
    fn poll(&mut self) -> Option<DeadEnd> {
        self.log.poll().unwrap_or_else(|e| {
            if !std::mem::replace(&mut self.told, true) {
                self.progress
                    .debug(&format!("cannot read the serial log of the booting guest: {e}"));
            }
            None
        })
    }
}

impl BootWait {
    /// The wait for the boot that writes `log`.
    pub(crate) fn watching(deadline: Deadline, log: BootLog, progress: Arc<dyn Progress>) -> BootWait {
        let console = Console {
            log,
            progress,
            told: false,
        };
        BootWait {
            deadline,
            console: Some(Arc::new(Mutex::new(console))),
        }
    }

    pub(crate) fn deadline(&self) -> &Deadline {
        &self.deadline
    }

    /// Resolves when the deadline passes or the console shows a dead end, whichever is first.
    async fn ended(&self) -> BootWaitEnd {
        tokio::select! {
            biased;
            end = self.dead_end() => BootWaitEnd::DeadEnd(end),
            () = self.deadline.passes() => BootWaitEnd::Passed { limit: self.deadline.limit },
        }
    }

    /// Resolves once the console shows that the boot cannot finish; never without a console.
    async fn dead_end(&self) -> DeadEnd {
        let Some(console) = &self.console else {
            return std::future::pending().await;
        };
        loop {
            let shown = console.lock().unwrap_or_else(PoisonError::into_inner).poll();
            if let Some(end) = shown {
                return end;
            }
            sleep(RETRY_PAUSE).await;
        }
    }
}

/// The deadline of a session, while it has one, and the console it came with. Waits in flight follow changes to it.
struct DeadlineGate(watch::Sender<Option<BootWait>>);

impl DeadlineGate {
    fn new(wait: BootWait) -> DeadlineGate {
        DeadlineGate(watch::channel(Some(wait)).0)
    }

    /// From now on `deadline` alone, with no console, is what ends a wait, the ones in flight included.
    fn set(&self, deadline: Option<Deadline>) {
        self.0.send_replace(deadline.map(BootWait::from));
    }

    /// Resolves with what ended a wait at the deadline; never while there is none.
    async fn ended(&self) -> BootWaitEnd {
        let mut receiver = self.0.subscribe();
        loop {
            let wait = receiver.borrow_and_update().clone();
            match wait {
                Some(wait) => {
                    tokio::select! {
                        // A deadline that was replaced ends nothing, though it has passed since.
                        biased;
                        _ = receiver.changed() => {}
                        end = wait.ended() => {
                            // Asked after the read of the console: text the guest wrote once its boot had finished is
                            // no verdict.
                            if !receiver.has_changed().unwrap_or(false) {
                                return end;
                            }
                        }
                    }
                }
                None => {
                    // The sender lives in `self`, so this does not fail while `self` is borrowed.
                    let _ = receiver.changed().await;
                }
            }
        }
    }
}

// Shared state ========================================================================================================

/// What the client handler of one connection tells the session. A stream that is watched for its end ([`Watched`])
/// records into one too: the SFTP channels, whose end is not the connection's.
pub(in crate::access) struct Transport {
    /// The reason, once the connection has ended.
    ended: watch::Sender<Option<String>>,
    /// The fingerprint of a host key that was not the pinned one.
    refused_key: Mutex<Option<String>>,
}

impl Transport {
    pub(in crate::access) fn new() -> Arc<Transport> {
        Arc::new(Transport {
            ended: watch::channel(None).0,
            refused_key: Mutex::new(None),
        })
    }

    /// Records the end of the connection, unless an earlier report did: the first reason stays.
    pub(in crate::access) fn end(&self, reason: String) {
        self.ended.send_if_modified(|ended| {
            let first = ended.is_none();
            if first {
                *ended = Some(reason);
            }
            first
        });
    }

    /// Resolves with the reason once the connection has ended.
    pub(in crate::access) async fn ended(&self) -> String {
        let mut receiver = self.ended.subscribe();
        loop {
            if let Some(reason) = receiver.borrow_and_update().clone() {
                return reason;
            }
            if receiver.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }
}

pub(super) struct ClientHandler {
    /// The one host key accepted; `None` accepts any ([`PasswordTarget`]).
    pinned: Option<PublicKey>,
    transport: Arc<Transport>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> std::result::Result<bool, Self::Error> {
        let presented = match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            PublicKeyOrCertificate::Certificate(cert) => PublicKey::from(cert.public_key().clone()),
        };
        let Some(pinned) = &self.pinned else {
            return Ok(true);
        };
        if presented.key_data() == pinned.key_data() {
            return Ok(true);
        }
        *self.transport.refused_key.lock().unwrap() = Some(presented.fingerprint(HashAlg::Sha256).to_string());
        Ok(false)
    }

    async fn disconnected(
        &mut self,
        reason: client::DisconnectReason<Self::Error>,
    ) -> std::result::Result<(), Self::Error> {
        let text = match &reason {
            client::DisconnectReason::ReceivedDisconnect(info) => {
                format!("the server closed the connection ({info:?})")
            }
            client::DisconnectReason::Error(russh::Error::KeepaliveTimeout) => {
                "the server stopped answering keepalives".to_owned()
            }
            client::DisconnectReason::Error(e) => format!("the connection failed: {e}"),
        };
        self.transport.end(text);
        match reason {
            client::DisconnectReason::ReceivedDisconnect(_) => Ok(()),
            client::DisconnectReason::Error(e) => Err(e),
        }
    }
}

// Errors ==============================================================================================================

/// What is known about a session for its errors.
#[derive(Clone)]
pub(super) struct Context {
    pub addr: std::net::SocketAddr,
    pub user: String,
    pub serial_log: PathBuf,
}

impl Context {
    pub(super) fn lost(&self, awaiting: &str, why: &str) -> Error {
        Error::new(ErrorKind::ConnectionLost, format!("{awaiting}: {why}")).with_serial_log(&self.serial_log)
    }

    fn vm_ended(&self, awaiting: &str, end: &WatchEnd) -> Error {
        match end {
            WatchEnd::Exited => vm_exited(self.lost(awaiting, "the VM process exited")),
            // The failed wait is why the wait ends, so this error takes its source.
            WatchEnd::Unwatched(why) => Error::naming(ErrorKind::ConnectionLost, why, |why| {
                format!("{awaiting}: it cannot be told whether the VM process is still running ({why})")
            })
            .with_serial_log(&self.serial_log),
        }
    }

    /// A dead end is [`WaitError::Failed`]: more time would not have helped.
    fn wait_ended(&self, awaiting: &str, end: BootWaitEnd) -> WaitError {
        match end {
            BootWaitEnd::Passed { limit } => {
                WaitError::OutOfTime(self.lost(awaiting, &format!("it did not happen within {}", humanly(limit))))
            }
            BootWaitEnd::DeadEnd(end) => WaitError::Failed(self.lost(awaiting, &end.to_string()).with_source(end)),
        }
    }
}

/// The source of an error for an operation that failed before anything of it reached the guest. Running it again, on
/// another connection, repeats nothing.
#[derive(Debug)]
struct NotStarted;

impl std::fmt::Display for NotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("nothing of the operation reached the guest")
    }
}

impl std::error::Error for NotStarted {}

/// `error`, marked as one of an operation that had not started (see [`is_not_started`]).
pub(crate) fn not_started(error: Error) -> Error {
    error.with_source(NotStarted)
}

/// Whether `error` is of an operation that failed before anything of it reached the guest. Only such an operation may
/// be run again on a new connection: a command that was sent may have run.
pub(crate) fn is_not_started(error: &Error) -> bool {
    std::error::Error::source(error).is_some_and(|source| source.is::<NotStarted>())
}

/// The source of an error for a wait that ended because the VM process exited.
#[derive(Debug)]
struct VmExited;

impl std::fmt::Display for VmExited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the VM process exited")
    }
}

impl std::error::Error for VmExited {}

/// `error`, marked as one of a wait that ended because the VM process exited (see [`is_vm_exited`]).
pub(crate) fn vm_exited(error: Error) -> Error {
    error.with_source(VmExited)
}

/// Whether `error` is of a wait that ended because the VM process exited. A watcher that could not tell is not that.
pub(crate) fn is_vm_exited(error: &Error) -> bool {
    std::error::Error::source(error).is_some_and(|source| source.is::<VmExited>())
}

/// Whether `error` is of a wait that ended because the guest's boot cannot finish ([`DeadEnd`]).
pub(crate) fn is_dead_end(error: &Error) -> bool {
    std::error::Error::source(error).is_some_and(|source| source.is::<DeadEnd>())
}

/// Whether what failed with `error`, a lost connection or an operation that had not started, can succeed on a new
/// connection. Whoever tries again asks this first: a guest whose boot cannot finish answers no other either.
pub(crate) fn is_worth_another_try(error: &Error) -> bool {
    !is_dead_end(error)
}

/// What ends a [`Inner::guarded`] operation besides the VM exiting and the session's deadline, neither of which marks its
/// error as one of an operation that had not started.
#[derive(Clone, Copy)]
pub(super) enum Watch {
    /// Nothing else: the operation sees the end of the connection itself (a channel that closes), as a race here could
    /// report a lost connection for a command that has finished.
    VmAndDeadline,
    /// The connection ending.
    Transport,
    /// The connection ending, before anything of the operation reached the guest: its error is marked with
    /// [`not_started`].
    TransportBeforeStart,
}

/// Why one connection attempt failed.
enum Failure {
    Tcp(std::io::Error),
    Transport(russh::Error),
    /// The fingerprints of the host key presented and of the pinned one.
    HostKey {
        presented: String,
        pinned: String,
    },
    /// The server refused `credential` (`the client key`, `the password`).
    Rejected {
        credential: &'static str,
        remaining: String,
    },
}

impl Failure {
    fn into_error(self, ctx: &Context, bound: Option<Duration>) -> Error {
        let awaiting = format!("waiting for SSH on {} to answer", ctx.addr);
        let within = bound.map_or(String::new(), |b| format!(" within {}", humanly(b)));
        match self {
            Failure::Tcp(e) => ctx
                .lost(&awaiting, &format!("no answer{within}; the connection failed: {e}"))
                .with_source(e),
            Failure::Transport(e) => ctx
                .lost(&awaiting, &format!("no answer{within}; the handshake failed: {e}"))
                .with_source(e),
            Failure::HostKey { presented, pinned } => Error::new(
                ErrorKind::HostKey,
                format!(
                    "SSH on {} presented the host key {presented}, not the pinned key {pinned}",
                    ctx.addr
                ),
            ),
            Failure::Rejected { credential, remaining } => Error::new(
                ErrorKind::Io,
                format!(
                    "SSH on {} refused {credential} of user `{}` (the server still offers: {remaining})",
                    ctx.addr, ctx.user
                ),
            ),
        }
    }
}

// The session =========================================================================================================

pub(super) struct Inner {
    pub(super) handle: client::Handle<ClientHandler>,
    pub(super) ctx: Context,
    transport: Arc<Transport>,
    vm: VmExit,
    deadline: DeadlineGate,
}

/// A connection to a guest's SSH server.
#[derive(Clone)]
pub(crate) struct SshSession {
    pub(super) inner: Arc<Inner>,
}

impl Inner {
    /// [`SshSession::set_deadline`].
    pub(super) fn set_deadline(&self, deadline: Option<Deadline>) {
        self.deadline.set(deadline);
    }

    /// Runs `operation`, ending it early as [`Inner::interrupted`] says.
    pub(super) async fn guarded<T>(
        &self,
        awaiting: &str,
        watch: Watch,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        tokio::select! {
            biased;
            result = operation => result,
            why = self.interrupted(awaiting, watch) => Err(why.into()),
        }
    }

    /// Resolves with why an operation must end early: the VM process exits, the session's deadline passes, its console
    /// shows a dead end, or, as `watch` says, the connection ends. `awaiting` names the operation in the errors.
    pub(super) async fn interrupted(&self, awaiting: &str, watch: Watch) -> WaitError {
        let transport_ended = async {
            match watch {
                Watch::VmAndDeadline => std::future::pending().await,
                Watch::Transport | Watch::TransportBeforeStart => self.transport.ended().await,
            }
        };
        tokio::select! {
            biased;
            end = self.vm.gone() => WaitError::Failed(self.ctx.vm_ended(awaiting, &end)),
            end = self.deadline.ended() => self.ctx.wait_ended(awaiting, end),
            reason = transport_ended => {
                let lost = self.ctx.lost(awaiting, &reason);
                WaitError::Failed(match watch {
                    Watch::TransportBeforeStart => not_started(lost),
                    _ => lost,
                })
            }
        }
    }

    /// The reason the connection ended, once the client handler or the stream has recorded one.
    pub(super) fn transport_end(&self) -> Option<String> {
        self.transport.ended.borrow().clone()
    }

    /// The error for a connection that ended: the reason recorded, if there is one.
    pub(super) fn connection_ended(&self, awaiting: &str) -> Error {
        let reason = self
            .transport_end()
            .unwrap_or_else(|| "the connection ended".to_owned());
        self.ctx.lost(awaiting, &reason)
    }

    /// The error for a channel that `cause` kept from opening: the server's refusal on a connection that lives, which
    /// the caller can tell apart, or a lost connection. Nothing of the operation `awaiting` has reached the guest in
    /// either case.
    ///
    /// Decided by `cause`, not by [`Self::transport_end`]: in russh 0.65.1 the session task closes the handle's
    /// receiver (`client/mod.rs:1359-1366`) before `handler.disconnected` records the end, so a send fails with
    /// `SendError` (`client/mod.rs:844-855`) or a dropped reply with `Disconnect` (`client/mod.rs:768-771`) while
    /// `transport_end` is still `None`. Only the server's answer, `ChannelOpenFailure` (`client/mod.rs:765-767`),
    /// leaves the task running.
    pub(super) fn channel_not_opened(&self, awaiting: &str, cause: russh::Error) -> Error {
        let error = match &cause {
            russh::Error::ChannelOpenFailure(_) => Error::new(
                ErrorKind::Io,
                format!("{awaiting}: the channel could not be opened while the connection is up ({cause})"),
            )
            .with_serial_log(&self.ctx.serial_log),
            _ => self.connection_ended(&format!("{awaiting}: the channel could not be opened")),
        };
        error.with_source(cause)
    }
}

/// The TCP connection to the guest's forwarded port. `russh` sets TCP_NODELAY only in the `client::connect` that makes
/// its own connection, and this one is made here, so it is set here: small requests (SFTP's stat, mkdir, rename) must
/// not wait for Nagle's algorithm.
async fn connect_tcp(addr: std::net::SocketAddr) -> std::io::Result<TcpStream> {
    let stream = TcpStream::connect(addr).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

enum Proof {
    Key { pinned: PublicKey, key: Arc<PrivateKey> },
    Password(SecretString),
}

/// How often a connect is attempted, and until when.
#[derive(Clone)]
pub(crate) enum Attempts {
    /// Once: the guest should be up, so a failure is final.
    Once(Deadline),
    /// Until one succeeds, as for a booting guest.
    UntilUp(BootWait),
}

impl Attempts {
    /// One attempt within [`Keepalive::handshake_bound`] of `ka`, from now.
    pub(crate) fn once(ka: Keepalive) -> Result<Attempts> {
        Ok(Attempts::Once(Deadline::start(ka.handshake_bound()?)?))
    }

    /// `boot` for a guest that is still booting, `None` for one that should be up.
    fn of(boot: Option<BootWait>, ka: Keepalive) -> Result<Attempts> {
        boot.map_or_else(|| Attempts::once(ka), |wait| Ok(Attempts::UntilUp(wait)))
    }

    pub(crate) fn deadline(&self) -> &Deadline {
        match self {
            Attempts::Once(deadline) => deadline,
            Attempts::UntilUp(wait) => wait.deadline(),
        }
    }

    /// What ends a wait of the session that an attempt makes.
    fn wait(&self) -> BootWait {
        match self {
            Attempts::Once(deadline) => deadline.clone().into(),
            Attempts::UntilUp(wait) => wait.clone(),
        }
    }
}

/// Everything one connect needs, owned so it can move into the runtime.
struct Connect {
    proof: Proof,
    /// Checked by [`Keepalive::handshake_bound`].
    ka: Keepalive,
    vm: VmExit,
    attempts: Attempts,
    ctx: Context,
}

impl Connect {
    fn config(&self) -> Arc<client::Config> {
        Arc::new(client::Config {
            keepalive_interval: Some(self.ka.interval),
            keepalive_max: self.ka.max_missed as usize,
            ..client::Config::default()
        })
    }

    /// One attempt: TCP, banner and key exchange (the host key is checked there), authentication.
    async fn attempt(
        &self,
        config: &Arc<client::Config>,
    ) -> std::result::Result<(client::Handle<ClientHandler>, Arc<Transport>), Failure> {
        let stream = connect_tcp(self.ctx.addr).await.map_err(Failure::Tcp)?;
        let transport = Transport::new();
        let stream = Watched::new(stream, transport.clone());
        let pinned = match &self.proof {
            Proof::Key { pinned, .. } => Some(pinned.clone()),
            Proof::Password(_) => None,
        };
        let handler = ClientHandler {
            pinned: pinned.clone(),
            transport: transport.clone(),
        };
        let mut handle = match client::connect_stream(config.clone(), stream, handler).await {
            Ok(handle) => handle,
            Err(e) => {
                return Err(match (transport.refused_key.lock().unwrap().take(), pinned) {
                    (Some(presented), Some(pinned)) => Failure::HostKey {
                        presented,
                        pinned: pinned.fingerprint(HashAlg::Sha256).to_string(),
                    },
                    (Some(_), None) => {
                        debug_assert!(false, "a key was refused with none pinned");
                        Failure::Transport(e)
                    }
                    (None, _) => Failure::Transport(e),
                });
            }
        };
        let (auth, credential) = match &self.proof {
            Proof::Key { key, .. } => (
                handle
                    .authenticate_publickey(&self.ctx.user, PrivateKeyWithHashAlg::new(key.clone(), None))
                    .await,
                "the client key",
            ),
            Proof::Password(password) => (
                handle
                    .authenticate_password(&self.ctx.user, password.expose_secret())
                    .await,
                "the password",
            ),
        };
        match auth.map_err(Failure::Transport)? {
            client::AuthResult::Success => Ok((handle, transport)),
            client::AuthResult::Failure { remaining_methods, .. } => Err(Failure::Rejected {
                credential,
                remaining: format!("{remaining_methods:?}"),
            }),
        }
    }

    fn session(self, parts: (client::Handle<ClientHandler>, Arc<Transport>)) -> SshSession {
        let (handle, transport) = parts;
        SshSession {
            inner: Arc::new(Inner {
                handle,
                ctx: self.ctx,
                transport,
                vm: self.vm,
                deadline: DeadlineGate::new(self.attempts.wait()),
            }),
        }
    }

    /// A single attempt that is final, ended by `deadline`, the handshake bound, and the VM's end.
    async fn once(self, deadline: Deadline) -> std::result::Result<SshSession, WaitError> {
        let awaiting = format!("waiting for SSH on {} to answer", self.ctx.addr);
        let config = self.config();
        tokio::select! {
            biased;
            outcome = self.attempt(&config) => match outcome {
                Ok(parts) => Ok(self.session(parts)),
                Err(failure) => Err(failure.into_error(&self.ctx, None).into()),
            },
            end = self.vm.gone() => Err(self.ctx.vm_ended(&awaiting, &end).into()),
            () = deadline.passes() => Err(WaitError::OutOfTime(self.ctx.lost(
                &awaiting,
                &format!("no answer within the handshake bound of {}", humanly(deadline.limit)),
            ))),
        }
    }

    /// Attempts until one succeeds, the VM exits or `wait` ends. None starts once its deadline has passed.
    async fn until_up(
        self,
        wait: BootWait,
        messages: mpsc::UnboundedSender<String>,
    ) -> std::result::Result<SshSession, WaitError> {
        let awaiting = format!("waiting for SSH on {} to answer", self.ctx.addr);
        let config = self.config();
        let mut last: Option<Failure> = None;
        let mut ended = std::pin::pin!(wait.ended());
        loop {
            tokio::select! {
                biased;
                end = self.vm.gone() => return Err(self.ctx.vm_ended(&awaiting, &end).into()),
                outcome = self.attempt(&config), if !wait.deadline.has_passed() => match outcome {
                    Ok(parts) => return Ok(self.session(parts)),
                    Err(failure) => {
                        if last.is_none() {
                            let _ = messages.send(format!("waiting for SSH on {}", self.ctx.addr));
                        }
                        last = Some(failure);
                    }
                },
                end = &mut ended => return Err(self.not_up(last, &awaiting, end)),
            }
            tokio::select! {
                biased;
                end = self.vm.gone() => return Err(self.ctx.vm_ended(&awaiting, &end).into()),
                end = &mut ended => return Err(self.not_up(last, &awaiting, end)),
                () = sleep(RETRY_PAUSE) => {}
            }
        }
    }

    /// The failure of attempts that `end` ended, the `last` of which failed.
    fn not_up(&self, last: Option<Failure>, awaiting: &str, end: BootWaitEnd) -> WaitError {
        match (end, last) {
            (BootWaitEnd::Passed { limit }, Some(failure)) => {
                WaitError::OutOfTime(failure.into_error(&self.ctx, Some(limit)))
            }
            (end, _) => self.ctx.wait_ended(awaiting, end),
        }
    }
}

/// `failure` as the error of an operation, marked [`not_started`] when nothing was sent and it is worth another try.
fn of_operation(failure: RequestError) -> Error {
    let sent = !matches!(failure, RequestError::NotSent(_));
    let error = Error::from(failure);
    if !sent && is_worth_another_try(&error) {
        not_started(error)
    } else {
        error
    }
}

fn key_error(what: &str, source: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::new(ErrorKind::Internal, format!("{what}: {source}")).with_source(source)
}

impl SshSession {
    /// Connects to the guest and authenticates. `boot` is `Some` for a guest that is still booting: the connect then
    /// retries refusals, resets, a host key that does not match yet and a client key that is not accepted yet
    /// (cloud-init publishes the host key and the authorized key in separate steps) until it succeeds, the VM exits
    /// or `boot` ends, and `boot` stays the session's deadline until [`SshSession::lift_deadline`].
    ///
    /// With `boot: None` it makes exactly one attempt and every failure is final: a running guest's keys are in place,
    /// so a mismatch there is a changed key. The attempt is bounded by [`Keepalive::handshake_bound`], so a peer that
    /// accepts the connection and then says nothing (a stopped VM, a hung `sshd`) ends as `connection-lost`.
    ///
    /// Failures: `connection-lost`, `host-key` (a mismatch, naming both fingerprints) and `io` (a rejected client key).
    pub(crate) fn connect(
        target: &SshTarget,
        ka: Keepalive,
        vm: VmExit,
        boot: Option<BootWait>,
        progress: &dyn Progress,
    ) -> Result<SshSession> {
        let is_booting = boot.is_some();
        let session = SshSession::connect_by(target, ka, vm, Attempts::of(boot, ka)?, progress)?;
        Ok(session.free_unless(is_booting))
    }

    /// [`SshSession::connect`] with the attempts said. Their deadline, of either kind, stays the session's until
    /// [`SshSession::lift_deadline`].
    pub(crate) fn connect_by(
        target: &SshTarget,
        ka: Keepalive,
        vm: VmExit,
        attempts: Attempts,
        progress: &dyn Progress,
    ) -> std::result::Result<SshSession, WaitError> {
        let proof = Proof::Key {
            pinned: PublicKey::from_openssh(&target.host_public)
                .map_err(|e| key_error("the pinned host key is not an OpenSSH public key", e))?,
            key: Arc::new(
                PrivateKey::from_openssh(target.client_private.expose_secret())
                    .map_err(|e| key_error("the client key is not an OpenSSH private key", e))?,
            ),
        };
        let ctx = Context {
            addr: target.addr,
            user: target.user.clone(),
            serial_log: target.serial_log.clone(),
        };
        SshSession::start(proof, ctx, ka, vm, attempts, progress)
    }

    /// [`SshSession::connect`] with a password, accepting any host key. A refused password is `io`, naming neither it
    /// nor its length.
    pub(crate) fn connect_with_password(
        target: &PasswordTarget,
        ka: Keepalive,
        vm: VmExit,
        boot: Option<BootWait>,
        progress: &dyn Progress,
    ) -> Result<SshSession> {
        let is_booting = boot.is_some();
        let attempts = Attempts::of(boot, ka)?;
        let ctx = Context {
            addr: target.addr,
            user: target.user.clone(),
            serial_log: target.serial_log.clone(),
        };
        let proof = Proof::Password(target.password.clone());
        let session = SshSession::start(proof, ctx, ka, vm, attempts, progress)?;
        Ok(session.free_unless(is_booting))
    }

    /// This session, under the deadline of its connect only if the guest `is_booting`.
    fn free_unless(self, is_booting: bool) -> SshSession {
        if !is_booting {
            self.lift_deadline();
        }
        self
    }

    fn start(
        proof: Proof,
        ctx: Context,
        ka: Keepalive,
        vm: VmExit,
        attempts: Attempts,
        progress: &dyn Progress,
    ) -> std::result::Result<SshSession, WaitError> {
        // An SSH client that never gives up on a silent peer is refused, whatever bounds the connect.
        ka.handshake_bound()?;
        let connect = Connect {
            ctx,
            proof,
            ka,
            vm,
            attempts,
        };
        runtime::run_reporting("connecting over SSH", progress, move |messages| async move {
            match connect.attempts.clone() {
                Attempts::UntilUp(wait) => connect.until_up(wait, messages).await,
                Attempts::Once(deadline) => connect.once(deadline).await,
            }
        })?
    }

    /// Whether the session can still serve an operation: its connection and its VM watcher are both live.
    pub(crate) fn is_alive(&self) -> bool {
        self.inner.transport_end().is_none() && self.inner.vm.verdict().is_none()
    }

    /// From now on no deadline and no console ends a wait, one already in flight included.
    pub(crate) fn lift_deadline(&self) {
        self.set_deadline(None);
    }

    /// From now on `deadline`, with no console, is what ends a wait, one already in flight included.
    pub(crate) fn set_deadline(&self, deadline: Option<Deadline>) {
        self.inner.set_deadline(deadline);
    }

    /// Runs `command` through the guest's SSH `exec`, copying guest stdout and stderr to `out` and `err` as they
    /// arrive, and flushing both when the command ends. A guest that outpaces the writers is slowed down, not buffered.
    /// See [`ExecEnd`] for the three ways it ends.
    ///
    /// Failures: `connection-lost` (keepalive expiry, a dropped connection, the VM exiting, the deadline, a boot that
    /// cannot finish), `no-exit-status` (the channel closed without a status while the connection lives), `io`. One from
    /// before the command was sent [`is_not_started`], unless the VM ended or the boot cannot finish.
    pub(crate) fn exec(
        &self,
        command: impl Into<CommandLine>,
        out: &mut dyn std::io::Write,
        err: &mut dyn std::io::Write,
    ) -> Result<ExecEnd> {
        self.open_exec(command)
            .and_then(|channel| channel.run(OnceSent::Keep, out, err))
            .map_err(of_operation)
    }

    /// [`SshSession::exec`] into memory: the sinks are `Vec`s, so the host output never closes. What is lost after the
    /// status is in [`Output::loss`].
    pub(crate) fn exec_collect(&self, command: impl Into<CommandLine>) -> Result<Output> {
        self.open_exec(command)
            .and_then(|channel| channel.collect(OnceSent::Keep))
            .map_err(of_operation)
    }

    /// The first half of [`SshSession::exec`]: a channel that the server has confirmed, over which `command` can be
    /// sent. The session's deadline covers it. Nothing was sent when it fails.
    pub(crate) fn open_exec(&self, command: impl Into<CommandLine>) -> std::result::Result<ExecChannel, RequestError> {
        runtime::run(
            "opening a channel",
            ExecChannel::open(self.inner.clone(), command.into()),
        )
        .map_err(RequestError::not_sent)?
    }

    /// Opens the SFTP subsystem.
    pub(crate) fn sftp(&self) -> Result<Sftp> {
        Sftp::open(self.inner.clone())
    }
}
