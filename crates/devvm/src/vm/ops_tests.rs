//! The guest operations of `Instance` over an instance whose machine is this very process, served by the fixture's SSH
//! server: no VM is launched, so these run anywhere.

use std::io::Write;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use cosca::identity::{ProcessId, ProcessIdRecord};
use secrecy::ExposeSecret;

use super::{StopBounds, StopOutcome};
use crate::access::VmExit;
use crate::access::session::is_dead_end;
use crate::access::session::session_tests::deadline_on_demand;
use crate::backend::table::table_tests::as_qemu;
use crate::backend::{Backend, MachineRecord, NOT_ASKED};
use crate::engine::engine_tests::{
    EngineFixture, engine_fixture, engine_with_bound, gone_process, instance_in, is_there, memory, record_machine,
    running_machine, stub_fixture, watch_with, watched, write_conf,
};
use crate::engine::keys::{ensure_keys, keys_dir};
use crate::exit::ExitStatus;
use crate::serial_log::serial_log_tests::append;
use crate::test_support::fixtures::{MemoryProgress, TO_THE_END, unicode_home};
use crate::test_support::host::TestHost;
use crate::test_support::sshd::{TestSshd, refused_addr};
use crate::test_support::stub_backend::{Attach, StubBackend, WaitKind};
use crate::vm::Guest;
use crate::{Command, Error, ErrorKind, Instance, StopOptions, StopWait};

/// The instance `foo` with its keys, recorded as running as this process with its SSH endpoint at the fixture's server,
/// which trusts the instance's keys.
pub(crate) fn running_instance(fx: &EngineFixture, home: &Path) -> Instance {
    let dir = instance_in(fx, "foo", home);
    let keys = {
        let op = dir.op_exclusive().unwrap();
        ensure_keys(&dir, &op, &TestHost, &mut |_| {}).unwrap()
    };
    fx.server
        .install(&keys.client_public, keys.host_private.expose_secret());
    record_machine(&dir, &running_machine(home, fx.server.addr()));
    Instance::open_in(&fx.engine, "foo").unwrap()
}

fn recorded(instance: &Instance) -> Option<MachineRecord> {
    instance
        .dir()
        .record()
        .unwrap()
        .machine
        .map(|recorded| recorded.machine)
}

/// A writer that tells a channel every chunk it is given.
pub(crate) struct Tell(pub(crate) mpsc::Sender<Vec<u8>>);

impl Write for Tell {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        self.0.send(chunk.to_vec()).unwrap();
        Ok(chunk.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A writer whose reader has gone away.
struct Closed;

impl Write for Closed {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "the reader went away",
        ))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A writer that takes everything and refuses the final flush.
struct FlushRefused;

impl Write for FlushRefused {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        Ok(chunk.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "the final flush was refused",
        ))
    }
}

/// Makes the VM of `instance` exit when the returned sender is used.
fn exit_on_demand(fx: &EngineFixture, instance: &Instance) -> mpsc::Sender<()> {
    let (end, ended) = mpsc::channel::<()>();
    watch_with(
        &fx.engine,
        recorded(instance).unwrap().process,
        VmExit::when(move || {
            let _ = ended.recv();
            Ok(())
        })
        .unwrap(),
    );
    end
}

// Run =================================================================================================================

#[skuld::test]
fn run_collects_the_output_and_the_status(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);

    let output = instance.run(&Command::new(["echo", "hello", "there"])).unwrap();
    assert_eq!(output.stdout, b"hello there\n");
    assert_eq!(output.status, ExitStatus::Code(0));

    let output = instance.run(&Command::new(["exit", "3"])).unwrap();
    assert_eq!(output.status, ExitStatus::Code(3));
}

#[skuld::test]
fn run_to_streams_without_buffering(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);
    let (told, heard) = mpsc::channel();
    // The guest command never ends by itself, so a chunk that arrives did so while it ran.
    let end = exit_on_demand(&fx, &instance);

    let mut out = Tell(told);

    let result = std::thread::scope(|scope| {
        let run =
            scope.spawn(|| instance.run_to(&Command::new(["write-once-and-hold"]), &mut out, &mut std::io::sink()));
        assert_eq!(
            heard.recv().unwrap(),
            b"first\n",
            "the line reaches the writer while the command runs"
        );
        end.send(()).unwrap();
        run.join().unwrap()
    });

    let error = result.expect_err("the VM exits under the held command");
    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
}

#[skuld::test]
fn run_to_turns_a_closed_writer_into_an_io_error_and_stops_the_guest_command(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);

    let error = instance
        .run_to(&Command::new(["write-forever"]), &mut Closed, &mut std::io::sink())
        .expect_err("nobody reads the output");

    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(error.message().contains("the reader went away"), "{error}");
    assert!(error.message().contains("stopped"), "{error}");
    // The connection ends once `run_to`'s session and the exec task's clone are gone, and the task drops its clone after
    // queueing the close. `write-forever` returns on the close or on the end of the connection, so its return holds in
    // either order.
    fx.server.wait_for_scripts_to_return(1);
}

#[skuld::test]
fn run_to_names_the_status_when_the_output_closed_after_the_command_had_ended(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);

    let error = instance
        .run_to(&Command::new(["exit", "4"]), &mut FlushRefused, &mut std::io::sink())
        .expect_err("the final flush fails");

    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(error.message().contains("the final flush was refused"), "{error}");
    assert!(error.message().contains("exit code 4"), "{error}");
    assert!(
        !error.message().contains("stopped"),
        "the command was not stopped: {error}"
    );
}

/// A writer that tells a channel every chunk it is given and refuses the final flush.
struct TellThenRefuseFlush(mpsc::Sender<Vec<u8>>);

impl Write for TellThenRefuseFlush {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        self.0.send(chunk.to_vec()).unwrap();
        Ok(chunk.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        FlushRefused.flush()
    }
}

#[skuld::test]
fn run_to_names_a_loss_before_the_closed_writer_and_takes_its_serial_log(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);
    let (told, heard) = mpsc::channel();
    let end = exit_on_demand(&fx, &instance);
    let mut out = TellThenRefuseFlush(told);

    let result = std::thread::scope(|scope| {
        // The status arrives, then output, then the VM exits under the command: a loss after the status. The final
        // flush then fails.
        let run =
            scope.spawn(|| instance.run_to(&Command::new(["status-then-marker"]), &mut out, &mut std::io::sink()));
        assert_eq!(heard.recv().unwrap(), b"marker\n");
        end.send(()).unwrap();
        run.join().unwrap()
    });

    let error = result.expect_err("the final flush fails");
    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(error.message().contains("the final flush was refused"), "{error}");
    assert!(error.message().contains("the VM process exited"), "{error}");
    let serial_log = home.join("serial.log");
    assert_eq!(error.serial_log(), Some(serial_log.as_path()), "the loss's: {error}");
    assert_eq!(
        error.message().matches(&serial_log.display().to_string()).count(),
        1,
        "{error}"
    );
}

#[skuld::test]
fn run_to_returns_the_status_and_reports_the_loss_on_progress(#[fixture(unicode_home)] home: &Path) {
    let progress = memory();
    let fx = engine_fixture(home, progress.clone());
    let instance = running_instance(&fx, home);
    let mut out = Vec::new();

    let status = instance
        .run_to(
            &Command::new(["status-then-extended-data", "5"]),
            &mut out,
            &mut std::io::sink(),
        )
        .unwrap();

    assert_eq!(status, ExitStatus::Code(7));
    assert_eq!(out, b"before the status\n");
    let messages = progress.messages();
    assert!(
        messages.iter().any(|m| m.contains("extended data stream 5")),
        "{messages:?}"
    );
}

#[skuld::test]
fn exec_ends_with_connection_lost_when_the_vm_process_exits(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);
    let end = exit_on_demand(&fx, &instance);

    let result = std::thread::scope(|scope| {
        let run = scope.spawn(|| instance.run(&Command::new(["hold"])));
        // The command is in flight on the server, and now the VM goes away.
        fx.server.wait_for_commands(1);
        end.send(()).unwrap();
        run.join().unwrap()
    });

    let error = result.expect_err("the VM exited under the command");
    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains("the VM process exited"), "{error}");
}

// Stop ================================================================================================================

/// `running_instance` on the stub's machine, whose guest shuts down by running `command`, a script of the test server.
pub(super) fn shut_down_by(home: &Path, command: &str) -> (EngineFixture, Arc<StubBackend>, Instance) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    fx.guests.shuts_down_by(command);
    let instance = running_instance(&fx, home);
    (fx, stub, instance)
}

/// [`shut_down_by`] with the instance opened through an engine that reports to `progress`.
pub(super) fn shut_down_by_telling(
    home: &Path,
    command: &str,
    progress: Arc<MemoryProgress>,
) -> (EngineFixture, Arc<StubBackend>, Instance) {
    let (mut fx, stub, _) = shut_down_by(home, command);
    fx.engine = engine_with_bound(
        fx.env.dirs.clone(),
        &TestHost,
        as_qemu(stub.clone()),
        fx.guests.clone(),
        progress,
        crate::engine::DEFAULT_BOOT_BOUND,
        Arc::new(crate::engine::NoHooks),
    );
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    (fx, stub, instance)
}

#[skuld::test]
fn stop_of_a_guest_shut_down_from_inside_runs_its_command_then_waits_for_the_machine_to_end(
    #[fixture(unicode_home)] home: &Path,
) {
    let (fx, stub, instance) = shut_down_by(home, "exit 0");

    instance.stop(&TO_THE_END).unwrap();

    assert_eq!(fx.server.commands(), ["exit 0"]);
    assert_eq!(
        stub.calls().last().map(String::as_str),
        Some("await_end"),
        "{:?}",
        stub.calls()
    );
    assert!(!stub.calls().contains(&"shutdown".to_owned()), "{:?}", stub.calls());
    assert!(
        recorded(&instance).is_none(),
        "the stopped machine is no longer recorded"
    );
}

#[skuld::test]
fn stop_takes_a_connection_lost_under_the_shutdown_command_as_the_shutdown_under_way(
    #[fixture(unicode_home)] home: &Path,
) {
    let (fx, stub, instance) = shut_down_by(home, "drop-connection");

    instance.stop(&TO_THE_END).unwrap();

    assert_eq!(fx.server.commands(), ["drop-connection"]);
    assert_eq!(
        stub.calls().last().map(String::as_str),
        Some("await_end"),
        "{:?}",
        stub.calls()
    );
}

#[skuld::test]
fn stop_takes_a_shutdown_command_ended_by_a_signal_as_the_shutdown_under_way(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, instance) = shut_down_by(home, "signal TERM");

    instance.stop(&TO_THE_END).unwrap();

    assert_eq!(fx.server.commands(), ["signal TERM"]);
    assert_eq!(
        stub.calls().last().map(String::as_str),
        Some("await_end"),
        "{:?}",
        stub.calls()
    );
    assert!(
        recorded(&instance).is_none(),
        "the stopped machine is no longer recorded"
    );
}

#[skuld::test]
fn stop_takes_a_shutdown_command_hung_up_on_as_the_shutdown_under_way(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, instance) = shut_down_by(home, "signal HUP");

    instance.stop(&TO_THE_END).unwrap();

    assert_eq!(fx.server.commands(), ["signal HUP"]);
    assert_eq!(
        stub.calls().last().map(String::as_str),
        Some("await_end"),
        "{:?}",
        stub.calls()
    );
}

/// A crash is not the guest going down: the command failed, and the machine still runs.
fn assert_stop_fails_naming(home: &Path, command: &str, named: &str) {
    let (_fx, stub, instance) = shut_down_by(home, command);
    stub.never_end();

    let error = instance.stop(&TO_THE_END).expect_err("the shutdown command crashed");

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains(named), "{error}");
    assert_eq!(stub.calls(), ["attach", "await_end"], "nothing is killed");
    assert!(recorded(&instance).is_some(), "the machine is still recorded");
}

#[skuld::test]
fn stop_fails_naming_a_signal_the_guest_does_not_send_as_it_goes_down_and_leaves_the_machine(
    #[fixture(unicode_home)] home: &Path,
) {
    assert_stop_fails_naming(home, "signal SEGV", "signal SEGV");
}

#[skuld::test]
fn stop_fails_naming_a_shutdown_command_that_dumped_core_and_leaves_the_machine(#[fixture(unicode_home)] home: &Path) {
    assert_stop_fails_naming(home, "signal TERM core", "signal TERM");
}

#[skuld::test]
fn stop_fails_naming_the_status_of_a_failed_shutdown_command_and_leaves_the_machine(
    #[fixture(unicode_home)] home: &Path,
) {
    let (_fx, stub, instance) = shut_down_by(home, "exit 3");
    stub.never_end();

    let error = instance.stop(&TO_THE_END).expect_err("the guest refused to shut down");

    assert_eq!(error.serial_log(), Some(home.join("serial.log").as_path()), "{error}");
    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("exit code 3"), "{error}");
    assert!(error.message().contains("exit 3"), "names the command: {error}");
    assert_eq!(stub.calls(), ["attach", "await_end"], "nothing is killed");
    assert!(recorded(&instance).is_some(), "the machine is still recorded");
}

/// [`answering_at`] an address where nothing listens.
pub(super) fn unreachable_by(home: &Path, process: ProcessIdRecord) -> (EngineFixture, Arc<StubBackend>, Instance) {
    answering_at(home, refused_addr(), process)
}

/// `shut_down_by` with the machine's SSH endpoint at `addr` and its process `process`, under a boot bound of 300 ms,
/// which is not a stop's: `fx.engine` is the engine the instance is opened through, over the same stub. The machine
/// stays up.
fn answering_at(
    home: &Path,
    addr: std::net::SocketAddr,
    process: ProcessIdRecord,
) -> (EngineFixture, Arc<StubBackend>, Instance) {
    let (mut fx, stub, instance) = shut_down_by(home, "exit 0");
    stub.never_end();
    let mut machine = running_machine(home, addr);
    machine.process = process;
    record_machine(instance.dir(), &machine);
    fx.engine = engine_with_bound(
        fx.env.dirs.clone(),
        &TestHost,
        as_qemu(stub.clone()),
        fx.guests.clone(),
        memory(),
        Duration::from_millis(300),
        Arc::new(crate::engine::NoHooks),
    );
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();
    (fx, stub, instance)
}

/// A stop that gives its guest `millis`, then kills the VM if `kill`.
pub(super) fn within(millis: u64, kill: bool) -> StopOptions {
    StopOptions {
        wait: StopWait::Within(Duration::from_millis(millis)),
        kill,
    }
}

/// The last of the stub's calls that ends or awaits its machine.
pub(super) fn without_waiting(kill: bool) -> StopOptions {
    StopOptions {
        wait: StopWait::NoWait,
        kill,
    }
}

fn last_call(stub: &StubBackend) -> String {
    stub.calls().last().cloned().unwrap_or_default()
}

#[skuld::test]
fn stop_that_cannot_reach_its_guest_in_time_says_it_was_never_asked_and_leaves_the_machine(
    #[fixture(unicode_home)] home: &Path,
) {
    let (fx, stub, instance) = unreachable_by(home, ProcessId::current().to_record().unwrap());

    let error = instance
        .stop(&within(400, false))
        .expect_err("the guest cannot be reached");

    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    assert!(error.message().contains("400ms"), "names the timeout: {error}");
    assert!(error.message().contains(NOT_ASKED), "{error}");
    assert!(error.message().contains("--kill"), "{error}");
    assert!(!error.message().contains("boot bound"), "{error}");
    assert_eq!(error.serial_log(), Some(home.join("serial.log").as_path()), "{error}");
    assert!(fx.server.commands().is_empty(), "{:?}", fx.server.commands());
    assert_eq!(stub.calls(), ["attach", "await_end"], "nothing is killed");
    assert!(recorded(&instance).is_some(), "the machine is still recorded");
}

#[skuld::test]
fn stop_with_kill_that_cannot_reach_its_guest_in_time_kills_the_machine(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, instance) = unreachable_by(home, ProcessId::current().to_record().unwrap());

    let error = instance
        .stop(&within(300, true))
        .expect_err("the guest cannot be reached");

    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    assert!(error.message().contains(NOT_ASKED), "{error}");
    assert!(error.message().contains("the VM was killed"), "{error}");
    assert_eq!(last_call(&stub), "kill");
    assert!(
        recorded(&instance).is_none(),
        "the killed machine is no longer recorded"
    );
}

#[skuld::test]
fn stop_of_a_guest_that_takes_the_command_and_stays_up_names_the_timeout_and_kill(
    #[fixture(unicode_home)] home: &Path,
) {
    let (fx, stub, instance) = shut_down_by(home, "exit 0");
    stub.never_end();

    let error = instance
        .stop(&StopOptions::default())
        .expect_err("the guest does not power off");

    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    assert!(error.message().contains("did not power off within 30s"), "{error}");
    assert!(error.message().contains("--kill"), "{error}");
    assert!(!error.message().contains(NOT_ASKED), "{error}");
    assert_eq!(fx.server.commands(), ["exit 0"]);
    assert_eq!(last_call(&stub), "await_end");
    assert!(recorded(&instance).is_some(), "the machine is still recorded");
}

#[skuld::test]
fn stop_with_kill_of_a_guest_that_takes_the_command_and_stays_up_kills_the_machine(
    #[fixture(unicode_home)] home: &Path,
) {
    let (fx, stub, instance) = shut_down_by(home, "exit 0");
    stub.never_end();

    let error = instance
        .stop(&StopOptions {
            kill: true,
            ..StopOptions::default()
        })
        .expect_err("the guest does not power off");

    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    assert!(error.message().contains("did not power off within 30s"), "{error}");
    assert!(error.message().contains("the VM was killed"), "{error}");
    assert_eq!(fx.server.commands(), ["exit 0"]);
    assert_eq!(last_call(&stub), "kill");
    assert!(
        recorded(&instance).is_none(),
        "the killed machine is no longer recorded"
    );
}

/// Stops the machine of `instance`, found as `stub` finds it, within `bounds`.
pub(super) fn stop_within(
    fx: &EngineFixture,
    stub: &StubBackend,
    instance: &Instance,
    bounds: &StopBounds,
    kill: bool,
) -> crate::Result<Option<StopOutcome>> {
    let dir = instance.dir();
    let op = dir.op_exclusive().unwrap();
    let record = dir.record().unwrap();
    let guest = fx.engine.guests().os(record.guest).unwrap();
    let mut machine = stub.attach(&record.machine.unwrap().machine).unwrap();
    super::stop(&fx.engine, dir, &op, &*guest, stub, &mut *machine, bounds, false, kill)
}

/// The command reached the guest, so a timeout that passes under it is a guest that stayed up.
#[skuld::test]
fn stop_whose_command_hangs_ends_at_the_timeout_and_does_not_say_the_guest_was_never_asked(
    #[fixture(unicode_home)] home: &Path,
) {
    let (fx, stub, instance) = shut_down_by(home, "hold");
    stub.never_end();
    let (deadline, lets_pass) = deadline_on_demand();

    let stopped = std::thread::scope(|scope| {
        scope.spawn(|| {
            fx.server.wait_for_commands(1);
            lets_pass.now();
        });
        stop_within(&fx, &stub, &instance, &StopBounds::within(deadline), false)
    });

    let error = stopped.err().expect("the command hangs");
    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    assert!(error.message().contains("did not power off within 1h"), "{error}");
    assert!(!error.message().contains(NOT_ASKED), "{error}");
    assert_eq!(fx.server.commands(), ["hold"]);
    assert_eq!(stub.calls(), ["attach", "await_end"]);
}

/// A guest that goes down accepts connections and drops them: there is time left, so a kill would come too early.
#[skuld::test]
fn stop_asks_again_after_a_session_that_ended_before_the_command_was_sent(#[fixture(unicode_home)] home: &Path) {
    type Misbehave = fn(&TestSshd, usize);
    let cases: [(&str, Misbehave); 2] = [
        ("dropped", TestSshd::drop_on_channel_opens),
        ("refused", TestSshd::refuse_channel_opens),
    ];
    for (name, misbehave) in cases {
        let home = &home.join(name);
        std::fs::create_dir_all(home).unwrap();
        let (fx, stub, instance) = shut_down_by(home, "exit 0");
        misbehave(&fx.server, 2);

        let stopped = instance.stop(&StopOptions {
            wait: StopWait::Unbounded,
            kill: true,
        });

        stopped.unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(fx.server.commands(), ["exit 0"], "{name}");
        assert_eq!(fx.server.connections(), 3, "{name}");
        assert_eq!(stub.calls(), ["attach", "await_end"], "{name}");
    }
}

/// Neither a session that is lost nor a channel that is refused while the connection is up has sent anything.
#[skuld::test]
fn stop_whose_sessions_all_fail_before_the_command_is_sent_fails_at_the_timeout(#[fixture(unicode_home)] home: &Path) {
    type Misbehave = fn(&TestSshd, usize);
    let cases: [(&str, Misbehave); 2] = [
        ("dropped", TestSshd::drop_on_channel_opens),
        ("refused", TestSshd::refuse_channel_opens),
    ];
    for (name, misbehave) in cases {
        let home = &home.join(name);
        std::fs::create_dir_all(home).unwrap();
        let (fx, stub, instance) = shut_down_by(home, "exit 0");
        stub.never_end();
        misbehave(&fx.server, usize::MAX);
        let (deadline, lets_pass) = deadline_on_demand();
        let mut logins = 0;
        fx.server.on_login(move || {
            logins += 1;
            if logins == 2 {
                lets_pass.now();
            }
        });

        let error = stop_within(&fx, &stub, &instance, &StopBounds::within(deadline), false)
            .err()
            .expect("the command cannot be sent");

        assert_eq!(error.kind(), ErrorKind::TimedOut, "{name}: {error}");
        assert!(error.message().contains(NOT_ASKED), "{name}: {error}");
        for said in [
            "the last session could not send the request (",
            "the channel could not be opened",
        ] {
            assert!(error.message().contains(said), "{name}: {said}: {error}");
        }
        assert_eq!(fx.server.connections(), 2, "{name}");
        assert_eq!(stub.calls(), ["attach", "await_end"], "{name}: nothing is killed");
    }
}

/// The session fails while its deadline has already passed: the watch of the VM is looked at before the deadline is.
#[skuld::test]
fn stop_whose_session_fails_once_the_time_has_passed_does_not_connect_again(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, instance) = shut_down_by(home, "exit 0");
    stub.never_end();
    let (fails, failure) = mpsc::channel::<()>();
    let watch = VmExit::when(move || {
        let _ = failure.recv();
        Err(Error::new(ErrorKind::Io, "the VM process cannot be waited on"))
    })
    .unwrap();
    watch_with(&fx.engine, recorded(&instance).unwrap().process, watch.clone());
    let (deadline, lets_pass) = deadline_on_demand();
    fx.guests.on_wrap(move || {
        let _ = fails.send(());
        crate::access::runtime::wait(watch.gone());
        lets_pass.now();
    });

    let error = stop_within(&fx, &stub, &instance, &StopBounds::within(deadline), false)
        .err()
        .expect("the command cannot be sent");

    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    assert!(error.message().contains(NOT_ASKED), "{error}");
    assert!(
        error.message().contains("the VM process cannot be waited on"),
        "names how the last session ended: {error}"
    );
    // The server counts connections in the order they arrive, so once the run is served, one that the stop made before
    // it and that arrived is counted. One that was given up on before it arrived is not.
    instance.run(&Command::new(["exit", "0"])).unwrap();
    assert_eq!(fx.server.connections(), 2, "one of the stop and one of the run");
}

#[skuld::test]
fn stop_whose_sessions_end_before_the_command_is_sent_ends_with_the_machine(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, instance) = shut_down_by(home, "exit 0");
    fx.server.drop_on_channel_opens(usize::MAX);
    let server = fx.server.clone();
    let exit = VmExit::when(move || {
        server.wait_for_held_request();
        Ok(())
    });
    watch_with(&fx.engine, recorded(&instance).unwrap().process, exit.unwrap());

    instance.stop(&TO_THE_END).unwrap();

    assert_eq!(last_call(&stub), "await_end");
    assert!(recorded(&instance).is_none(), "the ended machine is no longer recorded");
}

#[skuld::test]
fn stop_with_a_timeout_of_zero_tries_one_session(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, instance) = shut_down_by(home, "exit 0");
    stub.never_end();
    fx.server.drop_on_channel_opens(1);

    let error = instance.stop(&without_waiting(false)).expect_err("nothing was sent");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains(NOT_ASKED), "{error}");
    assert_eq!(fx.server.connections(), 1);
    assert_eq!(stub.calls(), ["attach", "await_end"]);
}

#[skuld::test]
fn stop_with_a_timeout_of_zero_runs_the_command_and_leaves_the_guest_to_end(#[fixture(unicode_home)] home: &Path) {
    let progress = memory();
    let (fx, stub, instance) = shut_down_by_telling(home, "exit 0", progress.clone());
    stub.never_end();

    instance.stop(&without_waiting(false)).expect("the request was sent");

    assert_eq!(fx.server.commands(), ["exit 0"]);
    assert!(!stub.calls().contains(&"kill".to_owned()), "{:?}", stub.calls());
    assert!(recorded(&instance).is_some(), "the machine still runs");
    assert_eq!(progress.messages().last().unwrap(), "instance foo: shutdown requested");
}

#[skuld::test]
fn stop_with_a_timeout_of_zero_and_kill_runs_the_command_then_kills(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, instance) = shut_down_by(home, "exit 0");
    stub.never_end();

    let error = instance
        .stop(&without_waiting(true))
        .expect_err("the machine was killed");

    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    assert!(error.message().contains("the VM was killed"), "{error}");
    assert_eq!(fx.server.commands(), ["exit 0"]);
    assert_eq!(last_call(&stub), "kill");
    assert!(
        recorded(&instance).is_none(),
        "the killed machine is no longer recorded"
    );
}

/// One attempt, not a wait for a guest that may come up: nothing was sent, which is no success.
#[skuld::test]
fn stop_with_a_timeout_of_zero_fails_when_the_guest_cannot_be_reached(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, instance) = unreachable_by(home, ProcessId::current().to_record().unwrap());

    let error = instance.stop(&without_waiting(false)).expect_err("nothing was sent");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains(NOT_ASKED), "{error}");
    assert_eq!(stub.calls(), ["attach", "await_end"]);
    assert!(recorded(&instance).is_some(), "the machine is still recorded");
}

#[skuld::test]
fn stop_with_a_timeout_of_zero_and_kill_kills_a_guest_that_cannot_be_reached(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, instance) = unreachable_by(home, ProcessId::current().to_record().unwrap());

    let error = instance
        .stop(&without_waiting(true))
        .expect_err("the machine was killed");

    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    assert!(error.message().contains(NOT_ASKED), "{error}");
    assert!(error.message().contains("the VM was killed"), "{error}");
    assert_eq!(last_call(&stub), "kill");
    assert!(
        recorded(&instance).is_none(),
        "the killed machine is no longer recorded"
    );
}

#[skuld::test]
fn stop_with_kill_kills_a_machine_whose_shutdown_command_failed_and_keeps_that_error(
    #[fixture(unicode_home)] home: &Path,
) {
    let (_fx, stub, instance) = shut_down_by(home, "exit 3");
    stub.never_end();

    let error = instance
        .stop(&StopOptions {
            wait: StopWait::Unbounded,
            kill: true,
        })
        .expect_err("the guest refused to shut down");

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("exit code 3"), "{error}");
    assert!(error.message().contains("the VM was killed"), "{error}");
    assert_eq!(last_call(&stub), "kill");
    assert!(
        recorded(&instance).is_none(),
        "the killed machine is no longer recorded"
    );
}

#[skuld::test]
fn stop_without_a_timeout_awaits_the_end_without_a_deadline(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, instance) = shut_down_by(home, "exit 0");

    instance.stop(&TO_THE_END).unwrap();

    assert_eq!(stub.deadlines(), [(WaitKind::End, None)]);
}

/// `unreachable_by`, with an SSH server that ends every connection, as one that is switched off or refuses the key for
/// good does. A connect with no bound ends too, as another outcome: the VM counts as exited at the fiftieth attempt.
fn refusing_for_good(home: &Path) -> (EngineFixture, Arc<StubBackend>, Instance) {
    let process = ProcessId::current().to_record().unwrap();
    let (fx, stub, instance) = unreachable_by(home, process.clone());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    record_machine(instance.dir(), &running_machine(home, listener.local_addr().unwrap()));
    let exit = VmExit::when(move || {
        for _ in 0..50 {
            drop(listener.accept());
        }
        Ok(())
    });
    watch_with(&fx.engine, process, exit.unwrap());
    (fx, stub, instance)
}

/// No timeout is how long the guest may take to power off, not how long SSH may take to answer.
#[skuld::test]
fn stop_without_a_timeout_stops_connecting_at_the_boot_bound(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, instance) = refusing_for_good(home);

    let error = instance.stop(&TO_THE_END).expect_err("the guest cannot be reached");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains(NOT_ASKED), "{error}");
    assert_eq!(stub.calls(), ["attach", "await_end"], "nothing is killed");
    assert!(recorded(&instance).is_some(), "the machine is still recorded");
}

/// The console ends the wait for a boot, not a stop.
#[skuld::test]
fn stop_of_a_guest_whose_console_shows_a_panic_goes_on_connecting_until_the_boot_bound(
    #[fixture(unicode_home)] home: &Path,
) {
    let (_fx, _stub, instance) = refusing_for_good(home);
    let serial_log = recorded(&instance).unwrap().serial_log;
    append(&serial_log, b"---[ end Kernel panic - not syncing: x ]---\n");

    let error = instance.stop(&TO_THE_END).expect_err("the guest cannot be reached");

    assert!(!is_dead_end(&error), "{error}");
    assert!(error.message().contains("no answer within"), "{error}");
}

#[skuld::test]
fn stop_with_kill_and_without_a_timeout_kills_a_guest_that_cannot_be_reached(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, instance) = refusing_for_good(home);

    let error = instance
        .stop(&StopOptions {
            wait: StopWait::Unbounded,
            kill: true,
        })
        .expect_err("the guest cannot be reached");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains(NOT_ASKED), "{error}");
    assert!(error.message().contains("the VM was killed"), "{error}");
    assert_eq!(last_call(&stub), "kill");
    assert!(
        recorded(&instance).is_none(),
        "the killed machine is no longer recorded"
    );
}

/// The first `stop` asked the guest, so the second may only speak of itself.
#[skuld::test]
fn a_second_stop_that_cannot_reach_the_guest_speaks_only_of_itself(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, instance) = shut_down_by(home, "exit 0");
    stub.never_end();
    instance
        .stop(&StopOptions {
            wait: StopWait::Within(Duration::from_secs(3600)),
            kill: false,
        })
        .expect_err("the guest stays up");
    assert_eq!(fx.server.commands(), ["exit 0"]);
    // Its sshd has gone with the shutdown under way.
    record_machine(instance.dir(), &running_machine(home, refused_addr()));

    let error = instance
        .stop(&within(400, false))
        .expect_err("the guest cannot be reached");

    assert!(
        error
            .message()
            .contains("this command did not ask the guest to shut down"),
        "{error}"
    );
}

#[skuld::test]
fn stop_takes_a_timeout_too_long_for_the_clock_as_none(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, instance) = shut_down_by(home, "exit 0");

    instance
        .stop(&StopOptions {
            wait: StopWait::Within(Duration::MAX),
            kill: false,
        })
        .unwrap();

    assert_eq!(fx.server.commands(), ["exit 0"]);
    assert_eq!(stub.deadlines(), [(WaitKind::End, None)]);
}

#[skuld::test]
fn stop_of_a_guest_shut_down_by_a_command_shows_that_it_waits_for_ssh(#[fixture(unicode_home)] home: &Path) {
    let progress = memory();
    let (_fx, _stub, instance) = shut_down_by_telling(home, "exit 0", progress.clone());

    instance.stop(&TO_THE_END).unwrap();

    assert_eq!(progress.tasks_begun("stopping foo"), 1);
    assert_eq!(
        progress.statuses(),
        ["waiting for SSH", "waiting for the guest to power off"]
    );
    assert_eq!(progress.messages().last().unwrap(), "instance foo is stopped");
}

#[skuld::test]
fn stop_of_a_guest_with_another_host_key_until_the_boot_bound_names_the_serial_log(
    #[fixture(unicode_home)] home: &Path,
) {
    // Not the server of the instance's keys: a guest that did not take its seed.
    let other = TestSshd::awaiting_keys();
    let (_fx, _stub, instance) = answering_at(home, other.addr(), ProcessId::current().to_record().unwrap());

    let error = instance
        .stop(&TO_THE_END)
        .expect_err("the guest was never told to shut down");

    assert_eq!(error.serial_log(), Some(home.join("serial.log").as_path()), "{error}");
}

#[skuld::test]
fn stop_of_a_guest_whose_ssh_cannot_be_reached_after_its_process_exited_ends_it(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, instance) = unreachable_by(home, gone_process());

    instance.stop(&TO_THE_END).unwrap();

    assert_eq!(
        stub.calls().last().map(String::as_str),
        Some("await_end"),
        "{:?}",
        stub.calls()
    );
    assert!(recorded(&instance).is_none(), "the ended machine is no longer recorded");
}

#[skuld::test]
fn stop_of_a_guest_whose_target_cannot_be_read_after_its_process_exited_ends_it(#[fixture(unicode_home)] home: &Path) {
    let (_fx, stub, instance) = unreachable_by(home, gone_process());
    std::fs::remove_dir_all(keys_dir(instance.dir())).unwrap();

    instance.stop(&TO_THE_END).unwrap();

    assert_eq!(
        stub.calls().last().map(String::as_str),
        Some("await_end"),
        "{:?}",
        stub.calls()
    );
    assert!(recorded(&instance).is_none(), "the ended machine is no longer recorded");
}

#[skuld::test]
fn stop_of_a_guest_whose_ssh_cannot_be_reached_while_its_process_exits_ends_it(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, instance) = unreachable_by(home, ProcessId::current().to_record().unwrap());
    let exit = exit_on_demand(&fx, &instance);
    exit.send(()).unwrap();

    instance.stop(&TO_THE_END).unwrap();

    assert_eq!(
        stub.calls().last().map(String::as_str),
        Some("await_end"),
        "{:?}",
        stub.calls()
    );
    assert!(recorded(&instance).is_none(), "the ended machine is no longer recorded");
}

#[skuld::test]
fn stop_of_a_machine_that_ends_right_after_it_was_found_shuts_it_down(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, instance) = shut_down_by(home, "exit 0");
    stub.answer(Attach::RunningOnce);

    instance.stop(&TO_THE_END).unwrap();

    assert_eq!(fx.server.commands(), ["exit 0"]);
    assert!(
        recorded(&instance).is_none(),
        "the stopped machine is no longer recorded"
    );
}

// Copy ================================================================================================================

#[skuld::test]
fn copy_in_and_copy_out_move_a_file_through_the_session(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);
    let up = home.join("up.txt");
    std::fs::write(&up, "going up").unwrap();

    instance.copy_in(&up, "/up.txt").unwrap();
    assert_eq!(std::fs::read(fx.server.root().join("up.txt")).unwrap(), b"going up");

    let down = home.join("down.txt");
    instance.copy_out("/up.txt", &down).unwrap();
    assert_eq!(std::fs::read(&down).unwrap(), b"going up");
}

// One exit watcher ====================================================================================================

#[skuld::test]
fn n_sequential_runs_on_two_handles_make_one_exit_watcher(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let first = running_instance(&fx, home);
    let second = Instance::open_in(&fx.engine, "foo").unwrap();
    let file = home.join("file.txt");
    std::fs::write(&file, "x").unwrap();

    for handle in [&first, &second, &first, &second] {
        handle.run(&Command::new(["echo", "again"])).unwrap();
        handle.copy_in(&file, "/file.txt").unwrap();
    }

    assert_eq!(watched(&fx.engine), [recorded(&first).unwrap().process]);
}

// A machine that does not run =========================================================================================

#[skuld::test]
fn an_instance_that_never_started_is_unavailable_naming_it(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    let errors = [
        instance.run(&Command::new(["echo"])).expect_err("nothing runs"),
        instance.reboot().expect_err("nothing runs"),
        instance.copy_out("/x", home).expect_err("nothing runs"),
    ];

    for error in errors {
        assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
        assert!(error.message().contains("foo"), "{error}");
        assert!(error.message().contains("start it"), "{error}");
    }
}

#[skuld::test]
fn a_recorded_machine_the_backend_cannot_find_is_unavailable(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Gone);
    let instance = running_instance(&fx, home);

    let error = instance.run(&Command::new(["echo"])).expect_err("the record is stale");

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("foo"), "{error}");
    assert_eq!(stub.calls(), ["attach"], "a lookup waits for no machine's end");
}

// The ssh_config of a running instance ================================================================================

#[skuld::test]
fn ssh_config_of_a_running_instance_is_the_config_file_and_its_entry_names_the_recorded_port(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);
    // A conf a past start left behind, for another port.
    let conf = write_conf(&fx.engine, home, "foo");
    let port = fx.server.addr().port();
    assert_ne!(port, 2222, "the stale conf must differ from the recorded port");

    let config = instance.ssh_config().unwrap();

    assert_eq!(config, fx.engine.ssh_configs().config());
    assert!(is_there(&config), "{}", config.display());
    let text = std::fs::read_to_string(&conf).unwrap();
    assert!(text.contains(&format!("Port {port}\n")), "{text}");
}

#[skuld::test]
fn ssh_config_of_a_running_instance_without_any_ssh_files_writes_them(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);

    let config = instance.ssh_config().unwrap();

    assert!(is_there(&config), "{}", config.display());
    assert!(is_there(&fx.engine.ssh_configs().path().join("foo.conf")));
}

#[skuld::test]
fn ssh_config_in_a_state_directory_with_a_percent_fails_but_still_writes_the_entry(
    #[fixture(unicode_home)] home: &Path,
) {
    let home = home.join("50% done");
    std::fs::create_dir_all(&home).unwrap();
    let fx = engine_fixture(&home, memory());
    let instance = running_instance(&fx, &home);

    let error = instance.ssh_config().expect_err("no Include can name this directory");

    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(is_there(&fx.engine.ssh_configs().path().join("foo.conf")));
    assert!(!is_there(&fx.engine.ssh_configs().config()));
}

#[skuld::test]
fn ssh_config_of_an_instance_that_never_started_is_unavailable_naming_it(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    instance_in(&fx, "foo", home);
    let instance = Instance::open_in(&fx.engine, "foo").unwrap();

    let error = instance.ssh_config().expect_err("nothing runs");

    assert_eq!(error.kind(), ErrorKind::Unavailable, "{error}");
    assert!(error.message().contains("foo"), "{error}");
}

// Reboot ==============================================================================================================

#[skuld::test]
fn reboot_resets_in_the_same_process_and_returns_with_a_new_boot_id(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);
    let machine = recorded(&instance);
    let before = fx.server.connections();

    instance.reboot().unwrap();

    assert_eq!(fx.fake.resets(), 1);
    assert_eq!(fx.fake.launches(), 0, "the machine is reset, not launched again");
    assert_eq!(recorded(&instance), machine, "the process and the record are the same");
    assert_eq!(
        fx.server.connections() - before,
        2,
        "the old boot id was read on one connection and the new one on another"
    );
}

#[skuld::test]
fn reboot_waits_until_the_boot_id_differs(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);
    fx.guests.stale_boot_reads(3);
    let before = fx.server.connections();

    instance.reboot().unwrap();

    assert_eq!(
        fx.server.connections() - before,
        1 + 3 + 1,
        "the old id once, three answers that still say the old boot and the new id: each on a new connection"
    );
}

#[skuld::test]
fn reboot_retries_the_boot_id_reads_that_fail_while_the_guest_goes_down(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);
    fx.guests.failing_boot_reads(3);
    let before = fx.server.connections();

    instance.reboot().unwrap();

    assert_eq!(
        fx.server.connections() - before,
        1 + 3 + 1,
        "the old id once, three reads that fail and the new id: each on a new connection"
    );
}

#[skuld::test]
fn a_reboot_whose_boot_id_reads_keep_failing_ends_at_the_boot_bound_naming_the_serial_log(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());
    fx.guests.failing_boot_reads(usize::MAX);
    let instance = short_bound_instance(&fx, home);

    let error = instance.reboot().expect_err("the boot id cannot be read");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(error.message().contains("it did not happen within 300ms"), "{error}");
    assert!(
        error.message().contains(&home.join("serial.log").display().to_string()),
        "{error}"
    );
}

#[skuld::test]
fn a_reboot_whose_boot_id_read_fails_in_another_way_fails_at_once_with_its_kind(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    fx.guests.unreadable_boot_id();
    let instance = running_instance(&fx, home);
    let before = fx.server.connections();

    let error = instance.reboot().expect_err("the boot id read has no status");

    assert_eq!(error.kind(), ErrorKind::NoExitStatus, "{error}");
    assert_eq!(
        fx.server.connections() - before,
        2,
        "the old id once and the failed read"
    );
}

#[skuld::test]
fn a_reboot_of_a_guest_that_prints_no_boot_id_fails_before_the_reset(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    fx.guests.empty_boot_id();
    let instance = running_instance(&fx, home);

    let error = instance.reboot().expect_err("an empty boot id names no boot");

    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(error.message().contains("printed no boot id"), "{error}");
    assert_eq!(
        fx.fake.resets(),
        0,
        "the machine is not reset on a boot id that cannot tell boots apart"
    );
}

#[skuld::test]
fn reboot_of_a_machine_that_cannot_be_reset_fails_and_waits_for_nothing(#[fixture(unicode_home)] home: &Path) {
    let (fx, stub, _) = stub_fixture(home, Attach::Running);
    let instance = running_instance(&fx, home);
    let before = fx.server.connections();

    let error = instance.reboot().expect_err("the stub machine has no reset");

    assert_eq!(error.kind(), ErrorKind::NotSupported, "{error}");
    assert_eq!(stub.calls(), ["attach"]);
    assert_eq!(fx.server.connections() - before, 1, "only the old boot id was read");
}

/// The running instance `foo`, opened through an engine with a short boot bound.
pub(crate) fn short_bound_instance(fx: &EngineFixture, home: &Path) -> Instance {
    running_instance(fx, home);
    let engine = engine_with_bound(
        fx.env.dirs.clone(),
        &TestHost,
        as_qemu(fx.fake.clone()),
        fx.guests.clone(),
        memory(),
        Duration::from_millis(300),
        std::sync::Arc::new(crate::engine::NoHooks),
    );
    Instance::open_in(&engine, "foo").unwrap()
}

/// The instance `foo` and the error of a reboot whose guest never leaves its old boot, under a short boot bound.
fn reboot_that_never_ends(fx: &EngineFixture, home: &Path) -> (Instance, crate::Error) {
    fx.guests.stale_boot_reads(usize::MAX);
    let instance = short_bound_instance(fx, home);
    let error = instance.reboot().expect_err("the guest never leaves its old boot");
    (instance, error)
}

#[skuld::test]
fn a_reboot_whose_guest_never_comes_back_ends_at_the_boot_bound_naming_the_serial_log(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());

    let (_, error) = reboot_that_never_ends(&fx, home);

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    // Whichever step the bound passes in (a connection, the command, the loop between), it is named with the log.
    assert!(error.message().contains("it did not happen within 300ms"), "{error}");
    assert!(
        error.message().contains(&home.join("serial.log").display().to_string()),
        "{error}"
    );
}

#[skuld::test]
fn a_failed_reboot_keeps_the_machine_record_and_releases_the_op_lock(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());

    let (instance, _) = reboot_that_never_ends(&fx, home);

    assert_eq!(fx.fake.resets(), 1, "the guest was reset");
    assert!(recorded(&instance).is_some(), "the instance still names its machine");
    assert!(
        instance.dir().try_op_exclusive().unwrap().is_some(),
        "the op lock is released"
    );
}

/// The console of a Windows guest whose boot task failed.
pub(crate) const FAILED_BOOT_TASK: &str = "booting\n\nDEVVM-BOOT-FAILED=the seed has no meta.json\n";

/// `error` is of a boot wait that its bound of 300 ms ended, and ends with the end of the console,
/// [`FAILED_BOOT_TASK`], said once.
pub(crate) fn assert_quotes_the_failed_boot_task(error: &Error) {
    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    let message = error.message();
    assert!(message.contains("within 300ms"), "{error}");
    assert!(
        message.ends_with(&format!(
            "\nthe end of the serial log:\n{}",
            FAILED_BOOT_TASK.trim_end()
        )),
        "{error}"
    );
    assert_eq!(message.matches("the end of the serial log:").count(), 1, "{error}");
}

#[skuld::test]
fn a_reboot_whose_boot_task_failed_quotes_its_error_once_at_the_boot_bound(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    fx.guests.ready_when("hold");
    let instance = short_bound_instance(&fx, home);
    append(&home.join("serial.log"), FAILED_BOOT_TASK.as_bytes());

    let error = instance.reboot().expect_err("sshd never comes to answer");

    assert_quotes_the_failed_boot_task(&error);
}

#[skuld::test]
fn a_panic_already_in_the_serial_log_does_not_end_a_reboot_whose_guest_comes_up(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let instance = running_instance(&fx, home);
    append(
        &home.join("serial.log"),
        b"---[ end Kernel panic - not syncing: the old boot ]---\n",
    );

    instance.reboot().unwrap();

    assert_eq!(fx.fake.resets(), 1);
}
