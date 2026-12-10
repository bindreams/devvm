//! What Linux and macOS guests share: commands run by `bash` through sshd, paths as the guest's own, POSIX shells and
//! `tar`. Each guest passes its own line limit and name.

use crate::access::paths::expand_guest_path;
use crate::recipe::Shell;
use crate::{Command, Error, ErrorKind, Result, RunAs};

mod wrap;

pub(crate) use wrap::{LineLimit, wrap};

#[cfg(test)]
#[path = "posix_tests.rs"]
mod posix_tests;

/// [`crate::guest::GuestOs::semantics_version`]: bumped whenever `wrap`, `user:`, `cwd:` or elevation behavior changes.
pub(crate) const SEMANTICS_VERSION: u32 = 1;

/// The shell script of a `copy` step's one guest command. `$1` is the destination directory, `$2` the uploaded archive.
/// The archive is removed whatever the extraction did, and the command ends with the extraction's status.
const EXTRACT: &str = r#"mkdir -p -- "$1" && tar -xf "$2" -C "$1"; status=$?; rm -f -- "$2"; exit $status"#;

/// [`crate::guest::GuestOs::sftp_path`]. Total. A `~user/...` path was refused where it entered (`check_guest_path`);
/// here it passes unchanged.
pub(crate) fn sftp_path(guest_path: &str, home: &str) -> String {
    expand_guest_path(guest_path, home)
}

/// [`crate::guest::GuestOs::user_path`]. The server's paths are the guest's own, so there is nothing to undo; a `~` the
/// user wrote is already expanded.
pub(crate) fn user_path(sftp_path: &str) -> String {
    sftp_path.to_owned()
}

/// [`crate::guest::GuestOs::shell_argv`]: `bash` by default, and `pwsh` where a step installed it. `cmd` is a `recipe`
/// error naming the guest as `guest`.
pub(crate) fn shell_argv(guest: &str, shell: Option<Shell>, script: &str) -> Result<Vec<String>> {
    let program: &[&str] = match shell {
        None | Some(Shell::Bash) => &["bash", "-c"],
        Some(Shell::Sh) => &["sh", "-c"],
        Some(Shell::Pwsh) => &["pwsh", "-NoProfile", "-Command"],
        Some(Shell::Cmd) => {
            return Err(Error::new(
                ErrorKind::Recipe,
                format!("the shell `cmd` does not exist in a {guest} guest"),
            ));
        }
    };
    Ok(program
        .iter()
        .map(|part| (*part).to_owned())
        .chain([script.to_owned()])
        .collect())
}

/// [`crate::guest::GuestOs::extract_command`]. The paths are arguments of the script, never text in it, so no quoting
/// of theirs is written here: the guest's own wrapping quotes them. The archive is outside `destination` and gone
/// before the disk is committed, so no later layer or instance carries it.
pub(crate) fn extract_command(destination: &str, archive: &str) -> Command {
    let mut argv = vec!["sh".to_owned(), "-c".to_owned(), EXTRACT.to_owned()];
    argv.extend(["devvm-copy".to_owned(), destination.to_owned(), archive.to_owned()]);
    Command {
        argv,
        run_as: RunAs::User,
        cwd: None,
    }
}
