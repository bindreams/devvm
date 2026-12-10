use super::{sftp_path, shell_argv, user_path};
use crate::ErrorKind;
use crate::recipe::Shell;

#[skuld::test]
fn shell_argv_cases() {
    let argv = |shell, script| shell_argv("BSD", shell, script).unwrap();
    assert_eq!(argv(None, "echo hi"), ["bash", "-c", "echo hi"]);
    assert_eq!(argv(Some(Shell::Bash), "echo hi"), ["bash", "-c", "echo hi"]);
    assert_eq!(argv(Some(Shell::Sh), "echo hi"), ["sh", "-c", "echo hi"]);
    assert_eq!(
        argv(Some(Shell::Pwsh), "Write-Output hi"),
        ["pwsh", "-NoProfile", "-Command", "Write-Output hi"]
    );
    let error = shell_argv("BSD", Some(Shell::Cmd), "dir").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Recipe);
    assert_eq!(error.message(), "the shell `cmd` does not exist in a BSD guest");
}

#[skuld::test]
fn sftp_path_is_total_and_expands_tilde_forms() {
    for (typed, home_dir, sent) in [
        ("~", "/home/user", "/home/user"),
        ("~/x", "/home/user", "/home/user/x"),
        ("~/x/y", "/home/user/", "/home/user/x/y"),
        ("~", "/", "/"),
        ("~/x", "/", "/x"),
        ("~user/x", "/home/user", "~user/x"),
        ("~root", "/home/user", "~root"),
        ("/etc/hosts", "/home/user", "/etc/hosts"),
        ("rel/x", "/home/user", "rel/x"),
        ("", "/home/user", ""),
        ("~/\u{416}\u{1F600}", "/home/\u{e9}", "/home/\u{e9}/\u{416}\u{1F600}"),
    ] {
        assert_eq!(sftp_path(typed, home_dir), sent, "{typed:?} with home {home_dir:?}");
    }
}

#[skuld::test]
fn user_path_undoes_sftp_path_and_names_what_a_tilde_stood_for() {
    for typed in [
        "/",
        "/a",
        "/a/b.txt",
        "rel/x",
        "",
        "~user/x",
        "/home/user",
        "/home/user/x",
    ] {
        let sent = sftp_path(typed, "/home/user");
        assert_eq!(user_path(&sent), typed, "{typed:?} was sent as {sent:?}");
    }
    // The tilde is gone from what was sent, so the path it stood for is the closest the user's own words can be.
    for typed in ["~", "~/x"] {
        let sent = sftp_path(typed, "/home/user");
        assert_eq!(user_path(&sent), sent);
    }
}
