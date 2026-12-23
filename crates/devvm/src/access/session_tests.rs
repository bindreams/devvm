use std::io::Write;
use std::path::Path;
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use futures::FutureExt;
use russh::keys::{HashAlg, PrivateKey, PublicKey};
use secrecy::{ExposeSecret, SecretString};

use crate::access::boot_log::{BootLog, DeadEnd};
use crate::access::keys::InstanceKeys;
use crate::access::session::{
    BootWaitEnd, ClientHandler, Connect, Context, DeadlineGate, Failure, Proof, RETRY_PAUSE, Transport, Watch,
    WatchEnd, connect_tcp, humanly, is_dead_end, is_not_started, is_vm_exited, not_started, vm_exited,
};
use crate::access::{
    Attempts, BootWait, Deadline, ExecEnd, Keepalive, PasswordTarget, RequestError, SshSession, SshTarget, VmExit,
    WaitError, runtime,
};
use crate::contain::VmProcess;
use crate::contain::contain_tests::Sleeper;
use crate::exit::{ExitStatus, ExitWidth};
use crate::guest::GuestOs;
use crate::guest::linux::LinuxGuest;
use crate::progress::NullProgress;
use crate::serial_log::serial_log_tests::append;
use crate::test_support::callers::in_every_caller_context;
use crate::test_support::fixtures::{ChannelProgress, MemoryProgress, unicode_home};
use crate::test_support::sshd::{FAST_KEEPALIVE as FAST, Rig, TestSshd, refused_addr};
use crate::{Error, ErrorKind, Result};

fn finished(session: &SshSession, command: &str) -> (ExitStatus, Vec<u8>, Vec<u8>) {
    let output = session.exec_collect(command).unwrap();
    (output.status, output.stdout, output.stderr)
}

fn fingerprint(public: &str) -> String {
    PublicKey::from_openssh(public)
        .unwrap()
        .fingerprint(HashAlg::Sha256)
        .to_string()
}

// Streams =============================================================================================================

#[skuld::test]
fn output_on_an_extended_data_stream_other_than_stderr_is_an_error_naming_it(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    let error = session.exec_collect("extended-data 2").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(error.message().contains("extended data stream 2"), "{error}");
    // Stream 1 is stderr, as ever.
    let output = session.exec_collect("extended-data 1").unwrap();
    assert_eq!(output.stderr, b"on a stream of its own\n");
}

#[skuld::test]
fn a_command_that_fails_before_a_status_has_its_channel_closed(#[fixture(unicode_home)] home: &Path) {
    // The guest command is still running; without the close it keeps its output pipe and blocks once the window fills.
    let rig = Rig::new(home);
    let session = rig.connect();
    let error = session.exec_collect("extended-data-and-hold 2").unwrap_err();
    assert!(error.message().contains("extended data stream 2"), "{error}");
    rig.sshd.wait_for_close_of("extended-data-and-hold 2");
}

#[skuld::test]
fn output_lost_after_the_exit_status_is_reported_with_the_status(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    match session.exec("status-then-extended-data 2", &mut out, &mut err).unwrap() {
        ExecEnd::FinishedWithLoss { status, lost } => {
            assert_eq!(
                status,
                ExitStatus::Code(7),
                "the status is not hidden by what came after"
            );
            assert!(lost.message().contains("extended data stream 2"), "{lost}");
        }
        other => panic!("{other:?}"),
    }
    // Collected into memory, the status and the output that came before the loss are kept, and the loss is carried.
    let output = session.exec_collect("status-then-extended-data 2").unwrap();
    assert_eq!(output.status, ExitStatus::Code(7));
    assert_eq!(output.stdout, b"before the status\n");
    let loss = output.loss.expect("the loss is carried with the output");
    assert!(loss.message().contains("extended data stream 2"), "{loss}");
}

// Exit mapping ========================================================================================================

#[skuld::test]
fn echo_round_trips_through_exec_collect(#[fixture(unicode_home)] home: &Path) {
    let output = Rig::new(home).connect().exec_collect("echo hello world").unwrap();
    assert!(output.loss.is_none(), "{:?}", output.loss);
    let (status, stdout, stderr) = (output.status, output.stdout, output.stderr);
    assert_eq!(status, ExitStatus::Code(0));
    assert_eq!(stdout, b"hello world\n");
    assert!(stderr.is_empty());
}

/// The guest command has no stdin, as with `ssh host cmd </dev/null`: one that reads it to the end ends.
#[skuld::test]
fn a_command_that_reads_stdin_sees_the_end_of_it(#[fixture(unicode_home)] home: &Path) {
    let output = Rig::new(home).connect().exec_collect("read-stdin").unwrap();
    assert_eq!(output.status, ExitStatus::Code(0));
    assert_eq!(output.stdout, b"stdin ended\n");
}

#[skuld::test]
fn exit_7_125_255_pass_through_unchanged(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    for code in [7, 125, 255] {
        let (status, ..) = finished(&session, &format!("exit {code}"));
        assert_eq!(status, ExitStatus::Code(code));
    }
    // A guest's own `devvm-error:` line and 125 are the guest's, not devvm's.
    let (status, stdout, _) = finished(&session, "say-error-and-exit-125");
    assert_eq!(status, ExitStatus::Code(125));
    assert_eq!(stdout, b"devvm-error: x: y\n");
}

#[skuld::test]
fn signal_death_segv_and_kill_map_to_signal(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    let (segv, ..) = finished(&session, "signal SEGV core");
    assert_eq!(
        segv,
        ExitStatus::Signal {
            name: "SEGV".to_owned(),
            core_dumped: true
        }
    );
    let (kill, ..) = finished(&session, "signal KILL");
    assert_eq!(
        kill,
        ExitStatus::Signal {
            name: "KILL".to_owned(),
            core_dumped: false
        }
    );
    assert_eq!(ExitWidth::LowByte.exit_code(&segv), 139);
    assert_eq!(ExitWidth::LowByte.exit_code(&kill), 137);
}

#[skuld::test]
fn closed_without_status_is_no_exit_status(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    let error = session.exec_collect("close-no-status").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NoExitStatus);
    assert_eq!(error.serial_log(), Some(rig.serial_log.as_path()), "{error}");
    assert_eq!(error.message().matches("serial log").count(), 1, "{error}");
    // The connection is fine afterwards.
    assert_eq!(finished(&session, "exit 0").0, ExitStatus::Code(0));
}

#[skuld::test]
fn mid_command_drop_is_connection_lost(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    let error = session.exec_collect("drop-connection").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains("drop-connection"), "{error}");
    assert_eq!(error.serial_log(), Some(rig.serial_log.as_path()), "{error}");
}

#[skuld::test]
fn a_frozen_peer_is_connection_lost_through_keepalive(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    // Takes ~20 s: the standard keepalive, because a faster one against a live server bets on its speed.
    let session = rig.connect();
    let error = session.exec_collect("freeze").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains("keepalive"), "{error}");
}

#[skuld::test]
fn all_256_byte_values_arrive_intact_on_both_streams(#[fixture(unicode_home)] home: &Path) {
    const MIB: usize = 4;
    let rig = Rig::new(home);
    let session = rig.connect();
    let (status, stdout, stderr) = finished(&session, &format!("pattern {MIB}"));
    assert_eq!(status, ExitStatus::Code(0));
    assert_eq!(stdout.len(), MIB << 20);
    assert_eq!(stderr.len(), MIB << 20);
    assert!(
        stdout.iter().enumerate().all(|(i, b)| *b == (i % 256) as u8),
        "stdout differs"
    );
    assert!(
        stderr.iter().enumerate().all(|(i, b)| *b == 255 - (i % 256) as u8),
        "stderr differs"
    );
}

#[skuld::test]
fn a_vm_exit_ends_a_running_exec_as_connection_lost(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let (fire, wait) = mpsc::channel::<()>();
    let vm = VmExit::when(move || wait.recv().map_err(|e| Error::new(ErrorKind::Internal, e.to_string()))).unwrap();
    let session = rig.connect_with(vm, None).unwrap();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| session.exec_collect("hold"));
        // The command is in flight on the server, so the exit ends a wait that is running, not one about to start.
        rig.sshd.wait_for_commands(1);
        fire.send(()).unwrap();
        let error = running.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
        assert!(error.message().contains("VM process exited"), "{error}");
        assert!(is_vm_exited(&error), "{error}");
        assert_eq!(error.serial_log(), Some(rig.serial_log.as_path()), "{error}");
    });
}

/// A real child process is the `VmExit` source: killed, it ends the command.
#[skuld::test]
fn a_process_exit_ends_a_running_exec_as_connection_lost(#[fixture(unicode_home)] home: &Path) {
    let sleeper = Sleeper::spawn();
    let process = VmProcess::attach(&sleeper.record())
        .unwrap()
        .expect("the sleeper is alive");
    let rig = Rig::new(home);
    let session = rig.connect_with(VmExit::watch(process).unwrap(), None).unwrap();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| session.exec_collect("hold"));
        rig.sshd.wait_for_commands(1);
        sleeper.finish();
        let error = running.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
        assert!(error.message().contains("VM process exited"), "{error}");
    });
}

#[skuld::test]
fn a_vm_watcher_that_cannot_wait_ends_the_wait_with_its_reason(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let (fire, wait) = mpsc::channel::<()>();
    let vm = VmExit::when(move || {
        let _ = wait.recv();
        Err(Error::new(ErrorKind::Io, "the handle is gone"))
    })
    .unwrap();
    let session = rig.connect_with(vm, None).unwrap();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| session.exec_collect("hold"));
        rig.sshd.wait_for_commands(1);
        fire.send(()).unwrap();
        let error = running.join().unwrap().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
        assert!(error.message().contains("the handle is gone"), "{error}");
        assert!(!error.message().contains("VM process exited"), "{error}");
        assert!(
            !is_vm_exited(&error),
            "a VM that cannot be watched is not one that exited: {error}"
        );
    });
}

#[skuld::test]
fn a_keepalive_that_tolerates_no_missed_probe_is_refused(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let ka = Keepalive {
        interval: Duration::from_millis(100),
        max_missed: 0,
    };
    let error = SshSession::connect(&rig.target(), ka, VmExit::never(), None, &NullProgress)
        .err()
        .expect("the connect fails");
    assert_eq!(error.kind(), ErrorKind::Internal, "{error}");
    assert!(error.message().contains("max_missed"), "{error}");
    assert_eq!(rig.sshd.connections(), 0, "refused before any connection");
}

#[skuld::test]
fn the_disconnect_hook_keeps_the_reason_that_ended_the_connection_first(#[fixture(unicode_home)] home: &Path) {
    use russh::client::{DisconnectReason, Handler};

    let rig = Rig::new(home);
    let pinned = PublicKey::from_openssh(&rig.target().host_public).unwrap();
    let transport = Transport::new();
    transport.end("the stream ended".to_owned());
    let mut handler = ClientHandler {
        pinned: Some(pinned),
        transport: transport.clone(),
    };
    crate::access::runtime::run("running the disconnect hook", async move {
        handler
            .disconnected(DisconnectReason::Error(russh::Error::KeepaliveTimeout))
            .await
    })
    .unwrap()
    .unwrap_err();
    assert_eq!(transport.ended.borrow().as_deref(), Some("the stream ended"));
}

#[skuld::test]
fn a_time_bound_that_would_overflow_or_never_fire_is_refused_naming_it() {
    let keepalive = |interval, max_missed| Keepalive { interval, max_missed }.handshake_bound().map(drop);
    let boot = |limit| Deadline::start(limit).map(drop);
    // Every configurable bound: (what is set, the result of setting it, the name the refusal must carry).
    let refused = [
        ("keepalive interval of 0", keepalive(Duration::ZERO, 3), "interval"),
        (
            "keepalive max_missed of 0",
            keepalive(Duration::from_secs(1), 0),
            "max_missed",
        ),
        (
            "keepalive interval of Duration::MAX",
            keepalive(Duration::MAX, 3),
            "handshake bound",
        ),
        (
            "keepalive max_missed of u32::MAX",
            keepalive(Duration::from_secs(1), u32::MAX),
            "handshake bound",
        ),
        ("boot limit of Duration::MAX", boot(Duration::MAX), "time limit"),
    ];
    for (what, result, name) in refused {
        let error = result.err().unwrap_or_else(|| panic!("{what} is accepted"));
        assert_eq!(error.kind(), ErrorKind::Internal, "{what}: {error}");
        assert!(error.message().contains(name), "{what}: {error}");
    }
    // A boot limit of 0 is not degenerate: the deadline has passed and the wait ends at once, naming the limit.
    assert!(boot(Duration::ZERO).is_ok());
}

// Connecting ==========================================================================================================

#[skuld::test]
fn connect_retries_while_refused_and_stops_when_the_vm_exits(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let mut target = rig.target();
    target.addr = refused_addr();
    let (progress, messages) = ChannelProgress::new();
    let (fire, wait) = mpsc::channel::<()>();
    let vm = VmExit::when(move || wait.recv().map_err(|e| Error::new(ErrorKind::Internal, e.to_string()))).unwrap();
    let error = std::thread::scope(|scope| {
        let connecting = scope.spawn(|| {
            SshSession::connect(
                &target,
                Keepalive::STANDARD,
                vm,
                Some(Deadline::start(Duration::from_secs(3600)).unwrap().into()),
                &*progress,
            )
        });
        // A refusal is retried: the first one is reported as progress, and the connect is still going.
        let message = messages.recv().unwrap();
        assert!(message.contains("waiting for SSH"), "{message}");
        fire.send(()).unwrap();
        connecting.join().unwrap().err().expect("the connect fails")
    });
    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains("VM process exited"), "{error}");
    assert!(error.message().contains(&target.addr.to_string()), "{error}");
}

#[skuld::test]
fn a_connect_without_a_boot_bound_to_a_peer_that_accepts_and_never_speaks_ends_in_connection_lost_naming_the_address_and_the_bound(
    #[fixture(unicode_home)] home: &Path,
) {
    let rig = Rig::with(home, |options| options.silent = true);
    let error = SshSession::connect(&rig.target(), FAST, VmExit::never(), None, &NullProgress)
        .err()
        .expect("the connect fails");
    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains(&rig.sshd.addr().to_string()), "{error}");
    assert!(error.message().contains("handshake bound"), "{error}");
    assert_eq!(error.serial_log(), Some(rig.serial_log.as_path()), "{error}");
}

#[skuld::test]
fn a_connect_without_a_boot_bound_to_a_refused_port_is_connection_lost_at_once(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let mut target = rig.target();
    target.addr = refused_addr();
    let error = SshSession::connect(&target, Keepalive::STANDARD, VmExit::never(), None, &NullProgress)
        .err()
        .expect("the connect fails");
    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains(&target.addr.to_string()), "{error}");
}

#[skuld::test]
fn a_host_key_mismatch_is_retried_while_booting(#[fixture(unicode_home)] home: &Path) {
    // A server that fixes its key after three connections: the session comes up, so the mismatch was retried.
    let rig = Rig::with(home, |options| options.wrong_host_key_connections = 3);
    let session = rig
        .connect_with(
            VmExit::never(),
            Some(Deadline::start(Duration::from_secs(3600)).unwrap()),
        )
        .expect("the key is right from the fourth connection on");
    assert_eq!(finished(&session, "exit 0").0, ExitStatus::Code(0));
    assert_eq!(rig.sshd.connections(), 4);
}

/// The macOS builder's login with `password` to `rig`'s server, whose host key devvm has never seen.
fn password_target(rig: &Rig, password: &str) -> PasswordTarget {
    PasswordTarget {
        addr: rig.sshd.addr(),
        user: "user".to_owned(),
        password: SecretString::from(password),
        serial_log: rig.serial_log.clone(),
    }
}

fn connect_with_password(target: &PasswordTarget) -> Result<SshSession> {
    SshSession::connect_with_password(target, Keepalive::STANDARD, VmExit::never(), None, &NullProgress)
}

#[skuld::test]
fn a_password_logs_in_whatever_host_key_the_guest_presents(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::with(home, |options| {
        options.password = Some("build-only".to_owned());
        options.wrong_host_key_connections = usize::MAX;
    });

    let session = connect_with_password(&password_target(&rig, "build-only")).expect("the password logs in");

    assert_eq!(finished(&session, "echo hi").1, b"hi\n");
}

#[skuld::test]
fn a_refused_password_is_named_and_not_shown(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::with(home, |options| options.password = Some("build-only".to_owned()));

    let error = connect_with_password(&password_target(&rig, "a-wrong-password"))
        .err()
        .expect("a wrong password logs in");

    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(
        error.message().contains("refused the password of user `user`"),
        "{error}"
    );
    assert!(!format!("{error:?}").contains("a-wrong-password"), "{error:?}");
}

#[skuld::test]
fn debug_output_of_a_password_target_does_not_hold_the_password() {
    let target = PasswordTarget {
        addr: "127.0.0.1:22".parse().unwrap(),
        user: "user".to_owned(),
        password: SecretString::from("BUILD-ONLY-PASSWORD"),
        serial_log: std::path::PathBuf::from("serial.log"),
    };
    let shown = format!("{target:?}");
    assert!(!shown.contains("BUILD-ONLY-PASSWORD"), "{shown}");
}

#[skuld::test]
fn a_host_key_mismatch_is_final_without_a_boot_bound_and_names_both_fingerprints(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::with(home, |options| options.wrong_host_key_connections = usize::MAX);
    let error = rig
        .connect_with(VmExit::never(), None)
        .err()
        .expect("the connect fails");
    assert_eq!(error.kind(), ErrorKind::HostKey, "{error}");
    assert!(
        error.message().contains(&fingerprint(&rig.sshd.host_public())),
        "{error}"
    );
    assert!(
        error.message().contains(&fingerprint(&rig.sshd.wrong_host_public())),
        "{error}"
    );
    assert_eq!(rig.sshd.connections(), 1);
}

#[skuld::test]
fn a_rejected_client_key_is_retried_while_booting_and_final_otherwise(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::with(home, |options| options.rejected_key_connections = 3);
    let session = rig
        .connect_with(
            VmExit::never(),
            Some(Deadline::start(Duration::from_secs(3600)).unwrap()),
        )
        .expect("the key is accepted from the fourth connection on");
    assert_eq!(finished(&session, "exit 0").0, ExitStatus::Code(0));
    assert_eq!(rig.sshd.connections(), 4);

    let rig = Rig::with(home, |options| options.rejected_key_connections = 1);
    let error = rig
        .connect_with(VmExit::never(), None)
        .err()
        .expect("the connect fails");
    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(error.message().contains("`user`"), "{error}");
    assert!(error.message().contains("refused"), "{error}");
    assert_eq!(rig.sshd.connections(), 1);
}

#[skuld::test]
fn a_boot_bound_that_has_passed_ends_a_connect_naming_the_address_and_the_serial_log(
    #[fixture(unicode_home)] home: &Path,
) {
    // The server would refuse the host key for good, but the bound is over before any attempt has an answer.
    let rig = Rig::with(home, |options| options.wrong_host_key_connections = usize::MAX);
    let error = rig
        .connect_with(VmExit::never(), Some(Deadline::start(Duration::ZERO).unwrap()))
        .err()
        .expect("the connect fails");
    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains("it did not happen within 0s"), "{error}");
    assert!(error.message().contains(&rig.sshd.addr().to_string()), "{error}");
    assert_eq!(error.serial_log(), Some(rig.serial_log.as_path()), "{error}");
}

#[skuld::test]
fn the_boot_bound_ends_a_connect_with_the_failure_it_last_saw() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let connect = silent_peer_connect(Keepalive::STANDARD, &listener);
    let passes = || BootWaitEnd::Passed {
        limit: Duration::from_secs(90),
    };
    let awaiting = "waiting for SSH";

    let presented = "SHA256:presented".to_owned();
    let pinned = "SHA256:pinned".to_owned();
    let error = connect.not_up(
        Some(Failure::HostKey {
            presented: presented.clone(),
            pinned: pinned.clone(),
        }),
        awaiting,
        passes(),
    );
    let error = passed(error);
    assert_eq!(error.kind(), ErrorKind::HostKey, "{error}");
    assert!(error.message().contains(&presented), "{error}");
    assert!(error.message().contains(&pinned), "{error}");

    let rejected = Failure::Rejected {
        credential: "the client key",
        remaining: "publickey".to_owned(),
    };
    let error = passed(connect.not_up(Some(rejected), awaiting, passes()));
    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(error.message().contains("`user`"), "{error}");

    let refused = Failure::Tcp(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
    let error = passed(connect.not_up(Some(refused), awaiting, passes()));
    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains(&connect.ctx.addr.to_string()), "{error}");
    assert_eq!(error.serial_log(), Some(Path::new("serial.log")), "{error}");
    assert!(error.message().contains("within 1m 30s"), "{error}");
    assert!(!error.message().contains("it did not happen"), "{error}");
}

#[skuld::test]
fn a_boot_bound_that_passes_during_a_retry_carries_the_failure_of_the_attempt_before(
    #[fixture(unicode_home)] home: &Path,
) {
    // The server presents the wrong host key for good. The clock runs in real time until the first attempt has failed
    // and then stops, so the hour of the bound passes without anyone waiting for it, inside the retry that follows.
    let rig = Rig::with(home, |options| options.wrong_host_key_connections = usize::MAX);
    let connect = connect_to(Keepalive::STANDARD, rig.target());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let error = runtime
        .block_on(async {
            let limit = Duration::from_secs(3600);
            let (bound, _still) = deadline_at(limit, (tokio::time::Instant::now() + limit).into_std());
            let (messages, mut told) = tokio::sync::mpsc::unbounded_channel();
            let connecting = tokio::spawn(connect.until_up(bound.into(), messages));
            // `until_up` tells this in the same poll that records the failure, and the runtime has one thread: nothing
            // else runs in between.
            told.recv().await.expect("the connect tells that it is waiting");
            tokio::time::pause();
            connecting.await.unwrap()
        })
        .err()
        .expect("the connect fails");
    let error = passed(error);
    assert!(
        !error.message().contains("it did not happen"),
        "the bound ended the connect without the failure of the attempt before it: {error}"
    );
}

#[skuld::test]
fn the_connection_to_the_guest_sends_small_writes_at_once() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let stream = runtime
        .block_on(connect_tcp(listener.local_addr().unwrap()))
        .expect("the listener accepts");
    assert!(stream.nodelay().unwrap(), "Nagle's algorithm is on");
}

// The boot bound ======================================================================================================

/// The error of a wait that its deadline ended.
fn passed(failure: WaitError) -> Error {
    match failure {
        WaitError::OutOfTime(error) => error,
        WaitError::Failed(error) => panic!("ended before its deadline: {error}"),
    }
}

/// Moves a [`Deadline`] that waits already follow.
#[derive(Clone)]
pub(crate) struct LetsPass(tokio::sync::watch::Sender<Instant>);

impl LetsPass {
    /// The deadline passes now, for the waits in flight too.
    pub(crate) fn now(&self) {
        self.0.send_replace(Instant::now());
    }
}

/// A deadline of `limit` that is `at`.
fn deadline_at(limit: Duration, at: Instant) -> (Deadline, LetsPass) {
    let (sender, at) = tokio::sync::watch::channel(at);
    (Deadline { limit, at }, LetsPass(sender))
}

/// A deadline that passes when the test says so, after the event it waited for.
pub(crate) fn deadline_on_demand() -> (Deadline, LetsPass) {
    let hour = Duration::from_secs(3600);
    deadline_at(hour, Instant::now() + hour)
}

/// Returns once the sessions' timers have seen `deadline` pass: a wait on it that starts now ends at its first poll,
/// before anything a peer answers.
pub(crate) fn wait_until_passed(deadline: Deadline) {
    crate::access::runtime::run("waiting for the deadline", async move { deadline.passes().await }).unwrap();
}

/// Starts the boot bound of `session` now, as the engine does when it resumes the VM. The tests start it after the
/// connect, so how long the connect took cannot matter.
pub(crate) fn arm_boot_bound(session: &SshSession, limit: Duration) -> Deadline {
    let bound = Deadline::start(limit).unwrap();
    session.set_deadline(Some(bound.clone()));
    bound
}

/// The command is sent once its channel is open, so a bound that passes before says that nothing was run.
#[skuld::test]
fn a_command_whose_bound_passes_before_its_channel_is_open_has_not_started(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::with(home, |options| options.hold_channel_opens = true);
    let session = rig.connect_with(VmExit::never(), None).expect("connects");

    let error = std::thread::scope(|scope| {
        let running = scope.spawn(|| {
            session
                .open_exec("true")
                .and_then(|channel| channel.collect_answered_by(None))
        });
        rig.sshd.wait_for_held_request();
        arm_boot_bound(&session, Duration::ZERO);
        running.join().unwrap().unwrap_err()
    });

    let RequestError::NotSent(WaitError::OutOfTime(error)) = error else {
        panic!("{error:?}");
    };
    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(rig.sshd.commands().is_empty(), "{:?}", rig.sshd.commands());
}

/// The time between the two halves of an exec belongs to the bound of sending.
#[skuld::test]
fn a_command_whose_bound_passes_once_its_channel_is_open_is_not_sent(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    let (deadline, lets_pass) = deadline_on_demand();
    session.set_deadline(Some(deadline.clone()));
    let channel = session.open_exec("exit 0").unwrap();
    lets_pass.now();
    wait_until_passed(deadline);

    let error = channel.collect_answered_by(None).unwrap_err();

    assert!(
        matches!(error, RequestError::NotSent(WaitError::OutOfTime(_))),
        "{error:?}"
    );
    session.lift_deadline();
    session.exec_collect("exit 1").unwrap();
    assert_eq!(rig.sshd.commands(), ["exit 1"]);
}

/// A VM that ends between the two halves of an exec leaves nobody to send the command to again. One that can no longer be
/// watched may still run.
#[skuld::test]
fn a_command_whose_vm_ends_or_is_lost_sight_of_once_its_channel_is_open_is_not_sent(
    #[fixture(unicode_home)] home: &Path,
) {
    for exits in [true, false] {
        let home = &home.join(exits.to_string());
        std::fs::create_dir_all(home).unwrap();
        let rig = Rig::new(home);
        let (fire, wait) = mpsc::channel::<()>();
        let vm = VmExit::when(move || {
            wait.recv().unwrap();
            if exits {
                Ok(())
            } else {
                Err(Error::new(ErrorKind::Io, "the VM process cannot be waited on"))
            }
        })
        .unwrap();
        let session = rig.connect_with(vm, None).expect("connects");
        let channel = session.open_exec("exit 0").unwrap();
        fire.send(()).unwrap();
        let inner = session.inner.clone();
        runtime::run("the end of the watch", async move { inner.vm.gone().await }).unwrap();

        let error = channel.collect_answered_by(None).unwrap_err();

        match (&error, exits) {
            (RequestError::Unanswered(WaitError::Failed(error)), true) => assert!(is_vm_exited(error), "{error}"),
            (RequestError::NotSent(WaitError::Failed(error)), false) => {
                assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
                assert!(!is_vm_exited(error), "{error}");
            }
            _ => panic!("exits {exits}: {error:?}"),
        }
        drop(session);
        rig.sshd.channels_closed_by_the_end();
        assert!(rig.sshd.commands().is_empty(), "{:?}", rig.sshd.commands());
    }
}

#[skuld::test]
fn an_exec_channel_that_is_dropped_unused_is_closed(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();

    drop(session.open_exec("exit 0").unwrap());
    drop(session);

    assert_eq!(rig.sshd.channels_closed_by_the_end(), 1);
    assert!(rig.sshd.commands().is_empty(), "{:?}", rig.sshd.commands());
}

/// The deadline that `session` is under.
fn deadline_of(session: &SshSession) -> Option<Deadline> {
    session
        .inner
        .deadline
        .0
        .borrow()
        .as_ref()
        .map(|wait| wait.deadline.clone())
}

/// What a request is sent under until its sender says otherwise: a session without it could wait for ever on a server
/// that opens no channel.
#[skuld::test]
fn a_session_is_under_the_deadline_of_the_attempts_that_made_it(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let until_up = |deadline: Deadline| Attempts::UntilUp(deadline.into());
    let kinds: [(&str, &dyn Fn(Deadline) -> Attempts); 2] = [("once", &Attempts::Once), ("until up", &until_up)];
    for (kind, attempts) in kinds {
        let (deadline, _still) = deadline_on_demand();

        let session = SshSession::connect_by(
            &rig.target(),
            FAST,
            VmExit::never(),
            attempts(deadline.clone()),
            &NullProgress,
        )
        .unwrap_or_else(|e| panic!("{kind}: {e:?}"));

        let kept = deadline_of(&session).as_ref().map(Deadline::at);
        assert_eq!(kept, Some(deadline.at()), "{kind}");
    }
    let running = rig.connect();
    assert!(
        deadline_of(&running).is_none(),
        "one attempt at a guest that is up leaves no deadline"
    );
}

/// The session's bound covers sending the command, and the answer's covers its status: the command below never ends, and
/// only the second has passed.
#[skuld::test]
fn the_bound_of_the_answer_takes_over_once_the_command_is_sent(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    arm_boot_bound(&session, Duration::from_secs(3600));

    let error = session
        .open_exec("hold")
        .unwrap()
        .collect_answered_by(Some(Deadline::start(Duration::ZERO).unwrap()))
        .unwrap_err();

    assert!(
        matches!(error, RequestError::Unanswered(WaitError::OutOfTime(_))),
        "the command was sent: {error:?}"
    );
}

/// A bound that has passed ends nothing once it is replaced.
#[skuld::test]
fn the_bound_of_sending_does_not_end_the_wait_for_the_answer(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    arm_boot_bound(&session, Duration::from_secs(3600));

    session.open_exec("exit 0").unwrap().collect_answered_by(None).unwrap();

    let bound = deadline_of(&session);
    assert!(bound.is_none(), "{bound:?}");
}

#[skuld::test]
fn a_booting_session_ends_a_hung_exec_at_the_boot_bound(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let one_hour = Duration::from_secs(3600);
    let session = rig
        .connect_with(VmExit::never(), Some(Deadline::start(one_hour).unwrap()))
        .expect("connects within the bound");
    // The bound a connect was given is the session's.
    assert_eq!(deadline_of(&session).map(|bound| bound.limit), Some(one_hour));
    arm_boot_bound(&session, Duration::from_millis(200));
    let error = session.exec_collect("hold").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(
        error.message().ends_with(&format!(
            "it did not happen within 200ms (serial log: {})",
            rig.serial_log.display()
        )),
        "{error}"
    );
    assert!(error.message().contains("hold"), "{error}");
    assert_eq!(error.serial_log(), Some(rig.serial_log.as_path()), "{error}");
}

#[skuld::test]
fn a_duration_is_told_in_units_a_person_reads() {
    assert_eq!(humanly(Duration::from_secs(3600)), "1h");
    assert_eq!(humanly(Duration::from_secs(90)), "1m 30s");
    assert_eq!(humanly(Duration::from_millis(200)), "200ms");
    // Too long for a signed duration: still told, not refused.
    assert!(!humanly(Duration::MAX).is_empty());
}

#[skuld::test]
fn a_lost_connection_sets_the_serial_log_and_does_not_print_it_in_its_text() {
    let ctx = Context {
        addr: "127.0.0.1:22".parse().unwrap(),
        user: "user".to_owned(),
        serial_log: std::path::PathBuf::from("/x/serial.log"),
    };

    let error = ctx.lost("running a command", "the VM process exited");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost);
    assert_eq!(error.serial_log(), Some(Path::new("/x/serial.log")));
    assert_eq!(
        error.message(),
        "running a command: the VM process exited (serial log: /x/serial.log)"
    );
}

#[skuld::test]
fn a_vm_that_cannot_be_watched_names_the_failed_wait_and_keeps_its_source() {
    let ctx = Context {
        addr: "127.0.0.1:22".parse().unwrap(),
        user: "user".to_owned(),
        serial_log: std::path::PathBuf::from("/x/serial.log"),
    };
    let wait = Error::io(
        ErrorKind::Io,
        "cannot wait on the VM process",
        std::io::Error::other("access denied"),
    );

    let error = ctx.vm_ended("running a command", &WatchEnd::Unwatched(wait));

    assert_eq!(error.kind(), ErrorKind::ConnectionLost);
    assert_eq!(error.serial_log(), Some(Path::new("/x/serial.log")));
    assert_eq!(
        error.message(),
        "running a command: it cannot be told whether the VM process is still running \
         (io: cannot wait on the VM process: access denied) (serial log: /x/serial.log)"
    );
    let source = std::error::Error::source(&error).expect("the wait's source");
    assert_eq!(source.to_string(), "access denied");
}

/// A connect to `target`, with no VM to watch and no boot bound.
fn connect_to(ka: Keepalive, target: SshTarget) -> Connect {
    Connect {
        proof: Proof::Key {
            pinned: PublicKey::from_openssh(&target.host_public).unwrap(),
            key: Arc::new(PrivateKey::from_openssh(target.client_private.expose_secret()).unwrap()),
        },
        ka,
        vm: VmExit::never(),
        attempts: Attempts::once(ka).unwrap(),
        ctx: Context {
            addr: target.addr,
            user: target.user.clone(),
            serial_log: target.serial_log.clone(),
        },
    }
}

/// A connect to a peer that accepts the connection and never speaks, on virtual time: the bounds below pass at once.
fn silent_peer_connect(ka: Keepalive, listener: &std::net::TcpListener) -> Connect {
    let keys = InstanceKeys::generate().unwrap();
    connect_to(
        ka,
        SshTarget {
            addr: listener.local_addr().unwrap(),
            user: "user".to_owned(),
            client_private: keys.client_private,
            host_public: keys.client_public,
            serial_log: std::path::PathBuf::from("serial.log"),
        },
    )
}

#[skuld::test]
fn the_handshake_bound_is_told_in_units_a_person_reads() {
    // The kernel completes the TCP handshake of a listener that never accepts, so the peer is silent after it.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let ka = Keepalive {
        interval: Duration::from_secs(30),
        max_missed: 2,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let error = runtime
        .block_on(silent_peer_connect(ka, &listener).once(Deadline::start(ka.handshake_bound().unwrap()).unwrap()))
        .err()
        .expect("the connect fails");
    let error = passed(error);
    assert!(error.message().contains("handshake bound of 1m 30s"), "{error}");
}

#[skuld::test]
fn the_bound_of_the_last_failed_attempt_is_told_in_units_a_person_reads() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let connect = silent_peer_connect(Keepalive::STANDARD, &listener);
    let refused = Failure::Tcp(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
    let error = refused.into_error(&connect.ctx, Some(Duration::from_secs(90)));
    assert!(error.message().contains("within 1m 30s"), "{error}");
}

#[skuld::test]
fn a_command_in_flight_when_the_boot_bound_passes_has_its_channel_closed(#[fixture(unicode_home)] home: &Path) {
    // The guard drops the wait for the command; the command keeps running on the guest, with an output pipe nobody reads,
    // unless the channel is closed.
    let rig = Rig::new(home);
    let session = rig
        .connect_with(
            VmExit::never(),
            Some(Deadline::start(Duration::from_secs(3600)).unwrap()),
        )
        .expect("connects within the bound");
    std::thread::scope(|scope| {
        let running = scope.spawn(|| session.exec_collect("hold"));
        rig.sshd.wait_for_commands(1);
        arm_boot_bound(&session, Duration::ZERO);
        let error = running.join().unwrap().unwrap_err();
        assert!(error.message().contains("it did not happen within 0s"), "{error}");
    });
    rig.sshd.wait_for_close_of("hold");
}

#[skuld::test]
fn a_finished_boot_is_no_longer_ended_by_the_boot_bound(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let (fire, wait) = mpsc::channel::<()>();
    let session = rig
        .connect_with(
            VmExit::when(move || wait.recv().map_err(|e| Error::new(ErrorKind::Internal, e.to_string()))).unwrap(),
            None,
        )
        .expect("connects");
    // A bound that has already passed: were it still armed, it would end the command at once.
    arm_boot_bound(&session, Duration::ZERO);
    session.lift_deadline();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| session.exec_collect("hold"));
        rig.sshd.wait_for_commands(1);
        fire.send(()).unwrap();
        let error = running.join().unwrap().unwrap_err();
        assert!(error.message().contains("VM process exited"), "{error}");
    });
}

#[skuld::test]
fn the_deadline_gate_follows_changes_while_a_wait_is_in_flight() {
    // Virtual time: the deadlines below pass without anyone waiting for them.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let gate = DeadlineGate::new(Deadline::start(Duration::from_secs(10)).unwrap().into());
        let mut passed = std::pin::pin!(gate.ended());
        let quiet = |seconds| tokio::time::sleep(Duration::from_secs(seconds));

        tokio::select! {
            _ = &mut passed => panic!("the bound passed early"),
            () = quiet(5) => {}
        }
        // Finishing the boot disarms the wait that is already in flight.
        gate.set(None);
        tokio::select! {
            _ = &mut passed => panic!("a finished boot was ended by its bound"),
            () = quiet(60) => {}
        }
        // A bound armed later governs it again, from its own deadline: `Deadline::start` reads the real clock, which
        // the paused one has left behind, so the bound is built on the virtual clock.
        let armed = tokio::time::Instant::now();
        let one_second = Duration::from_secs(1);
        let (second, _still) = deadline_at(one_second, (armed + one_second).into_std());
        gate.set(Some(second));
        tokio::select! {
            _ = &mut passed => panic!("the new bound passed before its deadline"),
            () = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
        let BootWaitEnd::Passed { limit } = passed.await else {
            panic!("there is no console to end the wait");
        };
        assert_eq!(limit, one_second);
        assert!(
            armed.elapsed() >= one_second,
            "the bound passed {:?} after it was armed",
            armed.elapsed()
        );
    });
}

// The console of a booting guest ======================================================================================

const PANIC: &[u8] =
    b"[    1.5] ---[ end Kernel panic - not syncing: Attempted to kill init! exitcode=0x00000100 ]---\r\n";

/// An hour for the boot of a Linux guest that writes `serial_log`.
fn watching(serial_log: &Path) -> BootWait {
    let hour = Deadline::start(Duration::from_secs(3600)).unwrap();
    let log = BootLog::new(serial_log, LinuxGuest.dead_end_of());
    BootWait::watching(hour, log, Arc::new(NullProgress))
}

fn connect_watching(rig: &Rig, wait: BootWait) -> Result<SshSession> {
    SshSession::connect(
        &rig.target(),
        Keepalive::STANDARD,
        VmExit::never(),
        Some(wait),
        &NullProgress,
    )
}

/// `error` is of a boot that ended in [`PANIC`], and names the serial log of `rig`.
fn assert_names_the_panic(error: &Error, rig: &Rig) {
    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(is_dead_end(error), "{error}");
    assert!(
        error
            .message()
            .contains("the guest kernel panicked: Attempted to kill init! exitcode=0x00000100"),
        "{error}"
    );
    assert_eq!(error.serial_log(), Some(rig.serial_log.as_path()), "{error}");
}

#[skuld::test]
fn a_dead_end_on_the_serial_log_ends_a_booting_connect_naming_it(#[fixture(unicode_home)] home: &Path) {
    // The server never presents the pinned key, so only the console can end this before the hour does.
    let rig = Rig::with(home, |options| options.wrong_host_key_connections = usize::MAX);
    append(&rig.serial_log, PANIC);

    let error = connect_watching(&rig, watching(&rig.serial_log))
        .err()
        .expect("the connect fails");

    assert_names_the_panic(&error, &rig);
    assert!(error.message().contains(&rig.sshd.addr().to_string()), "{error}");
}

#[skuld::test]
fn a_dead_end_ends_a_hung_exec_of_a_booting_session(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = connect_watching(&rig, watching(&rig.serial_log)).unwrap();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| session.exec_collect("hold"));
        rig.sshd.wait_for_commands(1);
        append(&rig.serial_log, PANIC);

        let error = running.join().unwrap().unwrap_err();

        assert_names_the_panic(&error, &rig);
        assert!(error.message().contains("hold"), "{error}");
    });
}

/// A caller that runs a command that did not start once more must not do so for a boot that cannot finish.
#[skuld::test]
fn a_dead_end_before_a_command_is_sent_is_told_as_one_and_not_as_a_command_to_run_again(
    #[fixture(unicode_home)] home: &Path,
) {
    let rig = Rig::with(home, |options| options.hold_channel_opens = true);
    let session = connect_watching(&rig, watching(&rig.serial_log)).unwrap();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| session.exec_collect("true"));
        rig.sshd.wait_for_held_request();
        append(&rig.serial_log, PANIC);

        let error = running.join().unwrap().unwrap_err();

        assert_names_the_panic(&error, &rig);
        assert!(!is_not_started(&error), "{error}");
    });
    assert!(rig.sshd.commands().is_empty(), "{:?}", rig.sshd.commands());
}

#[skuld::test]
fn a_dead_end_is_recognised_in_an_error_that_describes_it_again() {
    let ctx = Context {
        addr: refused_addr(),
        user: "user".to_owned(),
        serial_log: std::path::PathBuf::from("serial.log"),
    };
    let end = BootWaitEnd::DeadEnd(DeadEnd::FirmwareShell);
    let WaitError::Failed(error) = ctx.wait_ended("waiting", end) else {
        panic!("a dead end is no matter of time");
    };
    let read = Error::new(ErrorKind::Io, "the read failed");

    assert!(is_dead_end(&Error::naming(ErrorKind::Io, &error, |e| e.to_owned())));
    assert!(is_dead_end(
        &error
            .with_context(ErrorKind::Unavailable, "starting")
            .with_step("a step")
            .with_step_naming(&read, |read| read.to_owned())
    ));
}

#[skuld::test]
fn a_finished_boot_ignores_dead_end_text_written_after_it(#[fixture(unicode_home)] home: &Path) {
    let log = home.join("serial.log");
    let gate = DeadlineGate::new(watching(&log));
    let mut ended = std::pin::pin!(gate.ended());
    // Virtual time: the pause before the next read of the log passes at once.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::select! {
            biased;
            _ = &mut ended => panic!("an empty log ended the boot"),
            () = std::future::ready(()) => {}
        }
        // The wait is in flight and has read the empty log.
        gate.set(None);
        append(&log, PANIC);
        tokio::time::advance(2 * RETRY_PAUSE).await;
        tokio::select! {
            biased;
            _ = &mut ended => panic!("a finished boot was ended by its console"),
            _ = gate.ended() => panic!("a wait that began after the boot was ended by its console"),
            () = std::future::ready(()) => {}
        }
    });
}

/// The boot finishes, and its session is freed, while a wait reads the console, which then shows a dead end.
#[skuld::test]
fn a_boot_that_finishes_during_a_read_of_its_console_is_not_ended_by_what_was_read(
    #[fixture(unicode_home)] home: &Path,
) {
    static GATE: OnceLock<DeadlineGate> = OnceLock::new();
    let log = home.join("serial.log");
    append(&log, b"written after the boot\n");
    let wait = BootWait::watching(
        Deadline::start(Duration::from_secs(3600)).unwrap(),
        BootLog::new(&log, |line| {
            GATE.get().unwrap().set(None);
            Some(DeadEnd::KernelPanic(line.to_owned()))
        }),
        Arc::new(NullProgress),
    );
    let gate = GATE.get_or_init(|| DeadlineGate::new(wait));

    assert!(gate.ended().now_or_never().is_none());

    assert!(gate.0.borrow().is_none(), "the console was read");
}

#[skuld::test]
fn an_unreadable_serial_log_leaves_the_bound_in_charge_and_is_told_once_to_all_waits_of_the_boot(
    #[fixture(unicode_home)] home: &Path,
) {
    let progress = Arc::new(MemoryProgress::default());
    let (deadline, lets_pass) = deadline_on_demand();
    // A directory where the log should be: opening or reading it fails on every host.
    let log = BootLog::new(home, LinuxGuest.dead_end_of());
    let wait = BootWait::watching(deadline, log, progress.clone());
    let gate = DeadlineGate::new(wait.clone());
    let told = || {
        progress
            .messages()
            .iter()
            .filter(|note| note.contains("cannot read the serial log"))
            .count()
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();

    runtime.block_on(async {
        assert!(gate.ended().now_or_never().is_none());
        assert_eq!(told(), 1, "the wait of a session tells it: {:?}", progress.messages());
        assert!(wait.ended().now_or_never().is_none());
        assert_eq!(told(), 1, "{:?}", progress.messages());

        lets_pass.now();
        assert!(matches!(wait.ended().await, BootWaitEnd::Passed { .. }));
    });
}

#[skuld::test]
fn a_deadline_that_was_replaced_ends_nothing_though_it_has_passed_since() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    let after = |seconds| {
        let limit = Duration::from_secs(seconds);
        deadline_at(limit, (tokio::time::Instant::now() + limit).into_std()).0
    };
    runtime.block_on(async {
        // A `select!` with no order picks at random among what is ready: each round is a chance to pick wrong.
        for round in 0..64 {
            let gate = DeadlineGate::new(after(10).into());
            let mut passed = std::pin::pin!(gate.ended());
            assert!(passed.as_mut().now_or_never().is_none(), "round {round}: early");

            gate.set(Some(after(3600)));
            tokio::time::advance(Duration::from_secs(20)).await;

            let ended = passed.as_mut().now_or_never();
            assert!(
                ended.is_none(),
                "round {round}: ended by the deadline that was replaced"
            );
        }
    });
}

#[skuld::test]
fn a_refused_connect_keeps_the_error_of_the_connection_as_its_source() {
    let refused = Failure::Tcp(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
    let ctx = Context {
        addr: refused_addr(),
        user: "user".to_owned(),
        serial_log: std::path::PathBuf::from("serial.log"),
    };

    let error = Error::from(RequestError::not_sent(refused.into_error(&ctx, None)));

    let source = std::error::Error::source(&error).expect("a source");
    let source = source
        .downcast_ref::<std::io::Error>()
        .expect("the error of the connection");
    assert_eq!(source.kind(), std::io::ErrorKind::ConnectionRefused);
}

#[skuld::test]
fn only_an_error_marked_as_vm_exited_is_vm_exited() {
    let lost = Error::new(ErrorKind::ConnectionLost, "the VM process exited");

    assert!(!is_vm_exited(&lost));
    let marked = vm_exited(lost);
    assert!(is_vm_exited(&marked));
    assert_eq!(marked.kind(), ErrorKind::ConnectionLost, "the error keeps its kind");
}

#[skuld::test]
fn only_an_error_marked_as_not_started_is_not_started() {
    let lost = Error::new(ErrorKind::ConnectionLost, "the connection ended");

    assert!(!is_not_started(&lost));
    let marked = not_started(lost);
    assert!(is_not_started(&marked));
    assert_eq!(marked.kind(), ErrorKind::ConnectionLost, "the error keeps its kind");
}

#[skuld::test]
fn a_channel_the_server_refuses_is_not_started_and_names_the_refusal(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    rig.sshd.refuse_channel_opens(1);

    let error = session.exec_collect("echo refused").unwrap_err();

    assert!(is_not_started(&error), "{error}");
    assert_eq!(error.kind(), ErrorKind::Io, "the connection lives: {error}");
    assert!(error.message().contains("channel could not be opened"), "{error}");
    assert!(!error.message().contains("the connection ended"), "{error}");
    assert_eq!(error.serial_log(), Some(rig.serial_log.as_path()), "{error}");
    assert_eq!(error.message().matches("serial log").count(), 1, "{error}");
    assert_eq!(
        finished(&session, "exit 0").0,
        ExitStatus::Code(0),
        "the connection lives"
    );
}

#[skuld::test]
fn a_channel_that_cannot_open_on_an_ended_connection_is_a_lost_connection_and_not_started(
    #[fixture(unicode_home)] home: &Path,
) {
    let rig = Rig::new(home);
    let session = rig.connect();
    rig.sshd.drop_connections();
    while session.is_alive() {
        std::thread::yield_now();
    }

    let error = session.exec_collect("echo never").unwrap_err();

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(is_not_started(&error), "{error}");
}

#[skuld::test]
fn a_channel_open_that_fails_by_the_session_task_ending_is_a_lost_connection_before_the_end_is_recorded(
    #[fixture(unicode_home)] home: &Path,
) {
    // The task closes the handle's receiver before the handler records the end: a send error or a dropped reply is
    // read while the connection still looks up.
    let rig = Rig::new(home);
    let session = rig.connect();
    assert!(session.is_alive(), "no end is recorded yet");

    for cause in [russh::Error::SendError, russh::Error::Disconnect] {
        let text = cause.to_string();
        let error = session.inner.channel_not_opened("opening a channel", cause);

        assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{text}: {error}");
        assert!(
            !error.message().contains("while the connection is up"),
            "{text}: {error}"
        );
        let source = std::error::Error::source(&error).expect("the cause is kept");
        assert_eq!(source.to_string(), text);
    }
}

#[skuld::test]
fn a_vm_exit_while_the_sftp_subsystem_opens_is_not_marked_as_not_started(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let (fire, wait) = mpsc::channel::<()>();
    let vm = VmExit::when(move || wait.recv().map_err(|e| Error::new(ErrorKind::Internal, e.to_string()))).unwrap();
    let session = rig.connect_with(vm, None).unwrap();
    std::thread::scope(|scope| {
        // The server stops answering once it runs `freeze`, so the open cannot finish before the exit ends it.
        let frozen = scope.spawn(|| session.exec_collect("freeze"));
        rig.sshd.wait_for_commands(1);
        fire.send(()).unwrap();
        let error = session.sftp().err().expect("the VM exited");
        assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
        assert!(error.message().contains("VM process exited"), "{error}");
        assert!(
            !is_not_started(&error),
            "a new connection does not help a VM that exited: {error}"
        );
        frozen.join().unwrap().unwrap_err();
    });
}

/// The error of a guarded operation that never finishes, so only the guard's own arms end it.
fn guard_ended(session: &SshSession, watch: Watch) -> Error {
    let inner = session.inner.clone();
    runtime::run("the guard", async move {
        inner
            .guarded(
                "opening the SFTP subsystem",
                watch,
                std::future::pending::<Result<()>>(),
            )
            .await
    })
    .unwrap()
    .unwrap_err()
}

#[skuld::test]
fn a_connection_that_ended_marks_the_guards_error_only_before_the_start(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    // Recorded directly, so the connection stays up and only the guard's transport arm is ready.
    session.inner.transport.end("the connection was reset".to_owned());

    let before = guard_ended(&session, Watch::TransportBeforeStart);
    let during = guard_ended(&session, Watch::Transport);

    assert_eq!(before.kind(), ErrorKind::ConnectionLost, "{before}");
    assert!(is_not_started(&before), "{before}");
    assert_eq!(during.kind(), ErrorKind::ConnectionLost, "{during}");
    assert!(!is_not_started(&during), "{during}");
}

#[skuld::test]
fn a_vm_exit_is_not_marked_as_not_started_though_the_connection_ended_too(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let (fire, wait) = mpsc::channel::<()>();
    let vm = VmExit::when(move || wait.recv().map_err(|e| Error::new(ErrorKind::Internal, e.to_string()))).unwrap();
    let session = rig.connect_with(vm.clone(), None).unwrap();
    session.inner.transport.end("the connection was reset".to_owned());
    fire.send(()).unwrap();
    // Both ends are known when the guard starts; the VM's is the cause.
    runtime::wait(vm.gone());

    let error = guard_ended(&session, Watch::TransportBeforeStart);

    assert!(error.message().contains("VM process exited"), "{error}");
    assert!(!is_not_started(&error), "{error}");
}

// Host output =========================================================================================================

struct RefusesWrites;

impl Write for RefusesWrites {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "the reader is gone",
        ))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[skuld::test]
fn a_closed_host_output_closes_the_channel_and_returns_host_output_closed(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    let mut stderr = Vec::new();
    let end = session.exec("write-forever", &mut RefusesWrites, &mut stderr).unwrap();
    match end {
        ExecEnd::HostOutputClosed { error, status, .. } => {
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
            assert_eq!(status, None, "the command had not ended");
        }
        other => panic!("a command that never ends finished: {other:?}"),
    }
    // The server saw the channel close, so its `yes` loses its pipe.
    rig.sshd.wait_for_close_of("write-forever");
}

#[skuld::test]
fn a_closed_host_output_closes_the_channel_of_a_command_that_went_quiet(#[fixture(unicode_home)] home: &Path) {
    // `tail -f log | head -1`: the guest wrote once, the host output closed, and the guest says nothing more. Only the
    // close wakes the task that owns the channel.
    let rig = Rig::new(home);
    let session = rig.connect();
    let mut stderr = Vec::new();
    let end = session
        .exec("write-once-and-hold", &mut RefusesWrites, &mut stderr)
        .unwrap();
    assert!(matches!(end, ExecEnd::HostOutputClosed { status: None, .. }), "{end:?}");
    rig.sshd.wait_for_close_of("write-once-and-hold");
}

#[skuld::test]
fn a_write_that_fails_after_the_exit_status_arrived_keeps_the_status(#[fixture(unicode_home)] home: &Path) {
    // The marker follows the status on the wire, so the status has been read when the sink refuses the marker.
    let rig = Rig::new(home);
    let session = rig.connect();
    let mut stderr = Vec::new();
    let end = session
        .exec("status-then-marker", &mut RefusesWrites, &mut stderr)
        .unwrap();
    match end {
        ExecEnd::HostOutputClosed { error, status, .. } => {
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
            assert_eq!(status, Some(ExitStatus::Code(7)), "the command's result is not lost");
        }
        other => panic!("{other:?}"),
    }
}

/// A sink that drops every connection of `sshd` when it receives output.
struct DropsConnections<'a>(&'a TestSshd);

impl Write for DropsConnections<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.drop_connections();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[skuld::test]
fn an_exit_status_that_arrived_is_the_result_even_if_the_connection_dies_before_the_close(
    #[fixture(unicode_home)] home: &Path,
) {
    // The marker follows the status on the wire, so the status has been read when the sink sees the marker.
    let rig = Rig::new(home);
    let session = rig.connect();
    let mut stderr = Vec::new();
    let end = session
        .exec("status-then-marker", &mut DropsConnections(&rig.sshd), &mut stderr)
        .unwrap();
    match end {
        ExecEnd::Finished(status) => assert_eq!(status, ExitStatus::Code(7)),
        other => panic!("{other:?}"),
    }
}

/// A sink that runs `action` when it receives output.
struct RunsOnWrite<F: Fn()>(F);

impl<F: Fn()> Write for RunsOnWrite<F> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        (self.0)();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[skuld::test]
fn an_exit_status_that_arrived_is_the_result_and_the_vm_exit_after_it_is_the_loss(
    #[fixture(unicode_home)] home: &Path,
) {
    let rig = Rig::new(home);
    let (fire, wait) = mpsc::channel::<()>();
    let session = rig
        .connect_with(
            VmExit::when(move || wait.recv().map_err(|e| Error::new(ErrorKind::Internal, e.to_string()))).unwrap(),
            None,
        )
        .unwrap();
    let mut stderr = Vec::new();
    // The marker follows the status on the wire, so the status has been read when the sink sees the marker.
    let end = session
        .exec(
            "status-then-marker",
            &mut RunsOnWrite(|| {
                let _ = fire.send(());
            }),
            &mut stderr,
        )
        .unwrap();
    match end {
        ExecEnd::FinishedWithLoss { status, lost } => {
            assert_eq!(status, ExitStatus::Code(7));
            assert_eq!(lost.kind(), ErrorKind::ConnectionLost, "{lost}");
            assert!(lost.message().contains("VM process exited"), "{lost}");
        }
        other => panic!("{other:?}"),
    }
}

#[skuld::test]
fn an_exit_status_that_arrived_is_the_result_and_the_boot_bound_after_it_is_the_loss(
    #[fixture(unicode_home)] home: &Path,
) {
    let rig = Rig::new(home);
    let session = rig
        .connect_with(
            VmExit::never(),
            Some(Deadline::start(Duration::from_secs(3600)).unwrap()),
        )
        .unwrap();
    let mut stderr = Vec::new();
    let end = session
        .exec(
            "status-then-marker",
            &mut RunsOnWrite(|| {
                arm_boot_bound(&session, Duration::ZERO);
            }),
            &mut stderr,
        )
        .unwrap();
    match end {
        ExecEnd::FinishedWithLoss { status, lost } => {
            assert_eq!(status, ExitStatus::Code(7));
            assert_eq!(lost.kind(), ErrorKind::ConnectionLost, "{lost}");
            assert!(lost.message().contains("it did not happen within"), "{lost}");
        }
        other => panic!("{other:?}"),
    }
}

/// Counts flushes and refuses nothing.
#[derive(Default)]
struct CountsFlushes {
    flushes: usize,
}

impl Write for CountsFlushes {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flushes += 1;
        Ok(())
    }
}

#[skuld::test]
fn exec_flushes_both_host_writers_when_the_command_ends(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    let (mut out, mut err) = (CountsFlushes::default(), CountsFlushes::default());
    session.exec("echo hi", &mut out, &mut err).unwrap();
    assert!(out.flushes >= 1, "stdout was flushed {} times", out.flushes);
    assert!(err.flushes >= 1, "stderr was flushed {} times", err.flushes);
}

#[skuld::test]
fn a_write_that_fails_still_flushes_the_other_sink(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();

    // `echo` writes to stdout: stderr is the other sink.
    let mut err = CountsFlushes::default();
    let end = session.exec("echo hi", &mut RefusesWrites, &mut err).unwrap();
    assert!(matches!(end, ExecEnd::HostOutputClosed { .. }), "{end:?}");
    assert!(err.flushes >= 1, "stderr was flushed {} times", err.flushes);

    // `extended-data 1` writes to stderr: stdout is the other sink.
    let mut out = CountsFlushes::default();
    let end = session.exec("extended-data 1", &mut out, &mut RefusesWrites).unwrap();
    assert!(matches!(end, ExecEnd::HostOutputClosed { .. }), "{end:?}");
    assert!(out.flushes >= 1, "stdout was flushed {} times", out.flushes);
}

/// A sink whose flush fails.
struct FailsToFlush;

impl Write for FailsToFlush {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "the reader is gone",
        ))
    }
}

#[skuld::test]
fn a_flush_that_fails_at_the_end_is_a_closed_host_output_that_keeps_the_status(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    let mut stderr = Vec::new();
    let end = session.exec("echo hi", &mut FailsToFlush, &mut stderr).unwrap();
    match end {
        ExecEnd::HostOutputClosed { error, status, .. } => {
            assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
            assert_eq!(status, Some(ExitStatus::Code(0)), "the command's result is not lost");
        }
        other => panic!("{other:?}"),
    }
}

#[skuld::test]
fn a_command_that_failed_carries_the_flush_that_failed_with_it_and_both_sinks_are_flushed(
    #[fixture(unicode_home)] home: &Path,
) {
    let rig = Rig::new(home);
    let session = rig.connect();
    let mut err = CountsFlushes::default();
    let error = session
        .exec("close-no-status", &mut FailsToFlush, &mut err)
        .unwrap_err();
    assert_eq!(
        error.kind(),
        ErrorKind::NoExitStatus,
        "the command's failure stays the error: {error}"
    );
    assert!(
        error.message().contains("the reader is gone"),
        "the failed flush is carried: {error}"
    );
    assert!(err.flushes >= 1, "stderr is flushed after stdout's flush failed");

    let mut err = CountsFlushes::default();
    session.exec("echo hi", &mut FailsToFlush, &mut err).unwrap();
    assert!(err.flushes >= 1, "stderr is flushed after stdout's flush failed");
}

// The facade ==========================================================================================================

#[skuld::test]
fn connect_works_from_every_caller_context(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let target = rig.target();
    in_every_caller_context(move || {
        let session = SshSession::connect(&target, Keepalive::STANDARD, VmExit::never(), None, &NullProgress).unwrap();
        assert_eq!(session.exec_collect("exit 3").unwrap().status, ExitStatus::Code(3));
    });
}

#[skuld::test]
fn exec_collect_works_from_every_caller_context(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    in_every_caller_context(move || {
        assert_eq!(session.exec_collect("exit 3").unwrap().status, ExitStatus::Code(3));
    });
}

#[skuld::test]
fn an_sftp_call_works_from_every_caller_context(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let session = rig.connect();
    let sftp = session.sftp().unwrap();
    in_every_caller_context(move || {
        let _keep = &session;
        assert_eq!(sftp.home().unwrap(), "/");
    });
}

#[skuld::test]
fn sessions_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SshSession>();
    assert_send_sync::<VmExit>();
}

// The end of the connection, whichever way it comes ===================================================================

#[skuld::test]
fn the_handshake_bound_is_the_time_the_keepalive_needs_to_give_up(#[fixture(unicode_home)] _home: &Path) {
    // The peer is declared dead once more than `max_missed` probes went unanswered: the first probe goes out after one
    // silent interval, and the last allowed miss is followed by one more interval before the verdict.
    let ka = Keepalive {
        interval: Duration::from_millis(100),
        max_missed: 2,
    };
    assert_eq!(ka.handshake_bound().unwrap(), Duration::from_millis(300));
    assert_eq!(Keepalive::STANDARD.handshake_bound().unwrap(), Duration::from_secs(20));
}

#[skuld::test]
fn a_keepalive_whose_handshake_bound_overflows_is_refused(#[fixture(unicode_home)] home: &Path) {
    let rig = Rig::new(home);
    let too_many = Keepalive {
        interval: Duration::from_millis(100),
        max_missed: u32::MAX,
    };
    let too_long = Keepalive {
        interval: Duration::MAX,
        max_missed: 3,
    };
    for ka in [too_many, too_long] {
        assert!(ka.handshake_bound().is_err(), "{ka:?}");
        let error = SshSession::connect(&rig.target(), ka, VmExit::never(), None, &NullProgress)
            .err()
            .expect("the connect fails");
        assert_eq!(error.kind(), ErrorKind::Internal, "{error}");
        assert!(error.message().contains("handshake bound"), "{error}");
    }
    assert_eq!(rig.sshd.connections(), 0, "refused before any connection");
}

#[skuld::test]
fn a_reset_connection_ends_a_pending_sftp_request(#[fixture(unicode_home)] home: &Path) {
    // An `RST` makes russh end its session on a path that does not tell the handler (measured: `ENOTCONN` on Linux), so
    // the end of the connection must be seen at the stream, or a request in flight waits forever.
    let rig = Rig::with(home, |options| options.hold_realpath = true);
    let session = rig.connect();
    let sftp = session.sftp().unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| sender.send(sftp.home()).unwrap());
        rig.sshd.wait_for_held_request();
        rig.sshd.reset_connections();
        let error = receiver.recv().unwrap().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    });
}

#[skuld::test]
fn debug_output_of_a_target_does_not_hold_the_private_key() {
    let target = SshTarget {
        addr: "127.0.0.1:22".parse().unwrap(),
        user: "user".to_owned(),
        client_private: SecretString::from("CLIENT-PRIVATE-KEY-TEXT"),
        host_public: "ssh-ed25519 HOST-PUBLIC".to_owned(),
        serial_log: std::path::PathBuf::from("serial.log"),
    };
    let shown = format!("{target:?}");
    assert!(!shown.contains("CLIENT-PRIVATE-KEY-TEXT"), "{shown}");
    // What a failure is debugged by stays: where, as whom, what the guest must present.
    for kept in ["127.0.0.1:22", "user", "HOST-PUBLIC", "serial.log"] {
        assert!(shown.contains(kept), "{kept} in {shown}");
    }
}
