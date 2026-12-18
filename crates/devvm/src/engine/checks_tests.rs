use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use super::{host_checks, iso_check, iso_checks, tool_check};
use crate::backend::fake::FakeBackend;
use crate::backend::qemu;
use crate::backend::table::Backends;
use crate::backend::table::table_tests::{as_qemu, no_backends, split};
use crate::backend::vz::vz_parts;
use crate::backend::{Backend, Check, Detail};
use crate::config::ConfigFile;
use crate::copy::heap_tests::sha256_of;
use crate::engine::Engine;
use crate::engine::engine_tests::{engine_with, memory};
use crate::guest::fake::FakeGuests;
use crate::host::Host;
use crate::iso::{IsoMemo, Known, key_iso};
use crate::store::fetch::Fetcher;
use crate::test_support::fixtures::{MemoryProgress, iso_fixture, unicode_home};
use crate::test_support::helper;
use crate::test_support::host::{NO_ACCELERATOR, NoAccelHost, RecordingHost, TestHost};
use crate::test_support::transport::RefusingTransport;
use crate::{Arch, Dirs, Unavailable};

fn passing(name: &str) -> Check {
    Check {
        name: name.to_owned(),
        outcome: Ok(format!("{name} is fine")),
    }
}

fn failing(name: &str, why: &str) -> Check {
    Check {
        name: name.to_owned(),
        outcome: Err(why.to_owned()),
    }
}

/// An engine on `host` over a fake backend whose checks are `checks`, or over an empty table.
fn engine_checking(home: &Path, host: &'static dyn Host, checks: Option<Vec<Check>>) -> Arc<Engine> {
    let backends = match checks {
        Some(checks) => as_qemu(Arc::new(FakeBackend::new(&TestHost).with_checks(checks))),
        None => no_backends(),
    };
    engine_with(Dirs::under(home), host, backends, Arc::new(FakeGuests), memory())
}

/// An engine whose Linux guests run on a backend whose checks are `linux`, and Windows guests on another whose checks are
/// `windows`.
fn engine_with_two_backends(home: &Path, linux: Vec<Check>, windows: Vec<Check>) -> Arc<Engine> {
    let backend = |checks| Arc::new(FakeBackend::new(&TestHost).with_checks(checks)) as Arc<dyn Backend>;
    engine_with(
        Dirs::under(home),
        &TestHost,
        split(backend(linux), backend(windows)),
        Arc::new(FakeGuests),
        memory(),
    )
}

fn missing(result: Result<(), Unavailable>) -> String {
    result.expect_err("something is missing").missing
}

#[skuld::test]
fn availability_names_the_missing_piece_for_each_cause(#[fixture(unicode_home)] home: &Path) {
    // No accelerator.
    let engine = engine_checking(home, &NoAccelHost, Some(vec![passing("qemu")]));
    assert_eq!(missing(engine.availability()), NO_ACCELERATOR);

    // The backend lacks something.
    let engine = engine_checking(
        home,
        &TestHost,
        Some(vec![passing("one"), failing("qemu", "QEMU is gone")]),
    );
    assert_eq!(missing(engine.availability()), "QEMU is gone");

    // The accelerator is named before the backend's pieces.
    let engine = engine_checking(home, &NoAccelHost, Some(vec![failing("qemu", "QEMU is gone")]));
    assert_eq!(missing(engine.availability()), NO_ACCELERATOR);

    // No backend in this build.
    let engine = engine_checking(home, &TestHost, None);
    assert!(missing(engine.availability()).starts_with("no guests can run on"));

    // Nothing is missing.
    let engine = engine_checking(home, &TestHost, Some(vec![passing("qemu")]));
    engine.availability().expect("everything passes");
}

/// A Mac that cannot run macOS guests (no helper, macOS 26) still runs Linux and Windows guests: `doctor` says what
/// macOS guests lack, and `availability` passes.
#[skuld::test]
fn availability_passes_on_a_host_whose_vz_requirement_is_unmet(#[fixture(unicode_home)] home: &Path) {
    let host: &'static RecordingHost = Box::leak(Box::new(RecordingHost::on_macos(26, 4)));
    let dirs = Dirs::under(home);
    let progress = memory();
    let fetcher = Arc::new(Fetcher::new(
        dirs.downloads(),
        Arc::new(RefusingTransport::default()),
        progress.clone(),
    ));
    let mut by_guest = qemu::by_guest(Arc::new(FakeBackend::new(&TestHost).with_checks(vec![passing("qemu")])));
    by_guest.extend(vz_parts(
        &dirs,
        Arc::new(ConfigFile::new(&dirs)),
        fetcher,
        host,
        progress.clone(),
    ));
    let engine = engine_with(
        dirs,
        host,
        Backends::new(by_guest).unwrap(),
        Arc::new(FakeGuests),
        progress,
    );

    engine.availability().expect("Linux and Windows guests run");
    let checks = engine.checks();
    let line = |name: &str| {
        checks
            .iter()
            .find(|check| check.name == name)
            .unwrap_or_else(|| panic!("no {name} line: {checks:?}"))
            .outcome
            .clone()
    };
    let helper = line("vz helper").expect_err("no helper is configured or published");
    assert!(helper.contains("vz_helper.path"), "{helper}");
    let macos = line("macos guests").expect("the requirement is said, not failed");
    assert!(macos.contains("macOS 27") && macos.contains("26.4"), "{macos}");
}

#[skuld::test]
fn availability_names_the_failing_line_of_the_second_backend_when_the_first_passes(
    #[fixture(unicode_home)] home: &Path,
) {
    let engine = engine_with_two_backends(
        home,
        vec![passing("linux")],
        vec![failing("windows", "the Windows backend is gone")],
    );

    assert_eq!(missing(engine.availability()), "the Windows backend is gone");
}

#[skuld::test]
fn availability_ignores_what_only_doctor_reports(#[fixture(unicode_home)] home: &Path) {
    let host: &'static RecordingHost = Box::leak(Box::new(RecordingHost::new()));
    let dirs = Dirs::under(home);
    host.tell_free_space(&dirs.data, Err("the disk is gone"));
    let engine = engine_with(
        dirs,
        host,
        as_qemu(Arc::new(FakeBackend::new(&TestHost))),
        Arc::new(FakeGuests),
        memory(),
    );

    engine
        .availability()
        .expect("free space is a doctor line, not availability");
}

#[skuld::test]
fn availability_asks_the_backend_for_brief_lines_and_doctor_for_full_ones(#[fixture(unicode_home)] home: &Path) {
    let backend = Arc::new(FakeBackend::new(&TestHost).with_checks(vec![passing("qemu")]));
    let engine = engine_with(
        Dirs::under(home),
        &TestHost,
        as_qemu(backend.clone()),
        Arc::new(FakeGuests),
        memory(),
    );

    engine.availability().expect("everything passes");
    engine.checks();

    assert_eq!(backend.details_asked(), [Detail::Brief, Detail::Full]);
}

#[skuld::test]
fn availability_does_not_ask_the_backend_once_the_accelerator_has_failed(#[fixture(unicode_home)] home: &Path) {
    let backend = Arc::new(FakeBackend::new(&TestHost).with_checks(vec![passing("qemu")]));
    let engine = engine_with(
        Dirs::under(home),
        &NoAccelHost,
        as_qemu(backend.clone()),
        Arc::new(FakeGuests),
        memory(),
    );

    assert_eq!(missing(engine.availability()), NO_ACCELERATOR);

    assert!(backend.details_asked().is_empty(), "{:?}", backend.details_asked());
}

#[skuld::test]
fn the_host_checks_name_the_accelerator_and_the_free_space_of_the_data_cache_and_state_directories(
    #[fixture(unicode_home)] home: &Path,
) {
    let host = RecordingHost::new();
    let dirs = Dirs::under(home);
    host.tell_free_space(&dirs.data, Ok(5 << 30));
    host.tell_free_space(&dirs.cache, Err("the disk is gone"));
    host.tell_free_space(&dirs.state, Ok(7 << 30));

    let checks = host_checks(&host, &dirs);

    let names: Vec<_> = checks.iter().map(|check| check.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "accelerator",
            "free space (data)",
            "free space (cache)",
            "free space (state)"
        ]
    );
    assert_eq!(checks[0].outcome, Ok("tcg".to_owned()));
    let data = checks[1].outcome.as_ref().expect("the data directory has room");
    assert!(data.contains(&crate::progress::human_bytes(5 << 30)), "{data}");
    assert!(data.contains(&dirs.data.display().to_string()), "{data}");
    let cache = checks[2]
        .outcome
        .as_ref()
        .expect_err("the cache directory cannot be asked");
    assert!(cache.contains("the disk is gone"), "{cache}");
    assert!(cache.contains(&dirs.cache.display().to_string()), "{cache}");
    let state = checks[3].outcome.as_ref().expect("the state directory has room");
    assert!(state.contains(&crate::progress::human_bytes(7 << 30)), "{state}");
    assert!(state.contains(&dirs.state.display().to_string()), "{state}");
}

#[skuld::test]
fn a_host_without_an_accelerator_fails_the_accelerator_line_with_what_is_missing(#[fixture(unicode_home)] home: &Path) {
    let checks = host_checks(&NoAccelHost, &Dirs::under(home));

    assert_eq!(checks[0].name, "accelerator");
    assert_eq!(checks[0].outcome, Err(NO_ACCELERATOR.to_owned()));
}

// These start a process, so they do not run on the owner's PC; CI and the deputy's runner do.

#[skuld::test]
fn a_tool_that_runs_passes_with_what_it_printed_and_one_that_does_not_exist_fails() {
    let mut version = std::process::Command::new("git");
    version.arg("--version");
    let git = tool_check("git", version);
    assert_eq!(git.name, "git");
    let printed = git.outcome.expect("the tests need git");
    assert!(printed.starts_with("git version"), "{printed}");

    let absent = tool_check(
        "devvm-no-such-tool-4f1c",
        std::process::Command::new("devvm-no-such-tool-4f1c"),
    );
    let why = absent.outcome.expect_err("there is no such tool");
    assert!(why.contains("devvm-no-such-tool-4f1c"), "{why}");
}

/// The test binary as a tool that prints `stdout` and `stderr` and ends with `code`.
fn tool_saying(stdout: &str, stderr: &str, code: i32) -> Command {
    helper::command("wrap-says", &[stdout, stderr, &code.to_string()])
}

#[skuld::test]
fn a_tool_that_prints_only_on_stderr_passes_with_its_first_line() {
    let ssh = tool_check("ssh", tool_saying("", "OpenSSH_9.6\nmore", 0));

    assert_eq!(ssh.outcome, Ok("OpenSSH_9.6".to_owned()));
}

#[skuld::test]
fn a_tool_that_prints_on_both_streams_passes_with_the_first_line_of_stdout() {
    let tool = tool_check("tool", tool_saying("\n  v1 \nv2", "note", 0));

    assert_eq!(tool.outcome, Ok("v1".to_owned()));
}

#[skuld::test]
fn a_tool_that_prints_nothing_passes_as_found() {
    assert_eq!(
        tool_check("tool", tool_saying("", "", 0)).outcome,
        Ok("found".to_owned())
    );
}

#[skuld::test]
fn a_tool_that_exits_non_zero_fails_with_the_first_line_it_said_on_stderr() {
    let why = tool_check("tool", tool_saying("on stdout", "usage: tool\nsecond line", 2))
        .outcome
        .expect_err("the tool exits with 2");

    // The message echoes the arguments, which hold the helper's text: assert on its tail.
    assert!(why.starts_with("`tool "), "{why}");
    assert!(why.contains(" failed ("), "{why}");
    assert!(why.ends_with("): usage: tool"), "{why}");
}

#[skuld::test]
fn a_tool_that_exits_non_zero_names_the_first_line_that_is_not_blank() {
    let why = tool_check(
        "tool",
        tool_saying(
            "",
            "
 
usage: tool
second line",
            2,
        ),
    )
    .outcome
    .expect_err("the tool exits with 2");

    assert!(why.ends_with("): usage: tool"), "{why}");
}

#[skuld::test]
fn a_tool_that_exits_non_zero_with_only_stdout_fails_with_the_first_line_of_stdout() {
    let why = tool_check(
        "tool",
        tool_saying(
            "not found
second line",
            "",
            2,
        ),
    )
    .outcome
    .expect_err("the tool exits with 2");

    assert!(why.ends_with("): not found"), "{why}");
}

#[skuld::test]
fn a_tool_that_exits_non_zero_without_a_word_fails_on_its_status_alone() {
    let why = tool_check("tool", tool_saying("", "", 3))
        .outcome
        .expect_err("the tool exits with 3");

    assert!(why.contains("failed"), "{why}");
    assert!(why.ends_with(')'), "{why}");
    assert!(!why.contains("): "), "{why}");
}

#[skuld::test]
fn a_tool_that_succeeds_with_only_blank_stdout_passes_with_the_first_line_of_stderr() {
    let tool = tool_check("tool", tool_saying("  \n\t\n", "\nnote\nmore", 0));

    assert_eq!(tool.outcome, Ok("note".to_owned()));
}

#[skuld::test]
fn the_engine_lists_the_host_checks_then_the_tools_then_the_backends(#[fixture(unicode_home)] home: &Path) {
    let engine = engine_checking(home, &TestHost, Some(vec![passing("qemu")]));

    let names: Vec<_> = engine.checks().into_iter().map(|check| check.name).collect();

    assert_eq!(
        names,
        [
            "accelerator",
            "free space (data)",
            "free space (cache)",
            "free space (state)",
            "ssh",
            "git",
            "qemu"
        ]
    );
}

#[skuld::test]
fn doctor_lists_the_lines_of_each_backend_in_table_order(#[fixture(unicode_home)] home: &Path) {
    let engine = engine_with_two_backends(
        home,
        vec![passing("linux one"), passing("linux two")],
        vec![passing("windows")],
    );

    let names: Vec<_> = engine.checks().into_iter().map(|check| check.name).collect();

    assert_eq!(
        names[names.len() - 3..],
        ["linux one", "linux two", "windows"],
        "{names:?}"
    );
}

#[skuld::test]
fn doctor_with_an_empty_table_prints_one_backend_line_saying_so(#[fixture(unicode_home)] home: &Path) {
    let engine = engine_checking(home, &TestHost, None);

    let checks = engine.checks();

    let backend: Vec<_> = checks.iter().filter(|check| check.name == "backend").collect();
    assert_eq!(backend.len(), 1, "{checks:?}");
    assert_eq!(checks.last(), Some(backend[0]), "{checks:?}");
    assert_eq!(
        backend[0].outcome,
        Err(format!(
            "no guests can run on {} hosts in this build of devvm",
            std::env::consts::OS
        ))
    );
}

#[skuld::test]
fn no_iso_line_exists_while_no_iso_was_keyed(#[fixture(unicode_home)] home: &Path) {
    let memo = IsoMemo::new(&Dirs::under(home));
    assert_eq!(iso_checks(&memo, &TestHost, &MemoryProgress::default()), []);
}

/// A copy of the fixture ISO `name` at `iso`, keyed into `memo`.
fn keyed(memo: &IsoMemo, iso: &Path, name: &str) {
    std::fs::copy(iso_fixture(name), iso).unwrap();
    key_iso(
        &TestHost,
        memo,
        iso,
        None,
        None,
        Arch::Amd64,
        &MemoryProgress::default(),
    )
    .unwrap();
}

#[skuld::test]
fn the_iso_line_rehashes_each_known_iso_and_names_a_changed_one(#[fixture(unicode_home)] home: &Path) {
    let memo = IsoMemo::new(&Dirs::under(home));
    let progress = MemoryProgress::default();
    let (fine, changed) = (home.join("fine.iso"), home.join("changed.iso"));
    keyed(&memo, &fine, "single-image.iso");
    keyed(&memo, &changed, "single-image.iso");
    // Same size and time, other bytes: only a rehash notices.
    let mtime = std::fs::metadata(&changed).unwrap().modified().unwrap();
    let mut bytes = std::fs::read(&changed).unwrap();
    *bytes.last_mut().unwrap() ^= 0xff;
    std::fs::write(&changed, bytes).unwrap();
    crate::host::set_modified(&changed, mtime).unwrap();

    let checks = iso_checks(&memo, &TestHost, &progress);
    assert_eq!(checks.len(), 2);
    assert_eq!(
        iso_line(&checks, &fine).outcome.clone().unwrap(),
        sha256_of(&fine).to_string()
    );
    let why = iso_line(&checks, &changed).outcome.clone().unwrap_err();
    assert!(why.contains("changed since it was keyed"), "{why}");
}

fn iso_line<'a>(checks: &'a [Check], iso: &Path) -> &'a Check {
    checks
        .iter()
        .find(|check| check.name == format!("iso {}", iso.display()))
        .unwrap_or_else(|| panic!("no line for {}: {checks:?}", iso.display()))
}

#[skuld::test]
fn an_iso_that_is_gone_is_information_with_the_remedy_not_a_failure(#[fixture(unicode_home)] home: &Path) {
    // A moved ISO looks like a deleted one: its old memo must not fail doctor.
    let memo = IsoMemo::new(&Dirs::under(home));
    let gone = home.join("gone.iso");
    keyed(&memo, &gone, "single-image.iso");
    std::fs::remove_file(&gone).unwrap();

    let checks = iso_checks(&memo, &TestHost, &MemoryProgress::default());
    let note = iso_line(&checks, &gone).outcome.clone().unwrap();
    assert!(note.contains("not found"), "{note}");
    assert!(note.contains("a build that names it where it is now"), "{note}");
}

#[skuld::test]
fn an_unreadable_iso_memo_is_quarantined_once_and_the_line_says_why(#[fixture(unicode_home)] home: &Path) {
    let dirs = Dirs::under(home);
    std::fs::create_dir_all(dirs.iso_memo()).unwrap();
    std::fs::write(dirs.iso_memo().join("junk.json"), b"[]").unwrap();
    let memo = IsoMemo::new(&dirs);
    let progress = MemoryProgress::default();

    let checks = iso_checks(&memo, &TestHost, &progress);
    assert_eq!(checks.len(), 1);
    let note = checks[0].outcome.clone().unwrap();
    assert!(note.contains("quarantine"), "{note}");
    assert!(note.contains("it is not a memo"), "the line names the reason: {note}");
    assert!(checks[0].name.contains("junk.json"), "{checks:?}");
    assert!(!dirs.iso_memo().join("junk.json").exists());

    assert_eq!(
        iso_checks(&memo, &TestHost, &progress),
        [],
        "the next run has nothing to say"
    );
}

#[skuld::test]
fn a_memo_that_turns_out_valid_under_the_lock_is_an_ordinary_iso_line(#[fixture(unicode_home)] home: &Path) {
    // `known` listed the file as unreadable; another process wrote a good memo there before it was moved.
    let dirs = Dirs::under(home);
    let memo = IsoMemo::new(&dirs);
    let iso = home.join("win.iso");
    keyed(&memo, &iso, "single-image.iso");
    let file = std::fs::read_dir(dirs.iso_memo())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|extension| extension == "json"))
        .unwrap();

    let stale = Known::Unreadable {
        file: file.clone(),
        why: "it is not a memo: torn".to_owned(),
    };
    let check = iso_check(&memo, &TestHost, stale, &MemoryProgress::default()).expect("a line for the ISO");
    assert_eq!(check.name, format!("iso {}", iso.display()));
    assert_eq!(check.outcome.unwrap(), sha256_of(&iso).to_string());
    assert!(file.exists(), "a good memo is never moved");
}
