//! `QemuMachine` against a fake QMP server and a fake VM process (a real process, as the stand-in for QEMU): the paths
//! where QEMU exits, or the connection fails, at the wrong moment. Windows and macOS, like every test that freezes a process.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use super::QemuMachine;
use crate::Arch;
use crate::access::{RequestError, WaitError};
use crate::backend::contract::shut_down;
use crate::backend::fake::{ask_to_crash, ask_to_exit};
use crate::backend::qemu::qmp::qmp_tests::{Log, Server, Session, serve};
use crate::backend::{AwaitEndOutcome, KillOutcome, Machine, MachineRecord, RequestBounds};
use crate::contain::{Lifetime, VmProcess};
use crate::host::{self, ProcessWatch};
use crate::test_support::fake_vm;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::test_support::qemu::Sock;
use crate::test_support::refusing::{REFUSED, Refusing};
use crate::{Error, ErrorKind};

/// A fake VM, a control socket for it and the record that names both.
struct World {
    dir: PathBuf,
    sock: Sock,
    record: MachineRecord,
    /// The test's own handle on the VM process, to end it from a server script or at the end of the test.
    qemu: Arc<Mutex<VmProcess>>,
    /// A leftover file besides the socket's lock file.
    marker: PathBuf,
}

fn world(dir: &Path) -> World {
    let mut vm = fake_vm::spawn_frozen(host::current(), dir, Lifetime::DiesWithOwner).unwrap();
    vm.resume().unwrap();
    let sock = Sock::new();
    let marker = dir.join("leftover");
    std::fs::write(&marker, b"x").unwrap();
    let record = MachineRecord {
        process: vm.record().unwrap(),
        control: sock.endpoint.path().display().to_string(),
        ssh: Vec::new(),
        serial_log: dir.join("serial.log"),
        leftovers: vec![marker.clone(), sock.endpoint.lock_path(), sock.endpoint.hold_path()],
        claim: Some(sock.claim.clone()),
        no_reboot: false,
    };
    World {
        dir: dir.to_path_buf(),
        sock,
        record,
        qemu: Arc::new(Mutex::new(vm)),
        marker,
    }
}

impl World {
    fn handle(&self) -> VmProcess {
        VmProcess::attach(&self.record.process)
            .unwrap()
            .expect("the fake VM runs")
    }

    /// A machine found with `attach`, as another process sees one.
    fn attached(&self) -> QemuMachine {
        self.attached_watched(self.watch())
    }

    /// The host's watch on the VM process.
    fn watch(&self) -> Arc<dyn ProcessWatch> {
        host::current().watch_process(self.handle().id()).unwrap()
    }

    /// `attached`, with the process watch `watch`.
    fn attached_watched(&self, watch: Arc<dyn ProcessWatch>) -> QemuMachine {
        self.attached_reporting(watch, Arc::new(MemoryProgress::default()))
    }

    /// `attached_watched`, which reports to `progress`.
    fn attached_reporting(&self, watch: Arc<dyn ProcessWatch>, progress: Arc<MemoryProgress>) -> QemuMachine {
        let host = host::current();
        QemuMachine::attached(
            self.handle(),
            watch,
            self.record.clone(),
            self.sock.claim.clone(),
            host,
            progress,
        )
        .unwrap()
    }

    /// A machine this process launched and resumed, whose log is `log` and whose output begins at `log_from`.
    fn launched(&self, log: PathBuf, log_from: u64, host: &'static dyn host::Host) -> QemuMachine {
        let vm = self.handle();
        let id = vm.id();
        let mut machine = QemuMachine::launched(
            vm,
            host.watch_process(id).unwrap(),
            self.record.clone(),
            self.sock.claim.clone(),
            Vec::new(),
            log,
            log_from,
            Arch::Amd64,
            host,
            Arc::new(MemoryProgress::default()),
        );
        machine.resumed = true;
        machine
    }

    /// Ends the VM process, as QEMU exiting on its own does; returns after it has exited.
    fn end_qemu(&self) {
        self.qemu.lock().unwrap().kill().unwrap();
    }

    fn lock_file(&self) -> PathBuf {
        self.sock.endpoint.lock_path()
    }
}

/// Serves one client: runs `script`, ends the VM process, and closes the connection.
fn qemu_ends_after(world: &World, script: impl Fn(&mut Session) + Send + 'static) -> (Server, Log) {
    let qemu = world.qemu.clone();
    serve(world.sock.listen(), 1, move |session: &mut Session, _| {
        script(session);
        qemu.lock().unwrap().kill().unwrap();
    })
}

/// A running VM's answer to `query-status`.
fn answer_running(session: &mut Session) {
    session.answer(json!({ "status": "running", "running": true }));
}

/// Shuts `world`'s machine down against a server that runs `script` and then ends QEMU; the leftovers are removed.
fn shutdown_against(world: &World, script: impl Fn(&mut Session) + Send + 'static) {
    let (server, _) = qemu_ends_after(world, script);
    let mut machine = world.attached();

    shut_down(&mut machine).unwrap();

    server.join().unwrap();
    assert!(
        host::symlink_metadata_if_present(&world.marker).unwrap().is_none(),
        "the leftover was not removed"
    );
    assert!(
        host::symlink_metadata_if_present(&world.lock_file()).unwrap().is_none(),
        "the lock file was not removed"
    );
}

#[skuld::test]
fn qemu_gone_before_the_first_command_is_a_shutdown(#[fixture(unicode_home)] home: &Path) {
    shutdown_against(&world(home), |_| {});
}

#[skuld::test]
fn qemu_that_exits_after_the_status_query_is_a_shutdown(#[fixture(unicode_home)] home: &Path) {
    shutdown_against(&world(home), answer_running);
}

#[skuld::test]
fn qemu_that_exits_after_the_ack_is_a_shutdown(#[fixture(unicode_home)] home: &Path) {
    shutdown_against(&world(home), |session| {
        answer_running(session);
        session.answer(json!({}));
    });
}

/// A server for one session that acknowledges the powerdown and does nothing more.
fn acknowledges_and_stays_up(world: &World) -> Server {
    let (server, _) = serve(world.sock.listen(), 1, |session, _| {
        answer_running(session);
        session.answer(json!({}));
        assert!(session.command().is_none());
    });
    server
}

/// The guest took the request and stays up: the wait ends at its deadline, and a kill still ends the machine.
#[skuld::test]
fn a_guest_that_stays_up_after_the_ack_is_still_running_at_the_deadline(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let server = acknowledges_and_stays_up(&world);
    let mut machine = world.attached();
    machine.request_shutdown(RequestBounds::NONE, &mut || {}).unwrap();

    let outcome = machine.await_end_by(Instant::now()).unwrap();

    assert!(matches!(outcome, AwaitEndOutcome::StillRunning), "{outcome:?}");
    assert!(world.handle().is_alive().unwrap(), "the wait ended the VM");
    machine.kill(None).unwrap();
    server.join().unwrap();
}

#[skuld::test]
fn a_kill_between_the_request_and_the_wait_removes_the_lock_file(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let server = acknowledges_and_stays_up(&world);
    let mut machine = world.attached();
    machine.request_shutdown(RequestBounds::NONE, &mut || {}).unwrap();

    machine.kill(None).unwrap();

    server.join().unwrap();
    assert!(
        host::symlink_metadata_if_present(&world.lock_file()).unwrap().is_none(),
        "the lock file was not removed"
    );
}

/// The bounds of a request that is sent by `deadline`, and whose answer may take for ever.
fn sent_by(deadline: Instant) -> RequestBounds {
    RequestBounds {
        sent: Some(deadline),
        answered: None,
    }
}

/// `error` is of a request that ran out of time before it was sent. `TimedOut` is a stop's alone to report.
fn assert_out_of_time_unasked(error: &RequestError) {
    let RequestError::NotSent(WaitError::OutOfTime(error)) = error else {
        panic!("{error:?}");
    };
    assert_ne!(error.kind(), ErrorKind::TimedOut, "{error}");
}

/// The bound of sending covers the session until the request is written, and no further.
#[skuld::test]
fn the_reply_to_the_request_is_under_the_bound_of_the_answer(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let watch = Refusing::new(world.watch());
    let server = acknowledges_and_stays_up(&world);
    let mut machine = world.attached_watched(watch.watch());
    let sent = Instant::now() + Duration::from_secs(3600);

    machine.request_shutdown(sent_by(sent), &mut || {}).unwrap();

    assert_eq!(watch.deadlines(), [Some(sent), None]);
    machine.kill(None).unwrap();
    server.join().unwrap();
}

/// The caller hears of the request once the session is up and the VM's state is known, and before QEMU has the request.
#[skuld::test]
fn the_caller_is_told_between_connecting_and_the_request(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let told = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (at_server, commands) = (told.clone(), seen.clone());
    let (server, _) = serve(world.sock.listen(), 1, move |session, _| {
        for reply in [json!({ "status": "running", "running": true }), json!({})] {
            let (name, _) = session.command().expect("a command was expected");
            commands.lock().unwrap().push((name, at_server.load(Ordering::SeqCst)));
            session.reply(reply);
        }
        assert!(session.command().is_none());
    });
    let mut machine = world.attached();

    machine
        .request_shutdown(RequestBounds::NONE, &mut || {
            told.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();

    machine.kill(None).unwrap();
    server.join().unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        [("query-status".to_owned(), 0), ("system_powerdown".to_owned(), 1)],
        "how often the caller had been told at each command"
    );
}

/// The request was sent, so a reply that does not come in time is no failure to ask.
#[skuld::test]
fn a_request_whose_reply_does_not_come_in_time_is_a_request(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let (server, _) = serve(world.sock.listen(), 1, |session, _| {
        answer_running(session);
        session.expect_command("system_powerdown");
        assert!(session.command().is_none());
    });
    let mut machine = world.attached();

    machine
        .request_shutdown(
            RequestBounds {
                sent: None,
                answered: Some(Instant::now()),
            },
            &mut || {},
        )
        .unwrap();

    let outcome = machine.await_end_by(Instant::now()).unwrap();
    assert!(matches!(outcome, AwaitEndOutcome::StillRunning), "{outcome:?}");
    machine.kill(None).unwrap();
    server.join().unwrap();
}

/// QEMU accepts the session and answers nothing: the request ends at its deadline, and the guest was not asked.
#[skuld::test]
fn a_request_that_qemu_does_not_answer_ends_at_the_deadline(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let _listener = world.sock.listen();
    let mut machine = world.attached();

    let error = machine
        .request_shutdown(sent_by(Instant::now()), &mut || {})
        .unwrap_err();

    assert_out_of_time_unasked(&error);
}

/// Asks a machine whose QEMU stays alive to shut down, against a server that runs `script` with the link's `Refusing`
/// to lose the session with before the request has been sent: the guest was not asked, and the request says so at its
/// deadline.
fn assert_request_fails_while_qemu_lives(home: &Path, script: impl Fn(&mut Session, &Refusing) + Send + 'static) {
    let world = world(home);
    let watch = Refusing::new(world.watch());
    let seen_by_script = watch.clone();
    let (server, _) = serve(world.sock.listen(), 1, move |session, _| {
        script(session, &seen_by_script)
    });
    let mut machine = world.attached_watched(watch.watch());

    let error = machine
        .request_shutdown(sent_by(Instant::now() + Duration::from_secs(5)), &mut || {})
        .expect_err("nothing was sent");

    assert_out_of_time_unasked(&error);
    drop(machine);
    server.join().unwrap();
    world.end_qemu();
}

#[skuld::test]
fn a_session_lost_before_the_request_of_a_live_qemu_is_not_a_request(#[fixture(unicode_home)] home: &Path) {
    assert_request_fails_while_qemu_lives(home, |session, watch| lost_after(session, watch, "query-status"));
}

#[skuld::test]
fn a_request_that_cannot_be_written_to_a_live_qemu_is_not_a_request(#[fixture(unicode_home)] home: &Path) {
    assert_request_fails_while_qemu_lives(home, |session, watch| {
        session.expect_command("query-status");
        watch.fail_writes_with(std::io::ErrorKind::BrokenPipe);
        session.reply(json!({ "status": "running", "running": true }));
    });
}

/// The request reached QEMU, so a session lost under its reply is no failure to ask: the wait for the end tells.
#[skuld::test]
fn a_session_lost_under_the_reply_to_the_request_is_a_request(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let watch = Refusing::new(world.watch());
    let seen_by_script = watch.clone();
    let (server, _) = serve(world.sock.listen(), 1, move |session, _| {
        answer_running(session);
        lost_after(session, &seen_by_script, "system_powerdown");
    });
    let mut machine = world.attached_watched(watch.watch());

    machine.request_shutdown(RequestBounds::NONE, &mut || {}).unwrap();

    let outcome = machine.await_end_by(Instant::now()).unwrap();
    assert!(matches!(outcome, AwaitEndOutcome::StillRunning), "{outcome:?}");
    machine.kill(None).unwrap();
    server.join().unwrap();
}

/// Awaits the end of a machine without a session from its request, against a server that runs `script` while QEMU stays
/// alive: QEMU has stopped the VM, which ends the wait. That is a machine another process asked, as `start` finds after a
/// stop, and a launched one whose request had no answer. The wait has a deadline so that one that sees nothing fails here.
fn assert_a_stopped_vm_ends_the_wait(home: &Path, script: impl Fn(&mut Session) + Clone + Send + 'static) {
    for launched in [false, true] {
        let home = home.join(if launched { "launched" } else { "attached" });
        std::fs::create_dir_all(&home).unwrap();
        assert_a_stopped_vm_ends_the_wait_of(&home, launched, script.clone());
    }
}

fn assert_a_stopped_vm_ends_the_wait_of(home: &Path, launched: bool, script: impl Fn(&mut Session) + Send + 'static) {
    let world = world(home);
    let (server, _) = serve(world.sock.listen(), 1, move |session, _| {
        script(session);
        // QEMU is alive: the connection stays up until the client drops it.
        while session.command().is_some() {}
    });
    let mut machine = if launched {
        world.launched(home.join("qemu.log"), 0, host::current())
    } else {
        world.attached()
    };

    let outcome = machine.await_end_by(Instant::now() + Duration::from_secs(60));

    drop(machine);
    world.end_qemu();
    let error = outcome.expect_err("the VM never ends");
    server.join().unwrap();
    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(
        error
            .message()
            .starts_with("the VM stopped (io-error) while it was shutting down"),
        "{error}"
    );
    assert_eq!(error.serial_log(), Some(home.join("serial.log").as_path()), "{error}");
}

#[skuld::test]
fn a_vm_that_was_stopped_before_the_wait_for_its_end_is_unavailable(#[fixture(unicode_home)] home: &Path) {
    assert_a_stopped_vm_ends_the_wait(home, |session| {
        session.answer(json!({ "status": "io-error", "running": false }));
    });
}

#[skuld::test]
fn a_vm_that_stops_during_the_wait_for_its_end_is_unavailable(#[fixture(unicode_home)] home: &Path) {
    assert_a_stopped_vm_ends_the_wait(home, |session| {
        answer_running(session);
        session.event("STOP", None);
        session.answer(json!({ "status": "io-error", "running": false }));
    });
}

#[skuld::test]
fn the_end_of_a_vm_that_another_process_asked_to_shut_down_is_awaited(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let (server, _) = qemu_ends_after(&world, answer_running);
    let mut machine = world.attached();

    // QEMU ends once it was asked for its state; the time is for a wait that does not ask.
    let ended = machine.await_end_by(Instant::now() + Duration::from_secs(60));

    assert!(matches!(ended, Ok(AwaitEndOutcome::Ended)), "{ended:?}");

    server.join().unwrap();
    assert!(
        host::symlink_metadata_if_present(&world.lock_file()).unwrap().is_none(),
        "the lock file was not removed"
    );
}

/// The warning of a wait on `world`'s machine that cannot watch its connection to QEMU.
fn cannot_look(world: &World) -> String {
    format!(
        "cannot see whether QEMU has stopped the VM (cannot watch the connection to {}: {REFUSED}); going by its \
         process alone",
        world.sock.endpoint.path().display()
    )
}

/// Runs `wait` on a machine that another process asked to shut down, whose control session cannot be opened: the
/// connection to QEMU cannot be watched. QEMU ends once the machine has connected. Asserts that this is warned of once,
/// and returns what `wait` returned and whether QEMU's end had begun by then.
fn awaited_without_a_session<T>(home: &Path, wait: impl FnOnce(&mut QemuMachine) -> T) -> (T, bool) {
    let world = world(home);
    let listener = world.sock.listen();
    let watch = Refusing::new(world.watch());
    watch.refuse_link();
    let progress = Arc::new(MemoryProgress::default());
    let mut machine = world.attached_reporting(watch.watch(), progress.clone());
    let qemu = world.qemu.clone();
    let ending = Arc::new(AtomicBool::new(false));
    let begun = ending.clone();
    let server = std::thread::spawn(move || {
        let connection = listener.accept().unwrap();
        begun.store(true, Ordering::SeqCst);
        qemu.lock().unwrap().kill().unwrap();
        (listener, connection)
    });

    let outcome = wait(&mut machine);

    let ended = ending.load(Ordering::SeqCst);
    server.join().unwrap();
    assert_eq!(progress.warnings(), [cannot_look(&world)]);
    (outcome, ended)
}

#[skuld::test]
fn a_vm_whose_control_session_cannot_be_opened_is_awaited_by_its_process(#[fixture(unicode_home)] home: &Path) {
    let (outcome, ended) = awaited_without_a_session(home, |machine| machine.await_end());

    outcome.unwrap();
    assert!(ended, "the wait returned while QEMU was alive");
}

#[skuld::test]
fn a_vm_whose_control_session_cannot_be_opened_is_awaited_by_its_process_up_to_a_deadline(
    #[fixture(unicode_home)] home: &Path,
) {
    let (outcome, ended) = awaited_without_a_session(home, |machine| {
        machine.await_end_by(Instant::now() + Duration::from_secs(3600))
    });

    assert!(matches!(outcome, Ok(AwaitEndOutcome::Ended)), "{outcome:?}");
    assert!(ended, "the wait returned while QEMU was alive");
}

#[skuld::test]
fn a_vm_whose_control_session_cannot_be_opened_is_still_running_at_the_deadline(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let _listener = world.sock.listen();
    let watch = Refusing::new(world.watch());
    watch.refuse_link();
    let progress = Arc::new(MemoryProgress::default());
    let mut machine = world.attached_reporting(watch.watch(), progress.clone());

    let outcome = machine.await_end_by(Instant::now());

    assert!(matches!(outcome, Ok(AwaitEndOutcome::StillRunning)), "{outcome:?}");
    assert_eq!(progress.warnings(), [cannot_look(&world)]);
    assert!(
        host::symlink_metadata_if_present(&world.marker).unwrap().is_some(),
        "leftovers of a live machine were removed"
    );
    world.end_qemu();
}

/// The connection is never accepted, so no greeting comes before the deadline.
#[skuld::test]
fn a_session_that_does_not_open_in_time_is_passed_over_without_a_warning(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let _listener = world.sock.listen();
    let progress = Arc::new(MemoryProgress::default());
    let mut machine = world.attached_reporting(world.watch(), progress.clone());

    let outcome = machine.await_end_by(Instant::now());

    assert!(matches!(outcome, Ok(AwaitEndOutcome::StillRunning)), "{outcome:?}");
    assert_eq!(progress.warnings(), Vec::<String>::new());
    world.end_qemu();
}

#[skuld::test]
fn the_session_of_a_qemu_that_is_gone_is_passed_over_without_a_warning(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let progress = Arc::new(MemoryProgress::default());
    let mut machine = world.attached_reporting(world.watch(), progress.clone());
    world.end_qemu();

    machine.await_end().unwrap();

    assert_eq!(progress.warnings(), Vec::<String>::new());
}

/// Only a session that cannot be opened is passed over: what goes wrong on an open one is reported.
#[skuld::test]
fn an_error_of_an_open_session_ends_the_wait_as_an_error(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    // QEMU ends behind the bad line, so a wait that passes over the error returns too.
    let (server, _) = qemu_ends_after(&world, |session| {
        answer_running(session);
        session.send_raw(b"\xff\xfe\n");
    });
    let mut machine = world.attached();

    let outcome = machine.await_end_by(Instant::now() + Duration::from_secs(3600));

    server.join().unwrap();
    let error = outcome.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
}

#[skuld::test]
fn a_failed_request_with_qemu_gone_is_a_shutdown(#[fixture(unicode_home)] home: &Path) {
    // The request arrives, QEMU exits without a reply: the lost session finds QEMU gone.
    shutdown_against(&world(home), |session| {
        answer_running(session);
        session.expect_command("system_powerdown");
    });
}

#[skuld::test]
fn shutdown_of_a_machine_that_is_gone_removes_its_leftovers(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let mut machine = world.attached();
    world.end_qemu();

    shut_down(&mut machine).unwrap();

    assert!(
        host::symlink_metadata_if_present(&world.marker).unwrap().is_none(),
        "the leftover was not removed"
    );
}

/// Runs `script` against a machine whose QEMU stays alive, with the link's `Refusing` to make a loss with. A lost
/// session means QEMU is gone or going, so `shutdown` returns only once QEMU is gone: this ends the VM after the script
/// is done and checks that `shutdown` did not return before.
///
/// The loss is made on the client's link, never by the server closing: Windows can lose the end of the stream, so the
/// client would wait for it for ever. The script makes the link fail, then sends an event so that a read that is
/// blocked already returns.
fn shutdown_waits_for_the_exit_after(home: &Path, script: impl Fn(&mut Session, &Refusing) + Send + 'static) {
    let world = world(home);
    let watch = Refusing::new(world.watch());
    let seen_by_script = watch.clone();
    let (server, _) = serve(world.sock.listen(), 1, move |session, _| {
        script(session, &seen_by_script)
    });
    let mut machine = world.attached_watched(watch.watch());
    let exited = AtomicBool::new(false);

    let (result, exited_before_it_returned) = std::thread::scope(|scope| {
        let shutdown = scope.spawn(|| {
            let result = shut_down(&mut machine);
            (result, exited.load(Ordering::SeqCst))
        });
        server.wait().unwrap();
        exited.store(true, Ordering::SeqCst);
        world.end_qemu();
        shutdown.join().unwrap()
    });

    result.unwrap();
    assert!(exited_before_it_returned, "shutdown returned while QEMU was alive");
}

#[skuld::test]
fn shutdown_waits_for_the_exit_after_the_control_socket_closes_after_the_ack_while_qemu_lives(
    #[fixture(unicode_home)] home: &Path,
) {
    shutdown_waits_for_the_exit_after(home, |session, _| {
        answer_running(session);
        session.answer(json!({}));
    });
}

/// The client's reads fail as a reset connection does, after the server has seen the command `after`.
fn lost_after(session: &mut Session, watch: &Refusing, after: &str) {
    session.expect_command(after);
    watch.fail_reads_with(std::io::ErrorKind::ConnectionReset);
    session.event("RESUME", None);
}

#[skuld::test]
fn shutdown_waits_for_the_exit_after_the_control_socket_is_lost_before_the_status_reply(
    #[fixture(unicode_home)] home: &Path,
) {
    shutdown_waits_for_the_exit_after(home, |session, watch| lost_after(session, watch, "query-status"));
}

#[skuld::test]
fn shutdown_waits_for_the_exit_after_the_control_socket_is_lost_before_the_ack(#[fixture(unicode_home)] home: &Path) {
    shutdown_waits_for_the_exit_after(home, |session, watch| {
        answer_running(session);
        lost_after(session, watch, "system_powerdown");
    });
}

#[skuld::test]
fn shutdown_waits_for_the_exit_after_a_request_cannot_be_written_because_the_socket_closed(
    #[fixture(unicode_home)] home: &Path,
) {
    shutdown_waits_for_the_exit_after(home, |session, watch| {
        // The client's `query-status` is in; its next write, the request, fails as a closed socket's does.
        session.expect_command("query-status");
        watch.fail_writes_with(std::io::ErrorKind::BrokenPipe);
        session.reply(json!({ "status": "running", "running": true }));
    });
}

/// Shutdown of a machine whose QEMU stays alive, against a server that runs `script` once with the link's `Refusing`:
/// an error of `kind`, with the leftovers of the live machine kept, and no wait for a process that nothing was asked
/// to end. Returns the error.
fn shutdown_fails_while_qemu_lives(
    home: &Path,
    kind: ErrorKind,
    script: impl Fn(&mut Session, &Refusing) + Send + 'static,
) -> Error {
    let world = world(home);
    let watch = Refusing::new(world.watch());
    let seen_by_script = watch.clone();
    let (server, _) = serve(world.sock.listen(), 1, move |session, _| {
        script(session, &seen_by_script)
    });
    let mut machine = world.attached_watched(watch.watch());

    let error = shut_down(&mut machine).unwrap_err();

    assert_eq!(error.kind(), kind, "{error}");
    assert!(world.qemu.lock().unwrap().is_alive().unwrap(), "the VM was waited for");
    assert!(
        host::symlink_metadata_if_present(&world.marker).unwrap().is_some(),
        "leftovers of a live machine were removed"
    );
    drop(machine);
    server.join().unwrap();
    world.end_qemu();
    error
}

#[skuld::test]
fn a_vm_that_pauses_while_it_shuts_down_is_unavailable_and_names_its_serial_log_once(
    #[fixture(unicode_home)] home: &Path,
) {
    let error = shutdown_fails_while_qemu_lives(home, ErrorKind::Unavailable, |session, _| {
        answer_running(session);
        session.answer(json!({}));
        session.event("STOP", None);
        session.answer(json!({ "status": "io-error", "running": false }));
        // QEMU is alive: the connection stays up until the client drops it.
        while session.command().is_some() {}
    });

    assert!(
        error
            .message()
            .starts_with("the VM stopped (io-error) while it was shutting down"),
        "{error}"
    );
    assert_eq!(error.serial_log(), Some(home.join("serial.log").as_path()), "{error}");
    assert_eq!(error.message().matches("serial log").count(), 1, "{error}");
}

#[skuld::test]
fn a_request_that_cannot_be_written_for_a_reason_that_is_not_a_close_is_an_error_not_a_wait(
    #[fixture(unicode_home)] home: &Path,
) {
    shutdown_fails_while_qemu_lives(home, ErrorKind::Io, |session, watch| {
        session.expect_command("query-status");
        watch.fail_writes_with(std::io::ErrorKind::PermissionDenied);
        session.reply(json!({ "status": "running", "running": true }));
    });
}

#[skuld::test]
fn a_connection_error_that_is_not_a_close_is_reported_while_qemu_lives(#[fixture(unicode_home)] home: &Path) {
    shutdown_fails_while_qemu_lives(home, ErrorKind::Io, |session, _| {
        answer_running(session);
        session.expect_command("system_powerdown");
        session.send_raw(b"\xff\xfe\n");
        // QEMU is alive: the connection stays up until the test releases the server.
        while session.command().is_some() {}
    });
}

#[skuld::test]
fn reset_of_a_machine_that_exits_during_the_state_check_quotes_the_log(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    std::fs::write(world.dir.join("qemu.log"), "qemu: out of memory").unwrap();
    let qemu = world.qemu.clone();
    let clients = std::sync::atomic::AtomicUsize::new(0);
    let (server, _) = serve(world.sock.listen(), 2, move |session: &mut Session, _| {
        if clients.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            // An attached machine asks for its architecture first; aarch64 is one every host can reset.
            session.answer(json!({ "arch": "aarch64" }));
        } else {
            // QEMU dies on the state check.
            session.expect_command("query-status");
            qemu.lock().unwrap().kill().unwrap();
        }
    });
    let mut machine = world.attached();

    let error = machine.reset().unwrap_err();

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains("out of memory"), "{error}");
    drop(machine);
    server.join().unwrap();
}

#[skuld::test]
fn the_log_a_launched_machine_quotes_is_the_one_it_was_given(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let elsewhere = home.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let log = elsewhere.join("qemu.log");
    std::fs::write(&log, "qemu: could not open the disk").unwrap();
    let machine = world.launched(log, 0, host::current());

    let error = machine.exited(Error::new(ErrorKind::ConnectionLost, "gone"));

    assert!(error.message().contains("could not open the disk"), "{error}");
    world.end_qemu();
}

#[skuld::test]
fn the_log_an_attached_machine_quotes_is_beside_the_serial_log(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    std::fs::write(world.dir.join("qemu.log"), "qemu: out of memory").unwrap();
    let machine = world.attached();

    let error = machine.exited(Error::new(ErrorKind::ConnectionLost, "gone"));

    assert!(error.message().contains("out of memory"), "{error}");
    world.end_qemu();
}

#[skuld::test]
fn an_exited_machine_names_its_serial_log_before_the_output_it_quotes(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    std::fs::write(world.dir.join("qemu.log"), "qemu: out of memory").unwrap();
    let machine = world.attached();

    let error = machine.exited(Error::new(ErrorKind::ConnectionLost, "gone"));

    let serial_log = world.dir.join("serial.log");
    assert_eq!(error.serial_log(), Some(serial_log.as_path()), "{error}");
    assert!(
        error
            .message()
            .starts_with(&format!("QEMU exited: gone (serial log: {})\n", serial_log.display())),
        "{error}"
    );
    assert!(error.message().ends_with("\nqemu: out of memory"), "{error}");
    assert!(
        error.message().contains("\nQEMU's output ("),
        "the whole output, not its end: {error}"
    );
    assert_eq!(error.message().matches("serial log").count(), 1, "{error}");
    world.end_qemu();
}

/// Appends `text` to the file at `path`, as a launch of QEMU appends to its log.
fn append(path: &Path, text: &str) {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

#[skuld::test]
fn the_output_a_launched_machine_quotes_is_only_what_its_own_launch_printed(#[fixture(unicode_home)] home: &Path) {
    let world = world(home);
    let log = home.join("qemu.log");
    append(&log, "qemu: an earlier launch failed\n");
    let from = std::fs::metadata(&log).unwrap().len();
    append(&log, "qemu: this launch ran out of memory\n");
    let machine = world.launched(log, from, host::current());

    let error = machine.exited(Error::new(ErrorKind::ConnectionLost, "gone"));

    assert!(error.message().contains("this launch ran out of memory"), "{error}");
    assert!(!error.message().contains("an earlier launch"), "{error}");
    world.end_qemu();
}

/// A launched, resumed machine whose VM runs, whose log is `log` and whose output begins at `from`, and the fake VM's
/// port.
fn running_machine(home: &Path, log: PathBuf, from: u64) -> (QemuMachine, std::net::SocketAddr) {
    let (machine, addr, _) = running_machine_in(world(home), log, from);
    (machine, addr)
}

/// [`running_machine`] in `world`, whose control socket comes back.
fn running_machine_in(world: World, log: PathBuf, from: u64) -> (QemuMachine, std::net::SocketAddr, Sock) {
    let World {
        dir,
        qemu,
        record,
        sock,
        ..
    } = world;
    let vm = Arc::try_unwrap(qemu)
        .ok()
        .expect("nothing else holds the VM")
        .into_inner()
        .unwrap();
    let port = fake_vm::await_port(&vm, &dir);
    let host = host::current();
    let watch = host.watch_process(vm.id()).unwrap();
    let mut machine = QemuMachine::launched(
        vm,
        watch,
        record,
        sock.claim.clone(),
        Vec::new(),
        log,
        from,
        Arch::Amd64,
        host,
        Arc::new(MemoryProgress::default()),
    );
    machine.resumed = true;
    assert!(machine.try_wait().unwrap().is_none(), "the VM runs");
    (
        machine,
        std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port)),
        sock,
    )
}

/// When QEMU ends.
#[derive(Clone, Copy, Debug)]
enum Ends {
    /// Once it has acknowledged the request to power down.
    Acknowledged,
    /// Before it is asked.
    BeforeTheRequest,
    /// Without being asked over its control socket, as for a guest that is shut down by a command of its own.
    NotAsked,
}

/// Launches a QEMU that ends by `exits`, and gives `check` what the wait for its end returns: the wait without a limit,
/// then the one with a deadline on a new machine.
fn wait_for_end_of(
    home: &Path,
    ends: Ends,
    exits: fn(std::net::SocketAddr) -> crate::Result<()>,
    check: impl Fn(&str, &mut QemuMachine, crate::Result<()>),
) {
    for bounded in [false, true] {
        let row = format!("{ends:?}-{bounded}");
        let home = home.join(&row);
        std::fs::create_dir_all(&home).unwrap();
        let log = home.join("qemu.log");
        append(&log, "qemu: an earlier launch failed\n");
        let from = std::fs::metadata(&log).unwrap().len();
        append(&log, "qemu: this launch ran out of memory\n");
        let (mut machine, addr, sock) = running_machine_in(world(&home), log, from);
        let server = match ends {
            Ends::Acknowledged => Some(serve(sock.listen(), 1, move |session, _| {
                answer_running(session);
                session.answer(json!({}));
                exits(addr).unwrap();
            })),
            Ends::BeforeTheRequest | Ends::NotAsked => {
                exits(addr).unwrap();
                None
            }
        };
        if !matches!(ends, Ends::NotAsked) {
            machine.request_shutdown(RequestBounds::NONE, &mut || {}).unwrap();
        }

        let ended = if bounded {
            match machine
                .await_end_by(Instant::now() + Duration::from_secs(3600))
                .unwrap()
            {
                AwaitEndOutcome::Ended => Ok(()),
                AwaitEndOutcome::Failed(error) => Err(error),
                other => panic!("{row}: {other:?}"),
            }
        } else {
            machine.await_end()
        };

        if let Some((server, _)) = server {
            server.join().unwrap();
        }
        check(&row, &mut machine, ended);
    }
}

fn leftovers_remain(machine: &QemuMachine) -> bool {
    host::symlink_metadata_if_present(&machine.record.leftovers[0])
        .unwrap()
        .is_some()
}

#[skuld::test]
fn a_launched_qemu_that_ends_with_a_failure_status_fails_the_wait_for_its_end(#[fixture(unicode_home)] home: &Path) {
    let check = |row: &str, machine: &mut QemuMachine, ended: crate::Result<()>| {
        let Err(error) = ended else {
            panic!("{row}: a QEMU that failed is taken for one that ended well");
        };
        assert_eq!(error.kind(), ErrorKind::Io, "{row}: {error}");
        let message = error.message();
        assert!(
            message.contains("the VM failed as it ended: QEMU ended with exit"),
            "{row}: {error}"
        );
        assert!(message.contains("this launch ran out of memory"), "{row}: {error}");
        assert!(!message.contains("an earlier launch"), "{row}: {error}");
        assert_eq!(error.serial_log(), Some(machine.serial_log()), "{row}: {error}");
        assert!(leftovers_remain(machine), "{row}: the failed wait leaves them");
        assert_eq!(machine.kill(None).unwrap(), KillOutcome::Ended, "{row}");
        assert!(!leftovers_remain(machine), "{row}: the kill removes the leftovers");
    };
    for ends in [Ends::Acknowledged, Ends::BeforeTheRequest, Ends::NotAsked] {
        wait_for_end_of(home, ends, ask_to_crash, check);
    }
}

fn has_ended(row: &str, machine: &mut QemuMachine, ended: crate::Result<()>) {
    ended.unwrap_or_else(|error| panic!("{row}: {error}"));
    assert!(!leftovers_remain(machine), "{row}");
}

#[skuld::test]
fn a_launched_qemu_that_ends_with_success_has_ended(#[fixture(unicode_home)] home: &Path) {
    for ends in [Ends::Acknowledged, Ends::BeforeTheRequest, Ends::NotAsked] {
        wait_for_end_of(home, ends, ask_to_exit, has_ended);
    }
}

#[skuld::test]
fn a_launched_machine_that_exited_gives_its_status_and_the_output_of_its_own_launch(
    #[fixture(unicode_home)] home: &Path,
) {
    let log = home.join("qemu.log");
    append(&log, "qemu: an earlier launch failed\n");
    let from = std::fs::metadata(&log).unwrap().len();
    append(&log, "qemu: this launch ran out of memory\n");
    let (mut machine, addr) = running_machine(home, log, from);

    ask_to_crash(addr).unwrap();
    machine.vm.wait().unwrap();

    let exit = machine.try_wait().unwrap().expect("the VM has exited");
    assert_eq!(exit.status.code(), Some(1), "{}", exit.status);
    assert!(exit.output.contains("this launch ran out of memory"), "{}", exit.output);
    assert!(!exit.output.contains("an earlier launch"), "{}", exit.output);
    machine.vm.kill().unwrap();
}

#[skuld::test]
fn a_failing_exit_of_a_launch_that_printed_nothing_has_empty_output(#[fixture(unicode_home)] home: &Path) {
    let log = home.join("qemu.log");
    append(&log, "qemu: an earlier launch failed\n");
    let from = std::fs::metadata(&log).unwrap().len();
    let (mut machine, addr) = running_machine(home, log, from);

    ask_to_crash(addr).unwrap();
    machine.vm.wait().unwrap();

    let exit = machine.try_wait().unwrap().expect("the VM has exited");
    assert_eq!(exit.status.code(), Some(1), "{}", exit.status);
    assert_eq!(exit.output, "", "nothing is known, so nothing is quoted");
    machine.vm.kill().unwrap();
}

#[skuld::test]
fn a_successful_exit_reads_no_log(#[fixture(unicode_home)] home: &Path) {
    // The log is a directory, which cannot be read: a read would show in the output.
    let log = home.join("qemu.log");
    std::fs::create_dir(&log).unwrap();
    let (mut machine, addr) = running_machine(home, log, 0);

    ask_to_exit(addr).unwrap();
    machine.vm.wait().unwrap();

    let exit = machine.try_wait().unwrap().expect("the VM has exited");
    assert!(exit.status.success(), "{}", exit.status);
    assert_eq!(exit.output, "");
    machine.vm.kill().unwrap();
}
