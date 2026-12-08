//! The VM backends of a host, by the guest kind each runs.

use std::sync::Arc;

use crate::backend::Backend;
use crate::{Error, ErrorKind, GuestKind, Result};

#[cfg(test)]
#[path = "table_tests.rs"]
pub(crate) mod table_tests;

/// The VM backends of this host, by the guest kind each runs. Built once per engine.
pub(crate) struct Backends {
    by_guest: Vec<(GuestKind, Arc<dyn Backend>)>,
}

impl Backends {
    /// `by_guest` names each guest kind at most once; one backend may run several kinds.
    pub(crate) fn new(by_guest: Vec<(GuestKind, Arc<dyn Backend>)>) -> Backends {
        debug_assert!(
            by_guest
                .iter()
                .enumerate()
                .all(|(i, (kind, _))| by_guest[..i].iter().all(|(seen, _)| seen != kind)),
            "a guest kind is named twice"
        );
        Backends { by_guest }
    }

    /// The backend that runs `kind` guests here; `NotSupported` naming the kind and the host OS otherwise.
    pub(crate) fn for_guest(&self, kind: GuestKind) -> Result<&Arc<dyn Backend>> {
        self.by_guest
            .iter()
            .find(|(registered, _)| *registered == kind)
            .map(|(_, backend)| backend)
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::NotSupported,
                    format!(
                        "{} guests cannot run on {} hosts in this build of devvm",
                        kind.as_str(),
                        std::env::consts::OS
                    ),
                )
            })
    }

    /// Each distinct backend once, in the order given: for the sweep, `doctor` and `availability`.
    pub(crate) fn all(&self) -> impl Iterator<Item = &Arc<dyn Backend>> {
        self.by_guest
            .iter()
            .enumerate()
            .filter(|(i, (_, backend))| !self.by_guest[..*i].iter().any(|(_, seen)| Arc::ptr_eq(seen, backend)))
            .map(|(_, (_, backend))| backend)
    }
}
