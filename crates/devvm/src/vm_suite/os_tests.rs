//! The OS's answers about a process, against a real one.

use std::sync::mpsc;

use super::os::Watch;
use crate::contain::contain_tests::Sleeper;
use crate::test_groups::{Group, vm_group};

#[skuld::test]
fn a_watch_asked_while_the_process_runs_gives_its_status_once_it_is_killed(#[fixture(vm_group)] _group: &Group) {
    let mut sleeper = Sleeper::spawn();
    let watch = Watch::new(sleeper.child.id()).expect("a running process can be watched");
    let (asking, asked) = mpsc::channel();
    std::thread::scope(|scope| {
        let answer = scope.spawn(|| {
            asking.send(()).unwrap();
            watch.exit_code()
        });
        asked.recv().unwrap();
        sleeper.child.kill().unwrap();
        assert_ne!(answer.join().unwrap(), 0, "a kill is not an exit with 0");
    });
}
