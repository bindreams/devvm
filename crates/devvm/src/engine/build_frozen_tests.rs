//! `Engine::build` over the fake backend, with machines that launch: a fake machine is a frozen process, which only
//! Windows and macOS can spawn. The `copy` tests run `git`.

use std::path::Path;
use std::sync::Arc;

use super::build_tests::{
    Fixture, assert_a_failed_phase_commits_nothing, assert_a_failed_phase_publishes_nothing, chained_recipe, fixture,
    fixture_for, fixture_over, keys_of, no_instance_or_build_is_left, ran, recipe, recipe_in,
};
use crate::backend::fake::{FakeBackend, GuestScript};
use crate::copy::copy_tests::{add_all, new_repo, put};
use crate::engine::ListFilter;
use crate::guest::Guests;
use crate::guest::fake::FakeGuests;
use crate::progress::{Event, Outcome, TaskId, Total};
use crate::recipe::Recipe;
use crate::recipe::hash::LayerKey;
use crate::test_support::fixtures::{single_image_iso, unicode_home};
use crate::test_support::host::TestHost;
use crate::{Arch, BuildOptions, ErrorKind, GuestKind, Image};

fn layer_keys(image: &Image) -> Vec<LayerKey> {
    image.chain.refs().iter().map(|layer| layer.key).collect()
}

/// The commands of `copy` steps: the extraction of an uploaded archive.
fn extractions(fx: &Fixture) -> Vec<String> {
    fx.server
        .commands()
        .into_iter()
        .filter(|command| command.starts_with("sh -c ") && command.contains("tar -xf"))
        .collect()
}

#[skuld::test]
fn build_runs_each_step_once_in_order_and_publishes_one_layer_per_step(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let recipe = recipe(home, &["run: echo one", "run: echo two", "run: echo three"]);

    let image = fx.engine.build(&recipe, &BuildOptions::default()).unwrap();

    assert_eq!(ran(&fx), ["echo one", "echo two", "echo three"]);
    assert_eq!(layer_keys(&image), keys_of(&recipe), "the base and one layer per step");
    let events = fx.progress.events();
    for output in ["one", "two", "three"] {
        let line = Event::Output {
            line: output.to_owned(),
        };
        assert!(events.contains(&line), "{events:?}");
    }
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Note { text, .. } if text == "one")),
        "step output is not a note: {events:?}"
    );

    // Every layer exists now, so building again runs nothing.
    let again = fx.engine.build(&recipe, &BuildOptions::default()).unwrap();
    assert_eq!(ran(&fx).len(), 3, "a second build ran a step");
    assert_eq!(again.chain.refs(), image.chain.refs());
    no_instance_or_build_is_left(&fx);
}

#[skuld::test]
fn a_failing_run_step_names_its_index_command_and_status_and_publishes_nothing(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let recipe = recipe(home, &["run: echo one", "run: exit 3", "run: echo three"]);
    let keys = keys_of(&recipe);

    let error = fx.engine.build(&recipe, &BuildOptions::default()).err().unwrap();

    assert_eq!(error.kind(), ErrorKind::Recipe, "{error}");
    let message = error.message();
    assert!(message.contains("r: step 2 of 3"), "{message}");
    assert!(message.contains("`exit 3`"), "{message}");
    assert!(message.contains("exit code 3"), "{message}");
    assert!(
        !message.contains("the end of"),
        "a step that printed nothing adds no tail: {message}"
    );
    assert_eq!(ran(&fx), ["echo one", "exit 3"], "the steps after it never ran");
    let store = fx.engine.store().unwrap();
    assert!(store.lookup(&keys[1]).unwrap().is_some(), "the step before it is kept");
    assert!(store.lookup(&keys[2]).unwrap().is_none(), "nothing is published for it");
    assert!(store.lookup(&keys[3]).unwrap().is_none());
    no_instance_or_build_is_left(&fx);
}

#[skuld::test]
fn a_failed_step_error_ends_with_what_the_step_printed(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let recipe = recipe(home, &["run: say-error-and-exit-125"]);

    let error = fx.engine.build(&recipe, &BuildOptions::default()).err().unwrap();

    assert!(
        error
            .message()
            .ends_with("\nthe end of the step's output:\ndevvm-error: x: y"),
        "{error}"
    );
}

/// `(label, parent's label, outcome)` of every task in `events`, in the order the tasks ended.
fn tasks_ended(events: &[Event]) -> Vec<(String, Option<String>, Outcome)> {
    let label_of = |wanted: TaskId| {
        events.iter().find_map(|event| match event {
            Event::Begin { id, label, .. } if *id == wanted => Some(label.clone()),
            _ => None,
        })
    };
    events
        .iter()
        .filter_map(|event| {
            let Event::End { id, outcome } = event else { return None };
            let parent = events.iter().find_map(|event| match event {
                Event::Begin { id: begun, parent, .. } if begun == id => Some(*parent),
                _ => None,
            })?;
            Some((label_of(*id)?, parent.and_then(label_of), *outcome))
        })
        .filter(|(label, _, _)| label.starts_with("building ") || label.contains(": step "))
        .collect()
}

#[skuld::test]
fn a_build_nests_its_steps_under_one_building_task(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let recipe = recipe(home, &["run: echo one", "run: echo two"]);
    let building = format!("building {}", recipe.name);

    fx.engine.build(&recipe, &BuildOptions::default()).unwrap();

    let events = fx.progress.events();
    assert_eq!(
        tasks_ended(&events),
        [
            ("r: step 1 of 2".to_owned(), Some(building.clone()), Outcome::Finished),
            ("r: step 2 of 2".to_owned(), Some(building.clone()), Outcome::Finished),
            (building.clone(), None, Outcome::Finished),
        ]
    );
    let Some(Event::Begin { id, total, .. }) = events
        .iter()
        .find(|event| matches!(event, Event::Begin { label, .. } if *label == building))
    else {
        panic!("{events:?}")
    };
    assert_eq!(*total, Total::Items(3), "the base and one layer per step");
    let positions: Vec<u64> = events
        .iter()
        .filter_map(|event| match event {
            Event::Advance { id: advanced, position } if advanced == id => Some(*position),
            _ => None,
        })
        .collect();
    assert_eq!(positions, [1, 2, 3]);
    let steps: Vec<TaskId> = events
        .iter()
        .filter_map(|event| match event {
            Event::Begin { id, label, .. } if label.contains(": step ") => Some(*id),
            _ => None,
        })
        .collect();
    let statuses_of = |task: &dyn Fn(TaskId) -> bool| -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Status { id, text } if task(*id) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    };
    let (off, commit) = ("waiting for the guest to power off", "committing the step's layer");
    assert_eq!(
        statuses_of(&|id| steps.contains(&id)),
        ["echo one", off, commit, "echo two", off, commit]
    );
    // Each step has a task of its own below it for the wait for the guest.
    for step in &steps {
        let waits: Vec<TaskId> = events
            .iter()
            .filter_map(|event| match event {
                Event::Begin { id, parent, .. } if *parent == Some(*step) => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(statuses_of(&|id| waits.contains(&id)), ["waiting for SSH"], "{step:?}");
    }
}

#[skuld::test]
fn a_failing_step_of_the_child_recipe_is_named_by_the_child_and_its_own_position(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let recipe = chained_recipe(
        home,
        &["run: echo one", "run: echo two", "run: echo three"],
        &["run: exit 3", "run: echo five"],
    );

    let error = fx.engine.build(&recipe, &BuildOptions::default()).err().unwrap();

    let message = error.message();
    assert!(message.contains("top: step 1 of 2"), "{message}");
    assert!(!message.contains("of 5"), "{message}");
}

#[skuld::test]
fn the_step_task_label_names_the_recipe_and_position(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let recipe = chained_recipe(home, &["run: echo one"], &["run: echo two", "run: echo three"]);

    fx.engine.build(&recipe, &BuildOptions::default()).unwrap();

    let building = "building top".to_owned();
    let events = fx.progress.events();
    assert_eq!(
        tasks_ended(&events),
        [
            (
                "base: step 1 of 1".to_owned(),
                Some(building.clone()),
                Outcome::Finished
            ),
            ("top: step 1 of 2".to_owned(), Some(building.clone()), Outcome::Finished),
            ("top: step 2 of 2".to_owned(), Some(building.clone()), Outcome::Finished),
            (building, None, Outcome::Finished),
        ]
    );
}

#[skuld::test]
fn a_failing_step_ends_every_open_task_abandoned(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let recipe = recipe(home, &["run: echo one", "run: exit 3"]);
    let building = format!("building {}", recipe.name);

    fx.engine.build(&recipe, &BuildOptions::default()).err().unwrap();

    assert_eq!(
        tasks_ended(&fx.progress.events()),
        [
            ("r: step 1 of 2".to_owned(), Some(building.clone()), Outcome::Finished),
            ("r: step 2 of 2".to_owned(), Some(building.clone()), Outcome::Abandoned),
            (building, None, Outcome::Abandoned),
        ]
    );
}

/// The commands the server was given that a step ran or that flushed it, in order.
fn steps_and_flushes(fx: &Fixture) -> Vec<String> {
    fx.server
        .commands()
        .into_iter()
        .filter(|command| command.starts_with("bash -c ") || *command == flush_command() || command.contains("tar -xf"))
        .collect()
}

/// What the server is given for the guest's flush: the fake guest joins the argv with spaces.
fn flush_command() -> String {
    FakeGuests.os(GuestKind::Linux).unwrap().flush_command().argv.join(" ")
}

#[skuld::test]
fn each_step_is_followed_by_the_guests_flush_as_a_command_of_its_own(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let repo = new_repo(home, "repo");
    put(&repo, "a.txt", b"a");
    add_all(&repo);
    let recipe = recipe_in(
        &repo,
        "",
        &[
            "run: echo one",
            "copy: { from: git-tracked, to: \"~/p\" }",
            "run: echo two",
        ],
    );

    fx.engine.build(&recipe, &BuildOptions::default()).unwrap();

    let commands = steps_and_flushes(&fx);
    let shape: Vec<&str> = commands
        .iter()
        .map(|command| match command.as_str() {
            command if command == flush_command() => "flush",
            command if command.starts_with("bash -c ") => "run",
            _ => "extract",
        })
        .collect();
    assert_eq!(
        shape,
        ["run", "flush", "extract", "flush", "run", "flush"],
        "{commands:?}"
    );
    assert_eq!(
        commands[0], "bash -c echo one",
        "the flush is not appended to the user's script"
    );
    no_instance_or_build_is_left(&fx);
}

#[skuld::test]
fn a_flush_that_fails_commits_nothing_and_says_so(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    fx.guests.flush_runs("exit 1");
    let recipe = recipe(home, &["run: echo one"]);
    let keys = keys_of(&recipe);

    let error = fx.engine.build(&recipe, &BuildOptions::default()).err().unwrap();

    let message = error.message();
    assert!(message.contains("step 1 of 1"), "{message}");
    assert!(message.contains("flush"), "{message}");
    assert!(message.contains("exit code 1"), "{message}");
    assert!(
        fx.engine.store().unwrap().lookup(&keys[1]).unwrap().is_none(),
        "a disk whose flush failed is not a layer"
    );
    no_instance_or_build_is_left(&fx);
}

#[skuld::test]
fn a_flush_whose_session_is_lost_names_the_step_and_the_flush_and_commits_nothing(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = fixture(home);
    // The channel closes with no exit status: an error, not a status.
    fx.guests.flush_runs("close-no-status");
    let recipe = recipe(home, &["run: echo one"]);
    let keys = keys_of(&recipe);

    let error = fx.engine.build(&recipe, &BuildOptions::default()).err().unwrap();

    let message = error.message();
    assert!(message.contains("step 1 of 1"), "{message}");
    assert!(message.contains("flush"), "{message}");
    assert!(
        fx.engine.store().unwrap().lookup(&keys[1]).unwrap().is_none(),
        "a disk whose flush was lost is not a layer"
    );
    no_instance_or_build_is_left(&fx);
}

#[skuld::test]
fn a_run_step_whose_session_is_lost_names_the_step_and_its_command(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let recipe = recipe(home, &["run: echo one", "run: close-no-status"]);

    let error = fx.engine.build(&recipe, &BuildOptions::default()).err().unwrap();

    let message = error.message();
    assert!(message.contains("step 2 of 2"), "{message}");
    assert!(message.contains("`close-no-status`"), "{message}");
    no_instance_or_build_is_left(&fx);
}

// A channel that closes without a status stands in for a VM that ends during the step.
#[skuld::test]
fn a_failed_build_step_names_a_serial_log_that_exists_after_the_build_returns(#[fixture(unicode_home)] home: &Path) {
    let script: GuestScript = Arc::new(|_, spec, _| {
        std::fs::write(&spec.serial_log, "booting\nstep guest console\n").unwrap();
    });
    let fx = fixture_over(home, FakeBackend::new(&TestHost).with_guest(script));
    let recipe = recipe(home, &["run: close-no-status"]);

    let error = fx.engine.build(&recipe, &BuildOptions::default()).err().unwrap();

    no_instance_or_build_is_left(&fx);
    let copy = error.serial_log().expect("the error names the serial log");
    assert_eq!(copy.parent(), Some(fx.dirs.logs().as_path()), "{error}");
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "booting\nstep guest console\n");
    assert!(error.message().ends_with("booting\nstep guest console"), "{error}");
}

#[skuld::test]
fn a_shell_the_guest_does_not_have_names_the_step_and_its_command(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let recipe = recipe(
        home,
        &["run: dir
    shell: cmd"],
    );

    let error = fx.engine.build(&recipe, &BuildOptions::default()).err().unwrap();

    let message = error.message();
    assert!(message.contains("step 1 of 1"), "{message}");
    // The upfront check names the step by its first line.
    assert!(message.contains("step 1 of 1 (dir)"), "{message}");
    assert!(message.contains("does not exist in a Linux guest"), "{message}");
    no_instance_or_build_is_left(&fx);
}

#[skuld::test]
fn a_shutdown_that_fails_commits_nothing_and_says_so(#[fixture(unicode_home)] home: &Path) {
    let (fx, error) = assert_a_failed_phase_commits_nothing(
        home,
        FakeBackend::new(&TestHost).with_failing_shutdown(),
        "shutting the guest down",
        "does not power down",
    );
    assert_eq!(fx.fake.launches(), 1);
    assert!(error.message().contains("the VM was killed"), "{error}");
}

#[skuld::test]
fn a_step_whose_guest_does_not_shut_down_in_time_is_killed_and_commits_nothing(#[fixture(unicode_home)] home: &Path) {
    let console: GuestScript = Arc::new(|_, spec, _| std::fs::write(&spec.serial_log, "going down\n").unwrap());
    let (fx, error) = assert_a_failed_phase_commits_nothing(
        home,
        FakeBackend::new(&TestHost)
            .with_guests_that_stay_up()
            .with_guest(console),
        "shutting the guest down",
        "the guest did not power off within 2h",
    );

    assert_eq!(error.kind(), ErrorKind::TimedOut, "{error}");
    let message = error.message();
    assert!(message.contains("the VM was killed"), "{message}");
    for of_stop in ["--kill", "--timeout", "devvm stop", "`stop`", "`start`"] {
        assert!(!message.contains(of_stop), "a build has no {of_stop}: {message}");
    }
    let copy = error.serial_log().expect("the error names the serial log");
    assert_eq!(copy.parent(), Some(fx.dirs.logs().as_path()), "{error}");
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "going down\n");
    assert_eq!(fx.progress.warnings(), [""; 0], "the killed VM is cleaned up");
}

/// As when QEMU crashes, or is killed, after its guest took the request to shut down.
#[skuld::test]
fn a_step_whose_vm_ends_with_a_failure_status_commits_nothing(#[fixture(unicode_home)] home: &Path) {
    let console: GuestScript = Arc::new(|_, spec, _| std::fs::write(&spec.serial_log, "going down\n").unwrap());
    let (fx, error) = assert_a_failed_phase_commits_nothing(
        home,
        FakeBackend::new(&TestHost).with_crashing_shutdown().with_guest(console),
        "shutting the guest down",
        "the VM failed as it ended: the fake VM ended with exit",
    );

    assert_eq!(error.kind(), ErrorKind::Io, "{error}");
    assert!(!error.message().contains("the VM ended by itself"), "{error}");
    assert!(!error.message().contains("the VM was killed"), "{error}");
    let copy = error.serial_log().expect("the error names the serial log");
    assert_eq!(std::fs::read_to_string(copy).unwrap(), "going down\n");
    assert_eq!(fx.progress.warnings(), [""; 0], "the ended VM is cleaned up");
}

/// The kill of the shutdown fails, and so does the one of the drop, which leaves the instance to the next command.
#[skuld::test]
fn a_step_whose_guest_can_be_neither_shut_down_nor_killed_commits_nothing(#[fixture(unicode_home)] home: &Path) {
    let (fx, error) = assert_a_failed_phase_publishes_nothing(
        home,
        FakeBackend::new(&TestHost)
            .with_guests_that_stay_up()
            .with_failing_kill(),
        "shutting the guest down",
        "the fake machine's kill fails",
    );

    let message = error.message();
    assert!(message.contains("the guest did not power off within 2h"), "{message}");
    assert!(!message.contains("the VM was killed"), "{message}");
    let warnings = fx.progress.warnings();
    let of_the_drop = "its VM could not be killed (the fake machine's kill fails)";
    assert!(
        warnings.iter().any(|warning| warning.contains(of_the_drop)),
        "the drop tries again: {warnings:?}"
    );
}

#[skuld::test]
fn a_layer_that_cannot_be_committed_names_the_step_and_publishes_nothing(#[fixture(unicode_home)] home: &Path) {
    assert_a_failed_phase_commits_nothing(
        home,
        FakeBackend::new(&TestHost).with_failing_commit(),
        "committing the step's layer",
        "the fake storage cannot commit",
    );
}

#[skuld::test]
fn a_transient_build_instance_is_removed_after_success_and_after_failure(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);

    fx.engine
        .build(&recipe(home, &["run: echo one"]), &BuildOptions::default())
        .unwrap();
    assert_eq!(fx.fake.launches(), 1);
    assert!(fx.engine.list(ListFilter::All).unwrap().is_empty());

    fx.engine
        .build(
            &recipe(home, &["run: echo one", "run: exit 1"]),
            &BuildOptions::default(),
        )
        .err()
        .unwrap();
    assert_eq!(fx.fake.launches(), 2, "the first step is cached, the second ran");
    assert!(fx.engine.list(ListFilter::All).unwrap().is_empty());
    // The instances' directories are gone, not only their names.
    let left: Vec<_> = std::fs::read_dir(fx.dirs.instances())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[skuld::test]
fn a_finished_or_failed_build_leaves_no_build_directory_and_no_lock_file(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let repo = new_repo(home, "repo");
    put(&repo, "a.txt", b"a");
    add_all(&repo);
    let steps = ["copy: { from: git-tracked, to: \"~/p\" }"];

    fx.engine
        .build(&recipe_in(&repo, "", &steps), &BuildOptions::default())
        .unwrap();
    no_instance_or_build_is_left(&fx);

    // The snapshot is made before any step runs; this build fails at its step.
    let failing = ["copy: { from: git-tracked, to: \"~root/p\" }"];
    fx.engine
        .build(&recipe_in(&repo, "", &failing), &BuildOptions::default())
        .err()
        .unwrap();
    no_instance_or_build_is_left(&fx);
}

// Resources ===========================================================================================================

#[skuld::test]
fn every_step_instance_gets_the_recipes_disk_unchanged_and_a_bigger_disk_shares_no_layer(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = fixture(home);
    let steps = ["run: echo one", "run: echo two"];

    let default = fx
        .engine
        .build(&recipe(home, &steps), &BuildOptions::default())
        .unwrap();
    assert_eq!(fx.fake.disk_sizes(), [None, None]);

    let bigger = fx
        .engine
        .build(
            &recipe_in(home, "resources:\n  disk: 20GiB\n", &steps),
            &BuildOptions::default(),
        )
        .unwrap();
    assert_eq!(fx.fake.disk_sizes()[2..], [Some(20 << 30), Some(20 << 30)]);
    let (default, bigger) = (layer_keys(&default), layer_keys(&bigger));
    assert!(
        default.iter().all(|key| !bigger.contains(key)),
        "the disk size is in every key: {default:?} {bigger:?}"
    );
}

// Copy steps ==========================================================================================================

#[skuld::test]
fn a_copy_step_issues_one_command_that_extracts_then_removes_the_archive_outside_the_destination(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = fixture(home);
    let repo = new_repo(home, "repo");
    put(&repo, "a.txt", b"tracked");
    put(&repo, "dir/b.txt", b"also tracked");
    add_all(&repo);

    fx.engine
        .build(
            &recipe_in(&repo, "", &["copy: { from: git-tracked, to: \"~/p q\" }"]),
            &BuildOptions::default(),
        )
        .unwrap();

    let commands = extractions(&fx);
    assert_eq!(commands.len(), 1, "{commands:?}");
    let (_, arguments) = commands[0]
        .split_once(" devvm-copy ")
        .expect("the paths follow the script");
    let (destination, archive) = arguments.split_once(" /tmp/").expect("the archive is in /tmp");
    assert_eq!(destination, "/home/user/p q");
    let name = archive
        .strip_prefix("devvm-copy-")
        .and_then(|rest| rest.strip_suffix(".tar"))
        .unwrap();
    assert!(crate::random::is_hex(name, 16), "{archive}");
    // The tar the guest was given holds the tracked files.
    let uploaded = std::fs::File::open(fx.server.root().join("tmp").join(archive)).unwrap();
    let mut names: Vec<String> = tar::Archive::new(uploaded)
        .entries()
        .unwrap()
        .map(|entry| entry.unwrap().path().unwrap().display().to_string())
        .collect();
    names.sort();
    assert!(
        names.contains(&"a.txt".to_owned()) && names.contains(&"dir/b.txt".to_owned()),
        "{names:?}"
    );
}

#[skuld::test]
fn two_copy_steps_over_one_destination_overwrite_in_order(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let repo = new_repo(home, "repo");
    put(&repo, "a.txt", b"tracked");
    add_all(&repo);
    let step = "copy: { from: git-tracked, to: \"~/p\" }";

    let image = fx
        .engine
        .build(
            &recipe_in(&repo, "", &[step, "run: echo between", step]),
            &BuildOptions::default(),
        )
        .unwrap();

    let commands = fx.server.commands();
    let position = |needle: &str| commands.iter().position(|command| command.contains(needle)).unwrap();
    let extracting: Vec<usize> = commands
        .iter()
        .enumerate()
        .filter(|(_, command)| command.contains("tar -xf"))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(extracting.len(), 2);
    assert!(extracting[0] < position("echo between") && position("echo between") < extracting[1]);
    let archives: Vec<&str> = extracting
        .iter()
        .map(|index| commands[*index].rsplit_once(' ').unwrap().1)
        .collect();
    assert_ne!(archives[0], archives[1], "each step uploads an archive of its own");
    assert_eq!(image.chain.layers().len(), 4);
}

#[skuld::test]
fn touching_only_a_tracked_file_reuses_every_layer_before_copy(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let repo = new_repo(home, "repo");
    put(&repo, "a.txt", b"tracked");
    add_all(&repo);
    let recipe = recipe_in(
        &repo,
        "",
        &[
            "run: echo before",
            "copy: { from: git-tracked, to: \"~/p\" }",
            "run: echo after",
        ],
    );

    let first = layer_keys(&fx.engine.build(&recipe, &BuildOptions::default()).unwrap());
    // An untracked file is not in the snapshot.
    put(&repo, "untracked.txt", b"never copied");
    let untracked = layer_keys(&fx.engine.build(&recipe, &BuildOptions::default()).unwrap());
    assert_eq!(untracked, first, "an untracked file changes no layer");
    put(&repo, "a.txt", b"edited");
    let edited = layer_keys(&fx.engine.build(&recipe, &BuildOptions::default()).unwrap());

    assert_eq!(
        edited[..2],
        first[..2],
        "the base and the steps before the copy are reused"
    );
    assert_ne!(edited[2], first[2], "the copy's layer follows the files");
    assert_ne!(edited[3], first[3], "and so do the layers after it");
    assert_eq!(
        ran(&fx),
        ["echo before", "echo after", "echo after"],
        "the step before the copy ran once"
    );
}

#[skuld::test]
fn a_tilde_user_destination_is_a_usage_error_before_any_upload(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let repo = new_repo(home, "repo");
    put(&repo, "a.txt", b"tracked");
    add_all(&repo);

    let error = fx
        .engine
        .build(
            &recipe_in(&repo, "", &["copy: { from: git-tracked, to: \"~root/x\" }"]),
            &BuildOptions::default(),
        )
        .err()
        .unwrap();

    assert_eq!(error.kind(), ErrorKind::Usage, "{error}");
    let message = error.message();
    assert!(message.contains("step 1 of 1"), "{message}");
    assert!(
        message.contains("(resolving the destination of copy to ~root/x)"),
        "the refusal is not an upload failure: {message}"
    );
    assert!(extractions(&fx).is_empty());
    let uploaded: Vec<_> = std::fs::read_dir(fx.server.root().join("tmp")).unwrap().collect();
    assert!(uploaded.is_empty(), "nothing was uploaded: {uploaded:?}");
}

#[skuld::test]
fn an_error_of_the_layer_store_around_a_step_names_the_step(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let recipe = recipe(home, &["run: echo one", "run: echo two"]);
    let keys = keys_of(&recipe);
    // A file where the second layer's directory belongs: the store cannot read or make it.
    std::fs::create_dir_all(fx.dirs.layers()).unwrap();
    std::fs::write(fx.dirs.layers().join(keys[2].to_string()), b"in the way").unwrap();

    let error = fx.engine.build(&recipe, &BuildOptions::default()).err().unwrap();

    let message = error.message();
    assert!(
        message.starts_with("r: step 2 of 2 (building the step's layer): "),
        "{message}"
    );
    assert!(
        !message.contains("step 2 of 2 (building the step's layer): r: step"),
        "{message}"
    );
    assert!(
        fx.engine.store().unwrap().lookup(&keys[1]).unwrap().is_some(),
        "the step before it is kept"
    );
    no_instance_or_build_is_left(&fx);
}

#[skuld::test]
fn a_copy_step_whose_upload_fails_names_the_step_and_the_upload_and_commits_nothing(
    #[fixture(unicode_home)] home: &Path,
) {
    let fx = fixture(home);
    let repo = new_repo(home, "repo");
    put(&repo, "a.txt", b"tracked");
    add_all(&repo);
    // The archive goes to the guest's `/tmp`; here it is a file, so nothing can be put below it.
    let tmp = fx.server.root().join("tmp");
    std::fs::remove_dir(&tmp).unwrap();
    std::fs::write(&tmp, b"not a directory").unwrap();

    let error = fx
        .engine
        .build(
            &recipe_in(&repo, "", &["copy: { from: git-tracked, to: \"~/p\" }"]),
            &BuildOptions::default(),
        )
        .err()
        .unwrap();

    let message = error.message();
    assert!(
        message.contains("step 1 of 1 (uploading the files of copy to ~/p)"),
        "{message}"
    );
    assert!(extractions(&fx).is_empty(), "the extraction ran after a failed upload");
    no_instance_or_build_is_left(&fx);
}

/// A Windows recipe that copies the fixture ISO to `home` and then takes `steps`.
fn windows_recipe(home: &Path, steps: &[&str]) -> Recipe {
    std::fs::copy(single_image_iso(Arch::host()), home.join("win.iso")).unwrap();
    let steps: String = steps
        .iter()
        .map(|step| {
            format!(
                "  - {step}
"
            )
        })
        .collect();
    Recipe::parse(
        &format!(
            "from: {{ iso: win.iso }}
steps:
{steps}"
        ),
        &home.join("r.devvm.yaml"),
    )
    .unwrap()
}

#[skuld::test]
fn a_build_runs_and_commits_its_steps_through_the_backend_of_the_recipes_guest_kind(
    #[fixture(unicode_home)] home: &Path,
) {
    for kind in [GuestKind::Linux, GuestKind::Windows] {
        let home = &home.join(kind.as_str());
        std::fs::create_dir_all(home).unwrap();
        let fx = fixture_for(home, kind);
        let steps = ["run: echo one"];
        let of_kind = match kind {
            GuestKind::Windows => windows_recipe(home, &steps),
            _ => recipe(home, &steps),
        };

        fx.engine.build(&of_kind, &BuildOptions::default()).unwrap();

        assert_eq!(fx.fake.launches(), 1, "{}", kind.as_str());
        no_instance_or_build_is_left(&fx);
    }
}

#[skuld::test]
fn a_set_step_builds_as_an_elevated_step_and_changes_the_key(#[fixture(unicode_home)] home: &Path) {
    let fx = fixture(home);
    let plain = windows_recipe(home, &["run: echo one"]);
    let with_set = windows_recipe(home, &["run: echo one", "set: { uac: auto-approve }"]);

    let before = layer_keys(&fx.engine.build(&plain, &BuildOptions::default()).unwrap());
    assert!(
        !fx.server
            .commands()
            .iter()
            .any(|command| command.contains("SSH_BROKER_ELEVATION"))
    );
    let after = layer_keys(&fx.engine.build(&with_set, &BuildOptions::default()).unwrap());

    // The layers up to the step are reused, and the step is a layer of its own.
    assert_eq!(after[..before.len()], before[..]);
    assert_eq!(after.len(), before.len() + 1);
    let commands = fx.server.commands();
    let sets: Vec<&String> = commands
        .iter()
        .filter(|command| command.contains("SSH_BROKER_ELEVATION"))
        .collect();
    assert_eq!(sets.len(), 1, "{commands:?}");
    for part in ["auto-approve", "Machine"] {
        assert!(sets[0].contains(part), "{part}: {}", sets[0]);
    }
    no_instance_or_build_is_left(&fx);
}
