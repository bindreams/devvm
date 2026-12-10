//! Turning a `Command` into the string the guest account's shell runs.
//!
//! The string is `bash -lc '<script>'`: a login shell, so tools an earlier step installed (rustup's `~/.cargo/env`,
//! sourced from `~/.profile`) are on `PATH`. The script is `cd`, then `exec --`. The `cd` is `CDPATH= cd -P --`: the
//! profile's `CDPATH` must not redirect a relative directory or make `cd` print the one it chose, and `-P` resolves
//! `..` after a symlink physically, as the kernel does (a plain `cd` folds it textually). The guest account's startup
//! files are the user's: one that redefines `cd` or `exec`, or sets `cdable_vars`, can change what the command does,
//! and devvm does not check.
//! `exec --` ends the builtin's own option parsing, so `-x` and `a=b` are program names.
//!
//! Elevated commands run as `exec sudo -n -- bash -c '<the same script>'`: the `cd` and the program both run inside the
//! root shell, so a directory only root can enter works. The interpreter is `bash`, never `sh`: on Ubuntu `/bin/sh` is
//! dash, which has no `exec --`.

use crate::{Command, Error, ErrorKind, Result, RunAs};

#[cfg(test)]
#[path = "wrap_tests.rs"]
mod wrap_tests;

/// The longest shell line a guest takes, and what refuses a longer one.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LineLimit {
    pub(crate) bytes: usize,
    /// What refuses a longer line, as the subject of "... over N bytes": "the guest's kernel refuses any single argument".
    pub(crate) refuser: &'static str,
}

/// The string sshd hands to the account's shell for `cmd`; a `usage` error when it is longer than `limit`.
pub(crate) fn wrap(cmd: &Command, limit: LineLimit) -> Result<String> {
    let line = format!("bash -lc {}", quote(&script(cmd)?));
    // sshd receives `line` and passes it to the login shell as one argument, and the shell passes the script to
    // `bash -lc` as one more (and `sudo`'s `bash -c` the inner script). `line` contains the script, which contains the
    // inner one, so `line` is the longest of them.
    if line.len() > limit.bytes {
        return Err(Error::new(
            ErrorKind::Usage,
            format!(
                "the command is {} bytes as a shell command line, but {} over {} bytes (quoting makes the line longer \
                 than the command)",
                line.len(),
                limit.refuser,
                limit.bytes
            ),
        ));
    }
    Ok(line)
}

/// What `bash -lc` runs for `cmd`.
pub(super) fn script(cmd: &Command) -> Result<String> {
    let user = user_script(cmd)?;
    Ok(match cmd.run_as {
        RunAs::User => user,
        RunAs::Elevated => format!("exec sudo -n -- bash -c {}", quote(&user)),
    })
}

fn user_script(cmd: &Command) -> Result<String> {
    if cmd.argv.is_empty() {
        return Err(Error::new(ErrorKind::Usage, "a command needs a non-empty argv"));
    }
    let mut steps = Vec::new();
    if let Some(cwd) = &cmd.cwd {
        if cwd.is_empty() {
            return Err(Error::new(ErrorKind::Usage, "the working directory is empty"));
        }
        steps.push(format!(
            "CDPATH= cd -P -- {}",
            quote_checked("the working directory", &cd_operand(cwd))?
        ));
    }
    let mut exec = String::from("exec --");
    for arg in &cmd.argv {
        exec.push(' ');
        exec.push_str(&quote_checked("an argument", arg)?);
    }
    steps.push(exec);
    Ok(steps.join(" && "))
}

/// `cwd` as the operand of `cd -P --`. `cd -P -- -` still means `$OLDPWD`, so a value starting with `-` is written as an
/// explicit relative path.
fn cd_operand(cwd: &str) -> String {
    if cwd.starts_with('-') {
        format!("./{cwd}")
    } else {
        cwd.to_owned()
    }
}

/// `text` as one single-quoted word: `'` becomes `'\''`.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// `quote`, after refusing what no shell string can carry: a NUL byte ends a C string.
fn quote_checked(what: &str, text: &str) -> Result<String> {
    if text.contains('\0') {
        return Err(Error::new(
            ErrorKind::Usage,
            format!("{what} contains a NUL byte, which a shell command line cannot carry"),
        ));
    }
    Ok(quote(text))
}
