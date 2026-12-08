//! What `devvm doctor` checks, and what `availability` is made of.
//!
//! The engine states the host's own pieces (the accelerator, room to work in, the tools devvm runs) and each backend
//! states its own, so no QEMU name appears here.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use super::Engine;
use crate::backend::{Check, Detail};
use crate::copy::Git;
use crate::host::Host;
use crate::iso::{IsoMemo, Known, QuarantineOutcome};
use crate::progress::{Progress, human_bytes};
use crate::store::fetch::Transport;
use crate::{Arch, Dirs, ErrorKind, Result, Sha256, Unavailable};

#[cfg(test)]
#[path = "checks_tests.rs"]
mod checks_tests;

impl Engine {
    /// Every line of `devvm doctor` for this process's environment, in the order to print them. Builds the engine as
    /// [`Engine::from_env`] does, reaping included, but does not fail on an unreadable `config.yaml`: the QEMU line
    /// says so instead. The one `Err` left is `Dirs::from_env`, before any line exists. Used by `devvm-cli`; not a
    /// documented API.
    #[doc(hidden)]
    pub fn doctor_checks(progress: Arc<dyn Progress>, transport: Arc<dyn Transport>) -> Result<Vec<Check>> {
        Engine::build_from_env(progress, transport).map(|(engine, _)| engine.checks())
    }

    /// Every line of `devvm doctor`, in the order to print them: the host's accelerator, the free space of the data, the
    /// cache and the state directory, the `ssh` and `git` that devvm runs, then each backend's own. A line that fails
    /// does not stop the others.
    pub(crate) fn checks(&self) -> Vec<Check> {
        let mut checks = host_checks(self.host, &self.dirs);
        checks.push(ssh_check(self.host));
        checks.push(git_check(self.host, self.progress.as_ref()));
        checks.extend(iso_checks(&IsoMemo::new(&self.dirs), self.host, self.progress.as_ref()));
        checks.extend(self.backend_checks(Detail::Full));
        checks
    }

    /// Whether this host can run VMs; what is missing otherwise. The first failing line among the accelerator and the
    /// backends', with the backends asked only when the accelerator passes, and only [`Detail::Brief`]. Free space and
    /// the tools are `doctor` lines only.
    pub fn availability(&self) -> std::result::Result<(), Unavailable> {
        accelerator_check(self.host)
            .outcome
            .err()
            .or_else(|| {
                self.backend_checks(Detail::Brief)
                    .into_iter()
                    .find_map(|check| check.outcome.err())
            })
            .map_or(Ok(()), |missing| Err(Unavailable { missing }))
    }

    /// The lines of each backend, or the one line that says there is none.
    fn backend_checks(&self, detail: Detail) -> Vec<Check> {
        let mut backends = self.backends().all().peekable();
        if backends.peek().is_none() {
            return vec![Check {
                name: "backend".to_owned(),
                outcome: Err(format!(
                    "no guests can run on {} hosts in this build of devvm",
                    std::env::consts::OS
                )),
            }];
        }
        backends.flat_map(|backend| backend.checks(detail)).collect()
    }
}

/// The accelerator and the free space of the data, the cache and the state directory: what `host` answers.
fn host_checks(host: &dyn Host, dirs: &Dirs) -> Vec<Check> {
    vec![
        accelerator_check(host),
        space_check(host, "data", &dirs.data),
        space_check(host, "cache", &dirs.cache),
        space_check(host, "state", &dirs.state),
    ]
}

fn accelerator_check(host: &dyn Host) -> Check {
    Check {
        name: "accelerator".to_owned(),
        outcome: match host.accelerator(Arch::host()) {
            Ok(accel) => Ok(accel.name().to_owned()),
            Err(missing) => Err(missing.missing),
        },
    }
}

/// The free space in `dir`; a directory that is not there yet is asked through its nearest ancestor.
fn space_check(host: &dyn Host, what: &str, dir: &Path) -> Check {
    Check {
        name: format!("free space ({what})"),
        outcome: match host.free_space(dir) {
            Ok(bytes) => Ok(format!("{} free in {}", human_bytes(bytes), dir.display())),
            Err(e) => Err(format!("cannot tell the free space in {}: {e}", dir.display())),
        },
    }
}

/// One line per Windows ISO a build has keyed: the ISO is hashed again, and the line fails when it is no longer the one
/// the memo hashed. An ISO that is not there is information: it may have been moved, which a rebuild does not mind. A
/// memo that cannot be read is moved to quarantine, and its line says why.
fn iso_checks(memo: &IsoMemo, host: &dyn Host, progress: &dyn Progress) -> Vec<Check> {
    let known = match memo.known() {
        Ok(known) => known,
        Err(e) => {
            return vec![Check {
                name: "iso".to_owned(),
                outcome: Err(e.message().to_owned()),
            }];
        }
    };
    known
        .into_iter()
        .filter_map(|known| iso_check(memo, host, known, progress))
        .collect()
}

/// The line for `known`; none for a memo file that another process has already moved away.
fn iso_check(memo: &IsoMemo, host: &dyn Host, known: Known, progress: &dyn Progress) -> Option<Check> {
    match known {
        Known::Iso { path, sha256 } => Some(iso_line(memo, host, &path, sha256, progress)),
        Known::Unreadable { file, why } => {
            let name = format!("iso memo {}", file.display());
            match memo.quarantine_unreadable(&file, progress) {
                Ok(QuarantineOutcome::Moved(target)) => Some(Check {
                    name,
                    outcome: Ok(format!("{why}; moved to quarantine: {}", target.display())),
                }),
                // Another process wrote a good memo there since the listing.
                Ok(QuarantineOutcome::Valid { path, sha256 }) => Some(iso_line(memo, host, &path, sha256, progress)),
                Ok(QuarantineOutcome::Gone) => None,
                Err(e) => Some(Check {
                    name,
                    outcome: Err(format!("{why}; {}", e.message())),
                }),
            }
        }
    }
}

/// The line of the ISO at `path` that the memo hashed as `sha256`.
fn iso_line(memo: &IsoMemo, host: &dyn Host, path: &Path, sha256: Sha256, progress: &dyn Progress) -> Check {
    Check {
        name: format!("iso {}", path.display()),
        outcome: match memo.rehash(host, path, progress) {
            Ok(now) if now == sha256 => Ok(now.to_string()),
            Ok(now) => Err(format!(
                "it changed since it was keyed (sha256 {sha256} then, {now} now); builds that name it need a new key"
            )),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                Ok("not found; a build that names it where it is now uses it from there".to_owned())
            }
            Err(e) => Err(e.message().to_owned()),
        },
    }
}

/// `ssh -V`, run as devvm runs `ssh`.
fn ssh_check(host: &dyn Host) -> Check {
    let mut command = Command::new("ssh");
    command.arg("-V").stdin(Stdio::null());
    host.quiet(&mut command);
    tool_check("ssh", command)
}

/// `git --version`, run as a snapshot runs `git`: in the same scrubbed environment.
fn git_check(host: &dyn Host, progress: &dyn Progress) -> Check {
    let mut command = Git::from_process(host, progress).command(Path::new("."));
    command.arg("--version").stdin(Stdio::null());
    tool_check("git", command)
}

/// Runs `command`. On success: its first non-blank line, stdout else stderr (`ssh -V` writes to stderr). On non-zero
/// exit: an error with the first non-blank line, stderr else stdout.
pub(super) fn tool_check(program: &str, mut command: Command) -> Check {
    Check {
        name: program.to_owned(),
        outcome: tool_outcome(program, &mut command),
    }
}

fn tool_outcome(program: &str, command: &mut Command) -> std::result::Result<String, String> {
    let output = command
        .output()
        .map_err(|e| format!("cannot run `{program}` (is it installed and on PATH?): {e}"))?;
    let first_line = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes)
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(str::to_owned)
    };
    let (stdout, stderr) = (first_line(&output.stdout), first_line(&output.stderr));
    if !output.status.success() {
        let args: Vec<_> = command.get_args().map(|arg| arg.to_string_lossy()).collect();
        let failed = format!("`{program} {}` failed ({})", args.join(" "), output.status);
        return Err(match stderr.or(stdout) {
            Some(said) => format!("{failed}: {said}"),
            None => failed,
        });
    }
    Ok(stdout.or(stderr).unwrap_or_else(|| "found".to_owned()))
}
