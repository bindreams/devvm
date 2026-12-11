//! The downloads of a Windows base, each pinned by content: the base is a pure function of its pins and templates.
//!
//! The virtio-win ISO is fetched by the host. The first-logon script in the guest downloads the rest, and checks each
//! sha256 before it extracts or runs anything.

use crate::store::fetch::Artifact;
use crate::{Arch, Sha256};

#[cfg(test)]
#[path = "pins_tests.rs"]
mod pins_tests;

/// One pinned download.
pub(super) struct Pin {
    /// What it is, in words an error message can use.
    pub what: &'static str,
    pub url: &'static str,
    /// 64 lower-case hex digits.
    pub sha256: &'static str,
}

impl Pin {
    /// The pin as the host's verified downloader takes it.
    pub(super) fn artifact(&self) -> Artifact {
        Artifact {
            url: self.url.to_owned(),
            hash: self
                .sha256
                .parse::<Sha256>()
                .expect("every pin is 64 hex digits (checked by a test)")
                .into(),
        }
    }
}

/// The storage and network drivers the installer and the installed system load.
pub(super) const VIRTIO_WIN: Pin = Pin {
    what: "virtio-win 0.1.302",
    url: "https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/archive-virtio/virtio-win-0.1.302-1/virtio-win-0.1.302.iso",
    sha256: "303f7ae40dad495d6ae474fdc571df58958a4dbc5c37a522d80f9a203867949d",
};

/// The tools the first-logon script installs, built for one architecture.
pub(super) struct Tools {
    pub openssh: Pin,
    pub powershell: Pin,
    pub ssh_broker: Pin,
}

/// The tools of a guest of `arch`.
pub(super) fn tools(arch: Arch) -> &'static Tools {
    match arch {
        Arch::Amd64 => &AMD64,
        Arch::Arm64 => &ARM64,
    }
}

/// Every pin of a guest of `arch`, in the order the definition hash reads them.
pub(super) fn all(arch: Arch) -> [&'static Pin; 4] {
    let tools = tools(arch);
    [&VIRTIO_WIN, &tools.openssh, &tools.powershell, &tools.ssh_broker]
}

const AMD64: Tools = Tools {
    // No build of ours; the sshd pin is a Preview release because no other is current.
    openssh: Pin {
        what: "Win32-OpenSSH 10.4.0.0p1-Preview",
        url: "https://github.com/PowerShell/Win32-OpenSSH/releases/download/10.4.0.0p1-Preview/OpenSSH-Win64.zip",
        sha256: "b67ff8becd203502190ec42ac7787c24c2cd3325ed7700485fe7a1c83d2a7957",
    },
    powershell: Pin {
        what: "PowerShell 7.7.0",
        url: "https://github.com/PowerShell/PowerShell/releases/download/v7.7.0/PowerShell-7.7.0-win-x64.zip",
        sha256: "7c74e03b20a75b59715847439d046a6214b1863ee79b187872980f139bb4a05f",
    },
    ssh_broker: Pin {
        what: "ssh-broker 0.2.0",
        url: "https://github.com/bindreams/ssh-broker/releases/download/v0.2.0/ssh-broker-x86_64-pc-windows-msvc.exe",
        sha256: "985bc5dcb48ca3dc0009f2cb5f190eb6da140b0ee8b8b9b9fd757118bb452dfa",
    },
};

const ARM64: Tools = Tools {
    openssh: Pin {
        what: "Win32-OpenSSH 10.4.0.0p1-Preview",
        url: "https://github.com/PowerShell/Win32-OpenSSH/releases/download/10.4.0.0p1-Preview/OpenSSH-ARM64.zip",
        sha256: "d2b1928225479fec9e0c938f527fdb5ed676446cca1bbcc5af84aca1f272842e",
    },
    powershell: Pin {
        what: "PowerShell 7.7.0",
        url: "https://github.com/PowerShell/PowerShell/releases/download/v7.7.0/PowerShell-7.7.0-win-arm64.zip",
        sha256: "5dc7440cd98f0ba786a44d7db9205df5058474fd4db143caf7171e8375f34f75",
    },
    // The first release with an arm64 build. Its `install` is v0.2.0's.
    ssh_broker: Pin {
        what: "ssh-broker 0.2.1",
        url: "https://github.com/bindreams/ssh-broker/releases/download/v0.2.1/ssh-broker-aarch64-pc-windows-msvc.exe",
        sha256: "4493a44f3753cbe15efced7efa918f140e56049f2e163f05d1549ce99e3bf9df",
    },
};
