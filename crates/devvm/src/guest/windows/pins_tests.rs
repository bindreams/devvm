use super::{VIRTIO_WIN, all, tools};
use crate::Arch;

const ARCHES: [Arch; 2] = [Arch::Amd64, Arch::Arm64];

#[skuld::test]
fn every_pin_is_https_with_a_64_hex_sha256_and_names_what_it_is() {
    for arch in ARCHES {
        let pins = all(arch);
        for pin in pins {
            assert!(pin.url.starts_with("https://"), "{}: {}", pin.what, pin.url);
            assert_eq!(pin.sha256.len(), 64, "{}", pin.what);
            assert!(
                pin.sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "{}: lower-case hex only: {}",
                pin.what,
                pin.sha256
            );
            assert!(!pin.what.trim().is_empty(), "a pin names what it is");
            assert!(!pin.url.contains(char::is_whitespace), "{}", pin.what);
        }
        let mut whats: Vec<&str> = pins.iter().map(|pin| pin.what).collect();
        whats.sort_unstable();
        whats.dedup();
        assert_eq!(whats.len(), pins.len(), "{arch:?}: two pins share a name");
    }
}

#[skuld::test]
fn a_pin_is_an_artifact_the_fetcher_takes() {
    for pin in ARCHES.into_iter().flat_map(all) {
        let artifact = pin.artifact();
        assert_eq!(artifact.url, pin.url);
        assert_eq!(artifact.hash.to_string(), pin.sha256);
    }
}

#[skuld::test]
fn the_pins_are_the_measured_releases() {
    assert!(VIRTIO_WIN.url.ends_with("/virtio-win-0.1.302.iso"));
    let tools = tools(Arch::Amd64);
    assert!(tools.openssh.url.contains("/10.4.0.0p1-Preview/OpenSSH-Win64.zip"));
    assert!(tools.powershell.url.ends_with("/v7.7.0/PowerShell-7.7.0-win-x64.zip"));
    assert!(
        tools
            .ssh_broker
            .url
            .ends_with("/v0.2.0/ssh-broker-x86_64-pc-windows-msvc.exe")
    );
}

#[skuld::test]
fn pins_for_arm64_name_the_arm64_assets() {
    let tools = tools(Arch::Arm64);
    assert_eq!(
        tools.openssh.url,
        "https://github.com/PowerShell/Win32-OpenSSH/releases/download/10.4.0.0p1-Preview/OpenSSH-ARM64.zip"
    );
    assert_eq!(
        tools.powershell.url,
        "https://github.com/PowerShell/PowerShell/releases/download/v7.7.0/PowerShell-7.7.0-win-arm64.zip"
    );
    // The first release with an arm64 build.
    assert_eq!(
        tools.ssh_broker.url,
        "https://github.com/bindreams/ssh-broker/releases/download/v0.2.1/ssh-broker-aarch64-pc-windows-msvc.exe"
    );
    // One virtio-win ISO carries the drivers of both.
    assert_eq!(all(Arch::Arm64)[0].url, VIRTIO_WIN.url);
}
