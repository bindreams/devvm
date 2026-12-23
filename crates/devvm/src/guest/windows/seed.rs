//! The per-instance seed of a Windows guest: the files the boot task reads from the seed archive's raw disk and applies.

use secrecy::ExposeSecret;
use serde::Serialize;

use super::wrap::literal;
use crate::guest::{SeedSpec, terminated};
use crate::media::SeedFile;
use crate::{Error, ErrorKind, Result};

#[cfg(test)]
#[path = "seed_tests.rs"]
pub(super) mod seed_tests;

/// The seed's file with the instance's identity.
pub(super) const META: &str = "meta.json";
/// The seed's other files, each with its name in sshd's directory. sshd reads an administrator's keys from
/// `administrators_authorized_keys`.
const SSHD_FILES: [(&str, &str); 3] = [
    ("ssh_host_ed25519_key", "ssh_host_ed25519_key"),
    ("ssh_host_ed25519_key.pub", "ssh_host_ed25519_key.pub"),
    ("authorized_keys", "administrators_authorized_keys"),
];

/// The names of the seed's files, in the order [`seed_files`] writes them.
pub(crate) fn names() -> impl Iterator<Item = &'static str> {
    std::iter::once(META).chain(SSHD_FILES.map(|(name, _)| name))
}

/// The entries of the boot task's table from each of [`SSHD_FILES`] to its name in sshd's directory.
pub(super) fn sshd_table() -> String {
    SSHD_FILES
        .map(|(name, target)| format!("{} = {}", literal(name), literal(target)))
        .join("; ")
}

#[derive(Serialize)]
struct MetaData<'a> {
    #[serde(rename = "instance-id")]
    instance_id: String,
    /// The computer name the boot task renames to.
    #[serde(rename = "local-hostname")]
    local_hostname: &'a str,
}

/// `meta.json`, the host key pair and `authorized_keys` for `spec`. A pure function of `spec`: the boot task writes
/// the keys at every boot, so a stopped instance presents the same host key when it starts again.
pub(super) fn seed_files(spec: &SeedSpec) -> Result<Vec<SeedFile>> {
    spec.keys.require_present()?;
    let meta = serde_json::to_string_pretty(&MetaData {
        instance_id: format!("devvm-{}", spec.instance_id),
        local_hostname: &spec.hostname,
    })
    .map_err(|e| Error::new(ErrorKind::Internal, format!("cannot write the seed's meta.json: {e}")))?;
    // In the order of `SSHD_FILES`.
    let [host_private, host_public, client_public] = [
        spec.keys.host_private.expose_secret(),
        &spec.keys.host_public,
        &spec.keys.client_public,
    ];
    let texts = [meta.as_str(), host_private, host_public, client_public];
    Ok(names()
        .zip(texts)
        .map(|(name, text)| SeedFile {
            name: name.to_owned(),
            bytes: terminated(text).into_bytes(),
        })
        .collect())
}
