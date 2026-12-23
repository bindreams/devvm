use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use secrecy::ExposeSecret;

use crate::access::keys::InstanceKeys;
use crate::access::session::RETRY_PAUSE;
use crate::access::{BootBound, SshTarget, is_dead_end};
use crate::backend::MachineRecord;
use crate::engine::engine_tests::{EngineFixture, engine_fixture, gone_process, memory, running_machine};
use crate::engine::ready::{boot_id_unchanged, connect_failed, connect_ready, reconnect_after_reset};
use crate::guest::GuestOs;
use crate::instance::name::InstanceName;
use crate::progress::{Event, Outcome};
use crate::serial_log::serial_log_tests::append;
use crate::test_support::fixtures::{MemoryProgress, unicode_home};
use crate::{Error, ErrorKind, GuestKind};

/// A target at the fixture's server, which now trusts a fresh pair of keys.
fn target_at(fx: &EngineFixture, home: &Path) -> SshTarget {
    let keys = InstanceKeys::generate().unwrap();
    fx.server
        .install(&keys.client_public, keys.host_private.expose_secret());
    SshTarget {
        addr: fx.server.addr(),
        user: "user".to_owned(),
        client_private: keys.client_private,
        host_public: keys.host_public,
        serial_log: home.join("serial.log"),
    }
}

fn linux(fx: &EngineFixture) -> Arc<dyn GuestOs> {
    use crate::guest::Guests;
    fx.guests.os(GuestKind::Linux).unwrap()
}

fn name() -> InstanceName {
    InstanceName::parse("foo").unwrap()
}

#[skuld::test]
fn a_ready_guest_gives_a_session_that_runs_commands(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let target = target_at(&fx, home);

    let session = connect_ready(
        &fx.engine,
        &*linux(&fx),
        &name(),
        &target,
        &running_machine(home, fx.server.addr()),
    )
    .unwrap();

    assert_eq!(session.exec_collect("echo up").unwrap().stdout, b"up\n");
}

#[skuld::test]
fn a_connection_lost_while_waiting_for_readiness_is_reconnected_and_the_wait_goes_on(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());
    let target = target_at(&fx, home);
    // A guest that restarts twice during the wait: each of the first two probes ends with the connection.
    fx.guests.drop_connections_in_readiness(2);
    let waits = Arc::new(AtomicUsize::new(0));
    let counted = waits.clone();
    fx.guests.on_ready(move || {
        counted.fetch_add(1, Ordering::SeqCst);
    });

    let session = connect_ready(
        &fx.engine,
        &*linux(&fx),
        &name(),
        &target,
        &running_machine(home, fx.server.addr()),
    )
    .unwrap();

    assert_eq!(waits.load(Ordering::SeqCst), 3);
    // The session that is returned is the third connection, past its boot phase.
    assert_eq!(session.exec_collect("echo up").unwrap().stdout, b"up\n");
}

#[skuld::test]
fn a_connection_lost_while_waiting_for_readiness_is_followed_by_the_retry_pause_before_the_reconnect(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());
    let target = target_at(&fx, home);
    // A guest whose session answers with the connection lost each time, as one that restarts does.
    fx.guests.drop_connections_in_readiness(3);

    let started = Instant::now();
    connect_ready(
        &fx.engine,
        &*linux(&fx),
        &name(),
        &target,
        &running_machine(home, fx.server.addr()),
    )
    .unwrap();

    // Each loss is followed by a pause: no connect-and-probe loop runs free.
    assert!(started.elapsed() >= 3 * RETRY_PAUSE, "{:?}", started.elapsed());
}

#[skuld::test]
fn a_boot_id_that_cannot_be_read_yet_is_asked_again_after_the_retry_pause_each_time(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = engine_fixture(home, memory());
    let target = target_at(&fx, home);
    // The guest was reset and boots again; its first three reads fail, as one answers 126 from session 0.
    fx.fake.reset_counter().fetch_add(1, Ordering::SeqCst);
    fx.guests.failing_boot_reads(3);

    let started = Instant::now();
    let session = reconnect_after_reset(
        &fx.engine,
        &*linux(&fx),
        &name(),
        &target,
        &running_machine(home, fx.server.addr()),
        "boot-0",
        Some(0),
    )
    .unwrap();

    // Each failed read is followed by a pause before the next one: no read-and-connect loop runs free.
    assert!(started.elapsed() >= 3 * RETRY_PAUSE, "{:?}", started.elapsed());
    assert_eq!(session.exec_collect("echo up").unwrap().stdout, b"up\n");
}

/// The label, the statuses and the outcome of the one task `events` holds.
fn the_task_of(events: &[Event]) -> (String, Vec<String>, Outcome) {
    let label = events.iter().find_map(|event| match event {
        Event::Begin { label, .. } => Some(label.clone()),
        _ => None,
    });
    let statuses = events
        .iter()
        .filter_map(|event| match event {
            Event::Status { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    let outcome = events.iter().find_map(|event| match event {
        Event::End { outcome, .. } => Some(*outcome),
        _ => None,
    });
    (label.expect("a task began"), statuses, outcome.expect("the task ended"))
}

#[skuld::test]
fn the_boot_wait_is_a_task_that_names_the_instance_and_what_it_waits_for(#[fixture(unicode_home)] home: &Path) {
    let progress = Arc::new(MemoryProgress::default());
    let fx = engine_fixture(home, progress.clone());
    let target = target_at(&fx, home);

    connect_ready(
        &fx.engine,
        &*linux(&fx),
        &name(),
        &target,
        &running_machine(home, fx.server.addr()),
    )
    .unwrap();

    assert_eq!(
        the_task_of(&progress.events()),
        (
            "starting foo".to_owned(),
            vec!["waiting for SSH".to_owned()],
            Outcome::Finished
        )
    );
}

#[skuld::test]
fn the_wait_for_a_reset_guest_is_a_task_that_names_the_instance(#[fixture(unicode_home)] home: &Path) {
    let progress = Arc::new(MemoryProgress::default());
    let fx = engine_fixture(home, progress.clone());
    let target = target_at(&fx, home);
    fx.fake.reset_counter().fetch_add(1, Ordering::SeqCst);

    reconnect_after_reset(
        &fx.engine,
        &*linux(&fx),
        &name(),
        &target,
        &running_machine(home, fx.server.addr()),
        "boot-0",
        Some(0),
    )
    .unwrap();

    assert_eq!(
        the_task_of(&progress.events()),
        (
            "restarting foo".to_owned(),
            vec!["waiting for SSH".to_owned()],
            Outcome::Finished
        )
    );
}

#[skuld::test]
fn a_boot_wait_that_fails_ends_its_task_abandoned(#[fixture(unicode_home)] home: &Path) {
    let progress = Arc::new(MemoryProgress::default());
    let fx = engine_fixture(home, progress.clone());
    let target = target_at(&fx, home);
    let mut gone: MachineRecord = running_machine(home, fx.server.addr());
    gone.process = gone_process();

    connect_ready(&fx.engine, &*linux(&fx), &name(), &target, &gone)
        .err()
        .expect("there is no VM to wait for");

    assert_eq!(the_task_of(&progress.events()).2, Outcome::Abandoned);
}

#[skuld::test]
fn a_degraded_first_boot_is_reported_by_name_and_is_not_an_error(#[fixture(unicode_home)] home: &Path) {
    let progress = Arc::new(MemoryProgress::default());
    let fx = engine_fixture(home, progress.clone());
    let target = target_at(&fx, home);
    fx.guests.degraded("degraded done: one module failed");

    connect_ready(
        &fx.engine,
        &*linux(&fx),
        &name(),
        &target,
        &running_machine(home, fx.server.addr()),
    )
    .unwrap();

    let messages = progress.warnings();
    assert!(
        messages
            .iter()
            .any(|m| m == "instance foo: the boot finished with problems: degraded done: one module failed"),
        "{messages:?}"
    );
}

#[skuld::test]
fn a_vm_process_that_is_already_gone_is_connection_lost_naming_the_endpoint(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let target = target_at(&fx, home);
    let mut gone: MachineRecord = running_machine(home, fx.server.addr());
    // A process of this id that started at another moment is not this one.
    gone.process = gone_process();

    let error = connect_ready(&fx.engine, &*linux(&fx), &name(), &target, &gone)
        .err()
        .expect("there is no VM to wait for");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(
        error
            .message()
            .contains(&format!("waiting for SSH on {} to answer", target.addr)),
        "{error}"
    );
}

#[skuld::test]
fn a_boot_id_that_stayed_unreadable_names_the_last_failed_read_and_the_bound(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let target = target_at(&fx, home);
    let read = Error::new(
        ErrorKind::Io,
        "reading the guest's boot id with `cat` ended with exit code 1",
    );
    let bound = BootBound::start(Duration::from_secs(90)).unwrap();

    let error = boot_id_unchanged(&target, "boot-0", bound, Some(&read));

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    for part in [
        "boot-0",
        "boot bound of 1m 30s",
        "; the last read failed (io: reading the guest's boot id with `cat` ended with exit code 1)",
    ] {
        assert!(error.message().contains(part), "{part}: {error}");
    }
}

#[skuld::test]
fn a_read_of_the_boot_id_that_the_guest_refuses_to_run_names_the_serial_log(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let target = target_at(&fx, home);
    fx.server.refuse_execs(1);

    let error = reconnect_after_reset(
        &fx.engine,
        &*linux(&fx),
        &name(),
        &target,
        &running_machine(home, fx.server.addr()),
        "boot-0",
        Some(0),
    )
    .err()
    .expect("the guest refuses the read");

    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(error.message().contains("refused to run"), "{error}");
    assert_eq!(error.serial_log(), Some(target.serial_log.as_path()), "{error}");
}

#[skuld::test]
fn a_failed_read_that_names_the_serial_log_is_embedded_without_it(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let target = target_at(&fx, home);
    let read = Error::new(ErrorKind::ConnectionLost, "reading the boot id").with_serial_log(&target.serial_log);
    let bound = BootBound::start(Duration::from_secs(90)).unwrap();

    let error = boot_id_unchanged(&target, "boot-0", bound, Some(&read));

    assert_eq!(error.message().matches("serial log:").count(), 1, "{error}");
    assert!(
        error
            .message()
            .contains("; the last read failed (connection-lost: reading the boot id)"),
        "{error}"
    );
}

#[skuld::test]
fn a_connect_that_fails_after_a_failed_read_names_the_read_and_the_serial_log_once() {
    let connect =
        Error::new(ErrorKind::ConnectionLost, "connecting: the VM process exited").with_serial_log("/x/serial.log");
    let read = Error::new(ErrorKind::ConnectionLost, "reading the boot id").with_serial_log("/x/serial.log");

    let error = connect_failed(connect, Some(&read));

    assert_eq!(error.kind(), ErrorKind::ConnectionLost);
    assert_eq!(
        error.message(),
        "connecting: the VM process exited; the last read of the boot id failed (connection-lost: reading the boot \
         id) as well (serial log: /x/serial.log)"
    );
    assert_eq!(error.serial_log(), Some(Path::new("/x/serial.log")));
    assert_eq!(error.message().matches("serial log:").count(), 1, "{error}");
}

#[skuld::test]
fn a_boot_id_that_stayed_the_old_one_names_no_failed_read(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let target = target_at(&fx, home);
    let bound = BootBound::start(Duration::from_secs(90)).unwrap();

    let error = boot_id_unchanged(&target, "boot-0", bound, None);

    assert!(!error.message().contains("the last read failed"), "{error}");
    assert!(error.message().contains("boot bound of 1m 30s"), "{error}");
}

const PANIC: &[u8] = b"---[ end Kernel panic - not syncing: Attempted to kill init! ]---\n";

/// The guest writes [`PANIC`] to its console in each readiness wait, and then answers nothing. The count is the waits.
fn panics_in_readiness(fx: &EngineFixture, target: &SshTarget) -> Arc<AtomicUsize> {
    let waits = Arc::new(AtomicUsize::new(0));
    let (counted, log) = (waits.clone(), target.serial_log.clone());
    fx.guests.on_ready(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        append(&log, PANIC);
    });
    fx.guests.ready_when("hold");
    waits
}

#[skuld::test]
fn a_dead_end_is_returned_and_not_retried_by_the_readiness_wait(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let target = target_at(&fx, home);
    let waits = panics_in_readiness(&fx, &target);

    let error = connect_ready(
        &fx.engine,
        &*linux(&fx),
        &name(),
        &target,
        &running_machine(home, fx.server.addr()),
    )
    .err()
    .expect("the guest panicked");

    assert_eq!(error.kind(), ErrorKind::ConnectionLost, "{error}");
    assert!(is_dead_end(&error), "{error}");
    assert!(
        error.message().contains("hold"),
        "the error is the readiness wait's, not a reconnect's: {error}"
    );
    assert_eq!(error.serial_log(), Some(target.serial_log.as_path()), "{error}");
    assert_eq!(waits.load(Ordering::SeqCst), 1);
}

#[skuld::test]
fn a_dead_end_of_the_boot_before_a_reset_does_not_end_the_wait_for_the_new_one(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let target = target_at(&fx, home);
    append(&target.serial_log, PANIC);
    fx.fake.reset_counter().fetch_add(1, Ordering::SeqCst);

    let session = reconnect_after_reset(
        &fx.engine,
        &*linux(&fx),
        &name(),
        &target,
        &running_machine(home, fx.server.addr()),
        "boot-0",
        Some(PANIC.len() as u64),
    )
    .unwrap();

    assert_eq!(session.exec_collect("echo up").unwrap().stdout, b"up\n");
}

#[skuld::test]
fn a_dead_end_of_the_boot_after_a_reset_ends_the_wait_for_it(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let target = target_at(&fx, home);
    fx.fake.reset_counter().fetch_add(1, Ordering::SeqCst);
    panics_in_readiness(&fx, &target);

    let error = reconnect_after_reset(
        &fx.engine,
        &*linux(&fx),
        &name(),
        &target,
        &running_machine(home, fx.server.addr()),
        "boot-0",
        Some(0),
    )
    .err()
    .expect("the guest panicked");

    assert!(is_dead_end(&error), "{error}");
}

#[skuld::test]
fn a_dead_end_the_new_boot_wrote_before_the_wait_for_it_began_ends_the_wait(#[fixture(unicode_home)] home: &Path) {
    let fx = engine_fixture(home, memory());
    let target = target_at(&fx, home);
    let old_boot = b"the old boot\n";
    append(&target.serial_log, old_boot);
    append(&target.serial_log, PANIC);
    fx.fake.reset_counter().fetch_add(1, Ordering::SeqCst);
    fx.guests.ready_when("hold");

    let error = reconnect_after_reset(
        &fx.engine,
        &*linux(&fx),
        &name(),
        &target,
        &running_machine(home, fx.server.addr()),
        "boot-0",
        Some(old_boot.len() as u64),
    )
    .err()
    .expect("the guest panicked");

    assert!(is_dead_end(&error), "{error}");
}
