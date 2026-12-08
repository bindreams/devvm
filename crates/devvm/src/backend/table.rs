use std::sync::Arc;

use crate::backend::{Backend, Check, Detail};
use crate::{Error, ErrorKind, GuestKind, Result};

#[cfg(test)]
#[path = "table_tests.rs"]
pub(crate) mod table_tests;

/// The VM backends of this host, by the guest kind each runs. Built once per engine.
#[derive(Clone)]
pub(crate) struct Backends {
    by_guest: Vec<(GuestKind, Arc<dyn Backend>)>,
}

impl Backends {
    /// One backend may run several kinds; a kind named twice is `Internal`, naming the kind.
    pub(crate) fn new(by_guest: Vec<(GuestKind, Arc<dyn Backend>)>) -> Result<Backends> {
        let twice = by_guest
            .iter()
            .enumerate()
            .find(|(i, (kind, _))| by_guest[..*i].iter().any(|(seen, _)| seen == kind));
        if let Some((_, (kind, _))) = twice {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("the backend table names {} guests twice", kind.as_str()),
            ));
        }
        Ok(Backends { by_guest })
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

    /// Each distinct backend once, in the order given.
    pub(crate) fn all(&self) -> impl Iterator<Item = &Arc<dyn Backend>> {
        self.by_guest
            .iter()
            .enumerate()
            .filter(|(i, (_, backend))| !self.by_guest[..*i].iter().any(|(_, seen)| Arc::ptr_eq(seen, backend)))
            .map(|(_, (_, backend))| backend)
    }

    /// The `detail` lines of each backend in order, or the one line that says there is none.
    pub(crate) fn checks(&self, detail: Detail) -> Vec<Check> {
        let mut backends = self.all().peekable();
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
