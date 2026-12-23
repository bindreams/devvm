//! A scripted SSH and SFTP server on `127.0.0.1:0`, for the tests of the access layer.
//!
//! The command a client runs selects a script:
//!
//! | command | what the server does |
//! |---|---|
//! | `exit N` | exits with status N |
//! | `say-error-and-exit-125` | prints `devvm-error: x: y` on stdout, exits 125 |
//! | `signal NAME [core]` | ends with `exit-signal NAME` |
//! | `close-no-status` | closes the channel with no status |
//! | `drop-connection` | writes a line, then drops the TCP connection |
//! | `refuse-exec` | refuses to run the command (`channel_failure`) |
//! | `freeze` | stops reading and writing altogether (a frozen peer) |
//! | `pattern MiB` | writes MiB MiB of the 256-byte-value pattern to stdout, the same reversed to stderr, then exits 0 |
//! | `stdout-mib MiB` | writes MiB MiB of the pattern to stdout, then exits 0 |
//! | `write-forever` | writes to stdout until the client closes the channel or the connection ends |
//! | `hold` | does nothing and never answers: no output, no status |
//! | `write-once-and-hold` | writes one line to stdout, then does nothing and never answers |
//! | `status-then-marker` | sends `exit-status 7`, then the line `marker`, and never closes the channel |
//! | `extended-data N` | writes a line to extended-data stream N (1 is stderr), then exits 0 |
//! | `extended-data-and-hold N` | writes a line to extended-data stream N, then does nothing and never answers |
//! | `status-then-extended-data N` | writes `before the status` to stdout, sends `exit-status 7`, then a line to stream N, closes |
//! | `echo ...` | prints the rest of the line, exits 0 |
//! | `sh -c <script>`, `bash -c <script>` | runs `<script>` as the command if it is one of these, else exits 0 (a shell) |
//! | `cloud-init status --wait --format json` | prints [`SshdOptions::cloud_init`]'s text, exits with its code |
//! | a command holding [`READY_PROBE`] | answers from [`SshdOptions::ready_probes`], one reply per probe, the last one for every probe after it |
//! | `read-stdin` | waits for the client to send EOF, then prints `stdin ended` and exits 0 |
//! | `stall-on-data` | the connection stops reading and writing once the client sends data on this channel (see [`TestSshd::wait_for_held_request`]) |
//! | any command, with [`SshdOptions::hold_exec`] | as `hold` |
//! | the nth command, with an nth reply in [`SshdOptions::exec_replies`] | answers with that reply |
//!
//! Options make connections misbehave: a host key other than the advertised one, a refused client key, a peer that
//! accepts the connection and never speaks. The SFTP part serves a directory, with virtual symlinks, modes,
//! read-only directories and data failures that tests declare, and files that are generated or discarded so a multi-GiB
//! copy needs no disk.

mod fs;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::keys::{Algorithm, PrivateKey, PublicKey};
use russh::server::{Auth, Config, Handler, Msg, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId, Sig};
use russh_sftp::protocol::StatusCode;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use crate::Error;
use crate::access::keys::InstanceKeys;
use crate::access::runtime;
use crate::access::{BootWait, Deadline, Keepalive, SshSession, SshTarget, VmExit};
use crate::progress::NullProgress;
use crate::test_groups::openssh_sftp;

pub use fs::{BIG_SIZE, big_file_digest, big_file_digest_from, expected_big_digest, pattern_byte, sample_windows};

/// Where Debian and Ubuntu put OpenSSH's SFTP server (package `openssh-sftp-server`).
pub const OPENSSH_SFTP_SERVER: &str = "/usr/lib/openssh/sftp-server";

/// How the server misbehaves.
#[derive(Clone, Default)]
pub struct SshdOptions {
    /// The OpenSSH text of the one client key that may log in.
    pub client_public: String,
    /// The first this-many connections present a host key other than [`TestSshd::host_public`].
    pub wrong_host_key_connections: usize,
    /// The first this-many connections refuse the client key.
    pub rejected_key_connections: usize,
    /// The one password that logs in; `None` refuses every password.
    pub password: Option<String>,
    /// Accept the TCP connection and say nothing.
    pub silent: bool,
    /// The directory the SFTP subsystem serves; `None` serves a fresh temporary one.
    pub root: Option<PathBuf>,
    /// Drop the connection once this many bytes were read or written over SFTP.
    pub kill_sftp_after: Option<u64>,
    /// Refuse every `symlink` request, as a Windows guest does.
    pub no_symlinks: bool,
    /// Close the SFTP channel, and only it, once this many bytes were read or written over SFTP: the connection lives.
    pub close_sftp_after: Option<u64>,
    /// An SFTP `realpath` is never answered: a request in flight on the server, for tests that end the connection
    /// under it.
    pub hold_realpath: bool,
    /// A channel open is never answered: the client's operation is in flight and nothing of it has been sent.
    pub hold_channel_opens: bool,
    /// Say that nothing exists, not even `/`, and refuse every `mkdir`: a guest whose file system cannot be asked.
    pub hollow: bool,
    /// What `realpath .` answers, the guest user's home; `None` answers `/`.
    pub home: Option<String>,
    /// Serve SFTP with OpenSSH's own `sftp-server` ([`OPENSSH_SFTP_SERVER`]), started in [`SshdOptions::root`], instead
    /// of the scripted one: the options and methods that script the SFTP part do not apply.
    pub openssh_sftp: bool,
    /// The umask OpenSSH's `sftp-server` runs with (its `-u`); `None` leaves it this process's. The scripted server
    /// takes it from the modes it records for what it makes; with `None`, it takes nothing.
    pub sftp_umask: Option<u32>,
    /// Show no modification time of any file, as a server that does not keep them.
    pub no_times: bool,
    /// Show no permission bits, and so no file type, of any path.
    pub no_permissions: bool,
    /// Offer no `lsetstat@openssh.com`, as a server that is not OpenSSH.
    pub no_lsetstat: bool,
    /// Show a path whose mode `lsetstat@openssh.com` set with no permission bits after, as a server that stops showing
    /// them.
    pub hide_modes_once_set: bool,
    /// Answer a directory listing this many entries at a time; `None` answers it in one reply.
    pub readdir_batch: Option<usize>,
    /// Refuse `remove`, `rename` and `posix-rename@openssh.com` of a file while a handle on it is open, as a Windows
    /// guest does.
    pub windows_open_files: bool,
    /// Refuse `posix-rename@openssh.com`, as a server that is not OpenSSH does.
    pub no_posix_rename: bool,
    /// The exit code and stdout of `cloud-init status --wait --format json`; `None` leaves the command unknown.
    pub cloud_init: Option<(u32, String)>,
    /// What the probe of a Windows guest's `wait_ready` (a command that holds [`READY_PROBE`]) answers, one reply for
    /// each probe in turn and the last one for every probe after it. Empty leaves the command unknown.
    pub ready_probes: Vec<ProbeReply>,
    /// Hold every `exec` command as `hold`.
    pub hold_exec: bool,
    /// What the first `exec` commands answer, whatever they are: one reply for each command in turn. A command past the
    /// last reply answers as the table says.
    pub exec_replies: Vec<ProbeReply>,
}

/// Takes one of the `left`; whether there was one.
#[allow(
    deprecated,
    reason = "the new name, `try_update`, needs a newer Rust than the workspace's minimum"
)]
fn take(left: &AtomicUsize) -> bool {
    left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1))
        .is_ok()
}

/// How a command that is answered with a [`ProbeReply`] ends.
#[derive(Clone, Copy, Debug)]
pub enum ReplyEnd {
    Status(u32),
    /// A signal of this name, without a core dump.
    Signal(&'static str),
    /// The channel closes with neither.
    NoStatus,
}

/// What the server answers a command.
#[derive(Clone)]
pub struct ProbeReply {
    pub end: ReplyEnd,
    pub stdout: String,
    pub stderr: String,
}

impl ProbeReply {
    pub fn new(status: u32, stdout: &str, stderr: &str) -> ProbeReply {
        ProbeReply {
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
            ..ProbeReply::ending(ReplyEnd::Status(status))
        }
    }

    /// A command that prints nothing.
    pub fn ending(end: ReplyEnd) -> ProbeReply {
        ProbeReply {
            end,
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}

/// The text of a Windows guest's readiness probe that selects its replies.
use crate::guest::windows::ready::READY_PROBE;

/// A channel of a connection: the connection's index and the channel's number on it.
type ChannelKey = (usize, ChannelId);

struct Trusted {
    host: PrivateKey,
    client: PublicKey,
}

pub(crate) struct State {
    /// The host key the server presents and the one client key that may log in; [`TestSshd::install`] replaces both
    /// at once.
    trusted: Mutex<Trusted>,
    bad: PrivateKey,
    pub(crate) options: SshdOptions,
    connections: AtomicUsize,
    /// The channels a client has closed. A channel number is a connection's own, so it is kept with the connection.
    closed: Mutex<HashSet<ChannelKey>>,
    /// Whether a connection has ended.
    ended: AtomicBool,
    /// Fired when a channel closes and when an `exec` arrives: what [`TestSshd::wait_for_close_of`] re-checks.
    closed_notify: Notify,
    /// How many `exec` commands the server has received.
    started: AtomicUsize,
    /// Every `exec` command the server has received, in order, with the channel it came on.
    commands: Mutex<Vec<(String, ChannelKey)>>,
    started_notify: Notify,
    /// How many commands dispatched to `script` have returned.
    returned: AtomicUsize,
    /// How many probes ([`READY_PROBE`]) the server has answered.
    probes: AtomicUsize,
    /// Whether a command dispatched to `script` panicked.
    script_panicked: AtomicBool,
    returned_notify: Notify,
    // The SFTP part.
    pub(crate) root: PathBuf,
    pub(crate) links: Mutex<HashMap<String, String>>,
    pub(crate) modes: Mutex<HashMap<String, u32>>,
    pub(crate) read_only_dirs: Mutex<HashSet<String>>,
    /// The directories whose entries, and those of the directories below them, are looked up by name as declared,
    /// whatever the host's file system does: each with the sets of names it takes for one.
    pub(crate) foldings: Mutex<HashMap<String, Vec<Vec<String>>>>,
    /// What the server found the test set up wrong; [`TestSshd`] fails the test with it when dropped.
    pub(crate) setup_errors: Mutex<Vec<String>>,
    pub(crate) failing_data: Mutex<HashSet<String>>,
    /// How many handles are open on each file path, while [`SshdOptions::windows_open_files`] is set.
    pub(crate) open_files: Mutex<HashMap<String, usize>>,
    pub(crate) phantoms: Mutex<HashSet<String>>,
    pub(crate) unlookable: Mutex<HashMap<String, StatusCode>>,
    pub(crate) listed_again: Mutex<HashSet<String>>,
    pub(crate) discarding: Mutex<HashSet<String>>,
    pub(crate) generated: Mutex<HashMap<String, u64>>,
    pub(crate) specials: Mutex<HashSet<String>>,
    pub(crate) sinks: Mutex<HashMap<String, (u64, String)>>,
    pub(crate) transferred: AtomicU64,
    /// Every `open` request: the path and the flags it came with.
    pub(crate) opened: Mutex<Vec<(String, russh_sftp::protocol::OpenFlags)>>,
    /// Every `mkdir` request: the path and the permission bits it asked for.
    pub(crate) made_dirs: Mutex<Vec<(String, Option<u32>)>>,
    pub(crate) refused_lsetstats: Mutex<HashSet<String>>,
    /// The paths shown with no permission bits.
    pub(crate) unshown_modes: Mutex<HashSet<String>>,
    pub(crate) kill: Notify,
    /// How many more channel opens the server refuses.
    refuse_channels: AtomicUsize,
    /// How many more channel opens end their connection.
    drop_on_channels: AtomicUsize,
    /// What [`TestSshd::on_login`] set.
    on_login: Mutex<Option<Box<dyn FnMut() + Send>>>,
    /// What [`TestSshd::on_exec`] set.
    on_exec: Mutex<Option<Box<dyn FnMut() + Send>>>,
    /// How many more commands the server refuses to run.
    refuse_execs: AtomicUsize,
    /// Fired to end every connection with a reset (`RST`) instead of an orderly close.
    reset: Notify,
    /// How many requests are held (see [`SshdOptions::hold_realpath`], [`SshdOptions::hold_channel_opens`] and the
    /// `stall-on-data` script).
    pub(crate) held: AtomicUsize,
    pub(crate) held_notify: Notify,
    _temp: Option<tempfile::TempDir>,
}

pub struct TestSshd {
    addr: SocketAddr,
    state: Arc<State>,
    accept: tokio::task::JoinHandle<()>,
}

fn random_key() -> PrivateKey {
    PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).expect("an ed25519 key can be generated")
}

impl TestSshd {
    pub fn start(options: SshdOptions) -> TestSshd {
        let allowed = PublicKey::from_openssh(&options.client_public).expect("client_public is an OpenSSH public key");
        let (root, temp) = match &options.root {
            Some(root) => (root.clone(), None),
            None => {
                let temp = tempfile::tempdir().expect("a temporary directory");
                let path = if options.openssh_sftp {
                    // OpenSSH reports its working directory without links in it.
                    temp.path().canonicalize().expect("the temporary directory exists")
                } else {
                    temp.path().to_owned()
                };
                (path, Some(temp))
            }
        };
        assert!(
            !options.openssh_sftp || Path::new(OPENSSH_SFTP_SERVER).is_file(),
            "the test needs OpenSSH's SFTP server at {OPENSSH_SFTP_SERVER}: install the package openssh-sftp-server, \
             or opt out: {}, and unset DEVVM_TEST_SFTP_SERVER (or set it to scripted) for the shared SFTP tests",
            openssh_sftp::OPT_OUT
        );
        let state = Arc::new(State {
            trusted: Mutex::new(Trusted {
                host: random_key(),
                client: allowed,
            }),
            bad: random_key(),
            options,
            connections: AtomicUsize::new(0),
            closed: Mutex::default(),
            ended: AtomicBool::new(false),
            closed_notify: Notify::new(),
            started: AtomicUsize::new(0),
            commands: Mutex::default(),
            started_notify: Notify::new(),
            returned: AtomicUsize::new(0),
            probes: AtomicUsize::new(0),
            script_panicked: AtomicBool::new(false),
            returned_notify: Notify::new(),
            root,
            links: Mutex::default(),
            modes: Mutex::default(),
            read_only_dirs: Mutex::default(),
            foldings: Mutex::default(),
            setup_errors: Mutex::default(),
            failing_data: Mutex::default(),
            open_files: Mutex::default(),
            phantoms: Mutex::default(),
            unlookable: Mutex::default(),
            listed_again: Mutex::default(),
            specials: Mutex::default(),
            discarding: Mutex::default(),
            generated: Mutex::default(),
            sinks: Mutex::default(),
            transferred: AtomicU64::new(0),
            opened: Mutex::default(),
            made_dirs: Mutex::default(),
            refused_lsetstats: Mutex::default(),
            unshown_modes: Mutex::default(),
            kill: Notify::new(),
            refuse_channels: AtomicUsize::new(0),
            drop_on_channels: AtomicUsize::new(0),
            on_login: Mutex::default(),
            on_exec: Mutex::default(),
            refuse_execs: AtomicUsize::new(0),
            reset: Notify::new(),
            held: AtomicUsize::new(0),
            held_notify: Notify::new(),
            _temp: temp,
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        listener.set_nonblocking(true).expect("a nonblocking listener");
        let addr = listener.local_addr().expect("a bound address");
        let accept = runtime::spawn(accept_loop(listener, state.clone())).expect("the SSH runtime is running");
        TestSshd { addr, state, accept }
    }

    /// A server that trusts no client key until [`TestSshd::install`] gives it the keys of an instance, as a guest
    /// trusts none until its boot has read the seed.
    pub fn awaiting_keys() -> TestSshd {
        TestSshd::start(SshdOptions {
            client_public: InstanceKeys::generate().expect("keys can be generated").client_public,
            ..SshdOptions::default()
        })
    }

    /// The server trusts the client key `client_public` and presents the host key `host_private`, the way a
    /// booted guest does with the keys of its seed. Connections already made are unaffected.
    pub fn install(&self, client_public: &str, host_private: &str) {
        let allowed = PublicKey::from_openssh(client_public).expect("client_public is an OpenSSH public key");
        let host = PrivateKey::from_openssh(host_private).expect("host_private is an OpenSSH private key");
        *self.state.trusted.lock().unwrap() = Trusted { host, client: allowed };
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The host key the server presents, as OpenSSH text.
    pub fn host_public(&self) -> String {
        self.state
            .trusted
            .lock()
            .unwrap()
            .host
            .public_key()
            .to_openssh()
            .expect("a public key encodes")
    }

    /// The other host key, which the first `wrong_host_key_connections` connections present.
    pub fn wrong_host_public(&self) -> String {
        self.state.bad.public_key().to_openssh().expect("a public key encodes")
    }

    /// The directory the SFTP subsystem serves.
    pub fn root(&self) -> &Path {
        &self.state.root
    }

    /// How many connections were accepted.
    pub fn connections(&self) -> usize {
        self.state.connections.load(Ordering::SeqCst)
    }

    /// How many channels clients had closed when the first connection ended, which this waits for.
    pub fn channels_closed_by_the_end(&self) -> usize {
        wait_until(&self.state.closed_notify, || self.state.ended.load(Ordering::SeqCst));
        self.state.closed.lock().unwrap().len()
    }

    /// Blocks until a client has closed the channel `command` was run on. `command` is the text the client sent; it may be waited for before the command arrives, and a text
    /// that is never sent makes this wait for ever. Panics when, at one of its checks, the server has received that
    /// text on more than one channel: the channel meant would be ambiguous. A second send that arrives after the wait
    /// has returned goes unseen.
    pub fn wait_for_close_of(&self, command: &str) {
        wait_until(&self.state.closed_notify, || {
            let channels: Vec<ChannelKey> = self
                .state
                .commands
                .lock()
                .unwrap()
                .iter()
                .filter(|(sent, _)| sent == command)
                .map(|(_, key)| *key)
                .collect();
            assert!(
                channels.len() <= 1,
                "the server received {command:?} {} times: which channel to wait for is ambiguous",
                channels.len()
            );
            channels
                .first()
                .is_some_and(|key| self.state.closed.lock().unwrap().contains(key))
        });
    }

    /// Every `exec` command the server has received, in order, as the client sent it.
    pub fn commands(&self) -> Vec<String> {
        self.state
            .commands
            .lock()
            .unwrap()
            .iter()
            .map(|(command, _)| command.clone())
            .collect()
    }

    /// Blocks until the server has received `count` `exec` commands in total: the commands are then in flight on the
    /// server, which is what a test that acts on a running command waits for.
    pub fn wait_for_commands(&self, count: usize) {
        wait_until(&self.state.started_notify, || {
            self.state.started.load(Ordering::SeqCst) >= count
        });
    }

    /// Blocks until `count` commands dispatched to `script` have returned, across all connections; fails if one
    /// panicked. Only meaningful for scripts that return when their command ends, such as `write-forever`: the `*-hold`
    /// scripts and `status-then-marker` return at once and leave the channel open.
    pub fn wait_for_scripts_to_return(&self, count: usize) {
        wait_until(&self.state.returned_notify, || {
            self.state.returned.load(Ordering::SeqCst) >= count || self.state.script_panicked.load(Ordering::SeqCst)
        });
        assert!(
            !self.state.script_panicked.load(Ordering::SeqCst),
            "a test sshd script panicked"
        );
    }

    /// Blocks until the server holds a request (see [`SshdOptions::hold_realpath`] and
    /// [`SshdOptions::hold_channel_opens`]) or has stopped on data it was sent
    /// (the `stall-on-data` script).
    pub fn wait_for_held_request(&self) {
        wait_until(&self.state.held_notify, || self.state.held.load(Ordering::SeqCst) > 0);
    }

    /// Refuses the next `count` channel opens, on any connection; the connections stay up.
    pub fn refuse_channel_opens(&self, count: usize) {
        self.state.refuse_channels.store(count, Ordering::SeqCst);
    }

    /// Ends the connection of each of the next `count` channel opens, unanswered: a session that is lost before anything
    /// is sent over it. Each counts as a held request ([`TestSshd::wait_for_held_request`]).
    pub fn drop_on_channel_opens(&self, count: usize) {
        self.state.drop_on_channels.store(count, Ordering::SeqCst);
    }

    /// Runs `hook` at each public key login, before it is answered: the client's connect is then in flight.
    pub fn on_login(&self, hook: impl FnMut() + Send + 'static) {
        *self.state.on_login.lock().unwrap() = Some(Box::new(hook));
    }

    /// Runs `hook` at each command that arrives, before it is answered or counted.
    pub fn on_exec(&self, hook: impl FnMut() + Send + 'static) {
        *self.state.on_exec.lock().unwrap() = Some(Box::new(hook));
    }

    /// Refuses to run the next `count` commands, on any connection; the connections stay up.
    pub fn refuse_execs(&self, count: usize) {
        self.state.refuse_execs.store(count, Ordering::SeqCst);
    }

    /// Drops every open connection without a word.
    pub fn drop_connections(&self) {
        self.state.kill.notify_waiters();
    }

    /// Resets every open connection (`RST`, as a peer that crashed or a firewall does), with no closing handshake.
    pub fn reset_connections(&self) {
        self.state.reset.notify_waiters();
    }

    /// `path` (a path in the served tree, `/`-separated) is a symlink to `target`.
    pub fn add_symlink(&self, path: &str, target: &str) {
        self.state
            .links
            .lock()
            .unwrap()
            .insert(path.to_owned(), target.to_owned());
    }

    /// The permission bits of `path`, as if a client had set them. A file without a write bit refuses to be opened for
    /// writing.
    pub fn set_mode(&self, path: &str, mode: u32) {
        self.state.modes.lock().unwrap().insert(path.to_owned(), mode);
    }

    /// What the symlink `path` points to, if it is one.
    pub fn link_target(&self, path: &str) -> Option<String> {
        self.state.links.lock().unwrap().get(path).cloned()
    }

    /// Every symlink as `(path, target)`, sorted by path.
    pub fn links(&self) -> Vec<(String, String)> {
        let mut links: Vec<_> = self
            .state
            .links
            .lock()
            .unwrap()
            .iter()
            .map(|(path, target)| (path.clone(), target.clone()))
            .collect();
        links.sort();
        links
    }

    /// The permission bits a client set on `path` when it created it.
    pub fn mode_of(&self, path: &str) -> Option<u32> {
        self.state.modes.lock().unwrap().get(path).copied()
    }

    /// Creating, removing and renaming entries in `dir` fail with permission denied; files already in it stay
    /// writable, as in a directory the user cannot write to.
    pub fn make_dir_read_only(&self, dir: &str) {
        self.state.read_only_dirs.lock().unwrap().insert(dir.to_owned());
    }

    /// The directory `dir` and every directory below it take the names of each of `sets` for one, and tell every other
    /// two names apart, whatever the host's file system does: an entry looked at, opened, listed or removed by a name is
    /// the one with that name or another of its set; one made by a name that no entry has is made by that name.
    pub fn fold_names_in(&self, dir: &str, sets: &[&[&str]]) {
        let sets = sets
            .iter()
            .map(|set| set.iter().map(|&name| name.to_owned()).collect())
            .collect();
        self.state.foldings.lock().unwrap().insert(dir.to_owned(), sets);
    }

    /// A directory listing names `path`, which cannot be inspected: how a file whose name is not valid UTF-8 looks to
    /// a client that decodes names lossily.
    pub fn list_phantom(&self, path: &str) {
        self.state.phantoms.lock().unwrap().insert(path.to_owned());
    }

    /// Looking at `path` through a symlink is refused with `status`: OpenSSH's `sftp-server` answers permission denied
    /// for EPERM and EACCES, and bad message for ENAMETOOLONG and EINVAL.
    pub fn refuse_lookup(&self, path: &str, status: StatusCode) {
        self.state.unlookable.lock().unwrap().insert(path.to_owned(), status);
    }

    /// A directory listing names `path`, an entry that exists, a second time, at its end.
    pub fn list_again(&self, path: &str) {
        self.state.listed_again.lock().unwrap().insert(path.to_owned());
    }

    /// Reads and writes of the files in `dir` fail with a status error, as a full disk or a quota does.
    pub fn fail_data_in(&self, dir: &str) {
        self.state.failing_data.lock().unwrap().insert(dir.to_owned());
    }

    /// Files written in `dir` are hashed and dropped: see [`TestSshd::sink_result`].
    pub fn discard_uploads_in(&self, dir: &str) {
        self.state.discarding.lock().unwrap().insert(dir.to_owned());
    }

    /// The length and SHA-256 (hex) of what was uploaded to the discarded file `path`.
    pub fn sink_result(&self, path: &str) -> Option<(u64, String)> {
        self.state.sinks.lock().unwrap().get(path).cloned()
    }

    /// The path and the flags of every SFTP `open` the server has received, in order.
    pub fn opened(&self) -> Vec<(String, russh_sftp::protocol::OpenFlags)> {
        self.state.opened.lock().unwrap().clone()
    }

    /// The path and the permission bits of every SFTP `mkdir` the server has received, in order.
    pub fn mkdirs(&self) -> Vec<(String, Option<u32>)> {
        self.state.made_dirs.lock().unwrap().clone()
    }

    /// An `lsetstat@openssh.com` of `path` is refused with permission denied.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "only a test that needs Unix source modes uses it")
    )]
    pub fn refuse_lsetstat(&self, path: &str) {
        self.state.refused_lsetstats.lock().unwrap().insert(path.to_owned());
    }

    /// `path` is shown with no permission bits, and so no file type, once it exists.
    pub fn hide_mode_of(&self, path: &str) {
        self.state.unshown_modes.lock().unwrap().insert(path.to_owned());
    }

    /// `path` is neither a regular file, a directory nor a symlink (a FIFO, say).
    pub fn add_special_file(&self, path: &str) {
        self.state.specials.lock().unwrap().insert(path.to_owned());
    }

    /// `path` is a file of `size` bytes whose byte at offset `o` is [`pattern_byte`]`(o)`.
    pub fn add_generated_file(&self, path: &str, size: u64) {
        self.state.generated.lock().unwrap().insert(path.to_owned(), size);
    }
}

impl Drop for TestSshd {
    fn drop(&mut self) {
        self.accept.abort();
        // Wakes every connection, which then ends.
        self.state.kill.notify_waiters();
        let setup_errors = std::mem::take(&mut *self.state.setup_errors.lock().unwrap());
        if !setup_errors.is_empty() {
            let message = format!("the test set the sshd up wrong: {}", setup_errors.join("; "));
            // A second panic while the test is already failing would abort the run.
            if std::thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}

async fn accept_loop(listener: std::net::TcpListener, state: Arc<State>) {
    let listener = TcpListener::from_std(listener).expect("the listener joins the runtime");
    let mut silent_streams = Vec::new();
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let index = state.connections.fetch_add(1, Ordering::SeqCst);
        if state.options.silent {
            // Held open until the server is dropped.
            silent_streams.push(stream);
            continue;
        }
        // One snapshot of the trusted pair per connection, so an `install` between accept and auth cannot pair the old
        // host key with the new client key.
        let (trusted_host, client) = {
            let trusted = state.trusted.lock().unwrap();
            (trusted.host.clone(), trusted.client.clone())
        };
        let host_key = if index < state.options.wrong_host_key_connections {
            state.bad.clone()
        } else {
            trusted_host
        };
        let config = Arc::new(Config {
            keys: vec![host_key],
            auth_rejection_time: Duration::ZERO,
            auth_rejection_time_initial: Some(Duration::ZERO),
            ..Config::default()
        });
        let connection = Connection {
            state: state.clone(),
            index,
            client,
            channels: HashMap::new(),
            held_opens: Vec::new(),
            drop_now: Arc::new(Notify::new()),
            reading_stdin: HashSet::new(),
            stalling: HashSet::new(),
        };
        // The session reads and writes a pipe that a proxy task joins to the TCP stream, so ending the proxy drops the
        // connection without a word.
        let (server_end, mut proxy_end) = tokio::io::duplex(64 * 1024);
        let drop_now = connection.drop_now.clone();
        let shutdown = state.clone();
        let mut tcp = stream;
        runtime::spawn(async move {
            tokio::select! {
                _ = tokio::io::copy_bidirectional(&mut tcp, &mut proxy_end) => {}
                () = drop_now.notified() => {}
                () = shutdown.kill.notified() => {}
                () = shutdown.reset.notified() => {
                    // Closing with a zero linger time sends `RST`, not `FIN`: the very thing under test.
                    #[allow(deprecated, reason = "SO_LINGER is how a test asks for a reset")]
                    let _ = tcp.set_linger(Some(Duration::ZERO));
                }
            }
        })
        .expect("the SSH runtime is running");
        runtime::spawn(async move {
            if let Ok(running) = russh::server::run_stream(config, server_end, connection).await {
                let _ = running.await;
            }
        })
        .expect("the SSH runtime is running");
    }
}

struct Connection {
    state: Arc<State>,
    index: usize,
    /// The client key trusted when this connection was accepted (see `accept_loop`).
    client: PublicKey,
    channels: HashMap<ChannelId, Channel<Msg>>,
    /// The unanswered replies of [`SshdOptions::hold_channel_opens`]: dropping one would answer it.
    held_opens: Vec<russh::server::ChannelOpenHandle>,
    /// Fired by the `drop-connection` script: the TCP connection is dropped without a word.
    drop_now: Arc<Notify>,
    /// Channels running `read-stdin`: they end when the client sends EOF.
    reading_stdin: HashSet<ChannelId>,
    /// Channels running `stall-on-data`: the first data the client sends on one stops the connection.
    stalling: HashSet<ChannelId>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.state.ended.store(true, Ordering::SeqCst);
        self.state.closed_notify.notify_waiters();
    }
}

impl Handler for Connection {
    type Error = russh::Error;

    async fn auth_password(&mut self, _user: &str, password: &str) -> Result<Auth, Self::Error> {
        let accepted = self.state.options.password.as_deref() == Some(password);
        Ok(if accepted { Auth::Accept } else { Auth::reject() })
    }

    async fn auth_publickey(&mut self, _user: &str, key: VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
        if let Some(hook) = self.state.on_login.lock().unwrap().as_mut() {
            hook();
        }
        let accepted = self.index >= self.state.options.rejected_key_connections
            && key.public_key.key_data() == self.client.key_data();
        Ok(if accepted { Auth::Accept } else { Auth::reject() })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if take(&self.state.drop_on_channels) {
            self.held_opens.push(reply);
            self.drop_now.notify_one();
            self.state.held.fetch_add(1, Ordering::SeqCst);
            self.state.held_notify.notify_waiters();
            return Ok(());
        }
        if self.state.options.hold_channel_opens {
            self.held_opens.push(reply);
            self.state.held.fetch_add(1, Ordering::SeqCst);
            self.state.held_notify.notify_waiters();
            return Ok(());
        }
        if take(&self.state.refuse_channels) {
            // A reply dropped unanswered sends `AdministrativelyProhibited`.
            return Ok(());
        }
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn channel_close(&mut self, channel: ChannelId, _session: &mut Session) -> Result<(), Self::Error> {
        self.state.closed.lock().unwrap().insert((self.index, channel));
        self.state.closed_notify.notify_waiters();
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(sftp) = (name == "sftp").then(|| self.channels.remove(&channel)).flatten() else {
            session.channel_failure(channel)?;
            return Ok(());
        };
        session.channel_success(channel)?;
        let state = self.state.clone();
        let drop_now = self.drop_now.clone();
        if state.options.openssh_sftp {
            runtime::spawn(serve_with_openssh(state, sftp.into_stream())).expect("the SSH runtime is running");
            return Ok(());
        }
        runtime::spawn(async move {
            let close_now = Arc::new(Notify::new());
            let server = fs::SftpFs::new(state.clone(), drop_now, close_now.clone());
            // The server reads and writes a pipe that a proxy task joins to the channel, so ending the proxy closes the
            // channel and nothing else.
            let (server_end, mut proxy_end) = tokio::io::duplex(64 * 1024);
            let mut channel = sftp.into_stream();
            runtime::spawn(async move {
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut channel, &mut proxy_end) => {}
                    () = close_now.notified() => {}
                }
            })
            .expect("the SSH runtime is running");
            russh_sftp::server::run(server_end, server).await;
        })
        .expect("the SSH runtime is running");
        Ok(())
    }

    async fn data(&mut self, channel: ChannelId, _data: &[u8], _session: &mut Session) -> Result<(), Self::Error> {
        if self.stalling.contains(&channel) {
            // The handler never returns: nothing more is read from the client, so no window is adjusted for it.
            self.state.held.fetch_add(1, Ordering::SeqCst);
            self.state.held_notify.notify_waiters();
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn channel_eof(&mut self, channel: ChannelId, session: &mut Session) -> Result<(), Self::Error> {
        if self.reading_stdin.remove(&channel) {
            session.data(
                channel,
                b"stdin ended
"
                .to_vec(),
            )?;
            session.exit_status_request(channel, 0)?;
            session.eof(channel)?;
            session.close(channel)?;
        }
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(hook) = self.state.on_exec.lock().unwrap().as_mut() {
            hook();
        }
        if take(&self.state.refuse_execs) {
            session.channel_failure(channel)?;
            return Ok(());
        }
        let command = String::from_utf8_lossy(data).into_owned();
        if command == "refuse-exec" {
            session.channel_failure(channel)?;
        } else {
            session.channel_success(channel)?;
        }
        let nth = {
            let mut commands = self.state.commands.lock().unwrap();
            commands.push((command.clone(), (self.index, channel)));
            commands.len() - 1
        };
        self.state.started.fetch_add(1, Ordering::SeqCst);
        self.state.started_notify.notify_waiters();
        self.state.closed_notify.notify_waiters();
        let handle = session.handle();
        let connection = self.index;
        if let Some(reply) = self.state.options.exec_replies.get(nth).cloned() {
            runtime::spawn(async move { answer(&handle, channel, &reply).await }).expect("the SSH runtime is running");
            return Ok(());
        }
        let words: Vec<&str> = command.split_whitespace().collect();
        match words.as_slice() {
            _ if self.state.options.hold_exec => {}
            // Stops this connection's loop: nothing is read or written from now on.
            ["freeze"] => std::future::pending::<()>().await,
            ["refuse-exec"] => {}
            ["drop-connection"] => {
                let _ = handle.data(channel, b"about to drop\n".to_vec()).await;
                self.drop_now.notify_one();
            }
            ["read-stdin"] => {
                self.reading_stdin.insert(channel);
            }
            ["stall-on-data"] => {
                self.stalling.insert(channel);
            }
            _ => {
                let state = self.state.clone();
                runtime::spawn(async move {
                    let _returned = ScriptReturn(state.clone());
                    script(state, handle, (connection, channel), command).await;
                })
                .expect("the SSH runtime is running");
            }
        }
        Ok(())
    }
}

/// Counts a script as returned when dropped, or records that it panicked, so a waiter fails instead of hanging.
struct ScriptReturn(Arc<State>);

impl Drop for ScriptReturn {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.script_panicked.store(true, Ordering::SeqCst);
        } else {
            self.0.returned.fetch_add(1, Ordering::SeqCst);
        }
        self.0.returned_notify.notify_waiters();
    }
}

/// Blocks until `ready` holds, re-checking it after each wake of `notify`. The `Notified` is enabled before the check,
/// so a notification between the check and the wait is not lost.
fn wait_until(notify: &Notify, ready: impl Fn() -> bool) {
    runtime::wait(async {
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if ready() {
                return;
            }
            notified.await;
        }
    })
}

/// Serves SFTP on `channel` with OpenSSH's `sftp-server`, started in the served directory. The server ends when the
/// client closes the channel, and the channel closes when the server ends.
async fn serve_with_openssh(state: Arc<State>, channel: impl AsyncRead + AsyncWrite + Unpin) {
    let mut command = tokio::process::Command::new(OPENSSH_SFTP_SERVER);
    if let Some(umask) = state.options.sftp_umask {
        command.arg("-u").arg(format!("{umask:03o}"));
    }
    let mut child = command
        .current_dir(&state.root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("OpenSSH's sftp-server starts");
    let mut stdin = child.stdin.take().expect("a piped stdin");
    let mut stdout = child.stdout.take().expect("a piped stdout");
    let (mut from_client, mut to_client) = tokio::io::split(channel);
    let requests = async move {
        let _ = tokio::io::copy(&mut from_client, &mut stdin).await;
        // Dropped, not shut down: closing the pipe is what ends the server.
        drop(stdin);
    };
    let replies = async move {
        let _ = tokio::io::copy(&mut stdout, &mut to_client).await;
        let _ = to_client.shutdown().await;
    };
    tokio::join!(requests, replies);
}

/// The 256-byte-value pattern, `len` bytes of it from `offset` on; `reversed` counts down instead of up.
fn pattern_chunk(offset: u64, len: usize, reversed: bool) -> Vec<u8> {
    (0..len as u64)
        .map(|i| {
            let value = ((offset + i) % 256) as u8;
            if reversed { 255 - value } else { value }
        })
        .collect()
}

/// Writes `mib` MiB of the pattern to `channel` (extended data stream 1 when `stderr`).
async fn write_pattern(handle: &russh::server::Handle, channel: ChannelId, mib: u64, stderr: bool) {
    const CHUNK: usize = 64 * 1024;
    let total = mib * 1024 * 1024;
    let mut offset = 0;
    while offset < total {
        let len = CHUNK.min((total - offset) as usize);
        let bytes = pattern_chunk(offset, len, stderr);
        let sent = if stderr {
            handle.extended_data(channel, 1, bytes).await.is_ok()
        } else {
            handle.data(channel, bytes).await.is_ok()
        };
        if !sent {
            return;
        }
        offset += len as u64;
    }
}

async fn finish(handle: &russh::server::Handle, channel: ChannelId, status: u32) {
    let _ = handle.exit_status_request(channel, status).await;
    let _ = handle.eof(channel).await;
    let _ = handle.close(channel).await;
}

async fn answer(handle: &russh::server::Handle, channel: ChannelId, reply: &ProbeReply) {
    let _ = handle.data(channel, reply.stdout.clone().into_bytes()).await;
    let _ = handle
        .extended_data(channel, 1, reply.stderr.clone().into_bytes())
        .await;
    match reply.end {
        ReplyEnd::Status(status) => finish(handle, channel, status).await,
        ReplyEnd::Signal(name) => end_by_signal(handle, channel, name, false).await,
        ReplyEnd::NoStatus => {
            let _ = handle.close(channel).await;
        }
    }
}

async fn end_by_signal(handle: &russh::server::Handle, channel: ChannelId, name: &str, core: bool) {
    let sig = match name {
        "SEGV" => Sig::SEGV,
        "KILL" => Sig::KILL,
        other => Sig::Custom(other.to_owned()),
    };
    let _ = handle
        .exit_signal_request(channel, sig, core, String::new(), String::new())
        .await;
    let _ = handle.close(channel).await;
}

async fn script(state: Arc<State>, handle: russh::server::Handle, key: ChannelKey, command: String) {
    let (_, channel) = key;
    // A shell runs its script: one of the commands above if it is one, else it succeeds, as a shell whose script this
    // server cannot run.
    let (command, shell) = match command.split_once(char::is_whitespace) {
        Some((program @ ("sh" | "bash"), rest)) => match rest.trim_start().strip_prefix("-c") {
            Some(script) => (script.trim_start().to_owned(), Some(program)),
            None => (command, None),
        },
        _ => (command, None),
    };
    if command.contains(READY_PROBE) && !state.options.ready_probes.is_empty() {
        let replies = &state.options.ready_probes;
        let reply = &replies[state.probes.fetch_add(1, Ordering::SeqCst).min(replies.len() - 1)];
        answer(&handle, channel, reply).await;
        return;
    }
    let words: Vec<&str> = command.split_whitespace().collect();
    if let ["cloud-init", "status", "--wait", "--format", "json"] = words.as_slice()
        && let Some((code, reply)) = &state.options.cloud_init
    {
        let _ = handle.data(channel, reply.clone().into_bytes()).await;
        finish(&handle, channel, *code).await;
        return;
    }
    match words.as_slice() {
        ["exit", n] => finish(&handle, channel, n.parse().expect("exit takes a number")).await,
        ["say-error-and-exit-125"] => {
            let _ = handle.data(channel, b"devvm-error: x: y\n".to_vec()).await;
            finish(&handle, channel, 125).await;
        }
        ["signal", name, rest @ ..] => {
            end_by_signal(&handle, channel, name, rest.first() == Some(&"core")).await;
        }
        ["close-no-status"] => {
            let _ = handle.close(channel).await;
        }
        ["pattern", mib] => {
            let mib = mib.parse().expect("pattern takes MiB");
            tokio::join!(
                write_pattern(&handle, channel, mib, false),
                write_pattern(&handle, channel, mib, true)
            );
            finish(&handle, channel, 0).await;
        }
        ["stdout-mib", mib] => {
            write_pattern(&handle, channel, mib.parse().expect("stdout-mib takes MiB"), false).await;
            finish(&handle, channel, 0).await;
        }
        ["write-forever"] => {
            let chunk = vec![b'y'; 1024];
            loop {
                if state.closed.lock().unwrap().contains(&key) || handle.data(channel, chunk.clone()).await.is_err() {
                    return;
                }
            }
        }
        ["hold"] => {}
        ["status-then-marker"] => {
            let _ = handle.exit_status_request(channel, 7).await;
            let _ = handle
                .data(
                    channel,
                    b"marker
"
                    .to_vec(),
                )
                .await;
        }
        ["write-once-and-hold"] => {
            let _ = handle
                .data(
                    channel,
                    b"first
"
                    .to_vec(),
                )
                .await;
        }
        ["extended-data", stream] => {
            let stream = stream.parse().expect("extended-data takes a stream number");
            let _ = handle
                .extended_data(
                    channel,
                    stream,
                    b"on a stream of its own
"
                    .to_vec(),
                )
                .await;
            finish(&handle, channel, 0).await;
        }
        ["extended-data-and-hold", stream] => {
            let stream = stream.parse().expect("extended-data-and-hold takes a stream number");
            let _ = handle
                .extended_data(
                    channel,
                    stream,
                    b"on a stream of its own
"
                    .to_vec(),
                )
                .await;
        }
        ["status-then-extended-data", stream] => {
            let stream = stream.parse().expect("status-then-extended-data takes a stream number");
            let _ = handle
                .data(
                    channel,
                    b"before the status
"
                    .to_vec(),
                )
                .await;
            let _ = handle.exit_status_request(channel, 7).await;
            let _ = handle
                .extended_data(
                    channel,
                    stream,
                    b"on a stream of its own
"
                    .to_vec(),
                )
                .await;
            let _ = handle.close(channel).await;
        }
        ["echo", rest @ ..] => {
            let _ = handle.data(channel, format!("{}\n", rest.join(" ")).into_bytes()).await;
            finish(&handle, channel, 0).await;
        }
        _ if shell.is_some() => finish(&handle, channel, 0).await,
        _ => {
            let _ = handle
                .extended_data(
                    channel,
                    1,
                    format!("test sshd: unknown script `{command}`\n").into_bytes(),
                )
                .await;
            finish(&handle, channel, 127).await;
        }
    }
}

/// Finds a peer that never answers in well under a second (300 ms handshake bound). Against a live server that is a bet
/// on its speed: use only where the peer never answers.
pub const FAST_KEEPALIVE: Keepalive = Keepalive {
    interval: Duration::from_millis(100),
    max_missed: 2,
};

/// An address nothing listens on.
pub fn refused_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    listener.local_addr().expect("a bound address")
}

/// A server together with the keys it accepts, and what a client needs to reach it.
pub struct Rig {
    pub sshd: TestSshd,
    pub keys: InstanceKeys,
    pub serial_log: PathBuf,
}

impl Rig {
    /// A server for fresh keys; `home` holds the serial log the errors name.
    pub fn new(home: &Path) -> Rig {
        Rig::with(home, |_| {})
    }

    pub fn with(home: &Path, configure: impl FnOnce(&mut SshdOptions)) -> Rig {
        let keys = InstanceKeys::generate().unwrap();
        let mut options = SshdOptions {
            client_public: keys.client_public.clone(),
            ..SshdOptions::default()
        };
        configure(&mut options);
        Rig {
            sshd: TestSshd::start(options),
            keys,
            serial_log: home.join("serial.log"),
        }
    }

    pub fn target(&self) -> SshTarget {
        SshTarget {
            addr: self.sshd.addr(),
            user: "user".to_owned(),
            client_private: self.keys.client_private.clone(),
            host_public: self.sshd.host_public(),
            serial_log: self.serial_log.clone(),
        }
    }

    pub fn connect_with(&self, vm: VmExit, boot: Option<Deadline>) -> Result<SshSession, Error> {
        SshSession::connect(
            &self.target(),
            Keepalive::STANDARD,
            vm,
            boot.map(BootWait::from),
            &NullProgress,
        )
    }

    /// A session with no deadline and no VM to watch.
    pub fn connect(&self) -> SshSession {
        self.connect_with(VmExit::never(), None)
            .expect("the test server accepts the client")
    }
}
