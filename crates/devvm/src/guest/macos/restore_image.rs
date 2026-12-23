//! What a restore image installs, read from the image before anything boots it.

use std::io::Read;
use std::path::Path;

use quick_xml::Reader;
use quick_xml::errors::IllFormedError;
use quick_xml::events::Event;

use crate::host::major_minor;
use crate::{Error, ErrorKind, Result};

#[cfg(test)]
#[path = "restore_image_tests.rs"]
pub(crate) mod restore_image_tests;

/// The file of a restore image that names the release it installs.
const SYSTEM_VERSION: &str = "SystemVersion.plist";

/// How a freshly installed guest gets its first account and Remote Login.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FirstBoot {
    /// Virtualization.framework's guest provisioning, which only macOS 27 and later guests take.
    Provisioned,
    /// The account written onto the installed disk from a macOS 27 guest it is plugged into.
    EditedOffline,
}

/// How a guest of macOS `version` (major, minor) gets past setup.
pub(super) fn first_boot(version: (u32, u32)) -> FirstBoot {
    if version.0 >= 27 {
        FirstBoot::Provisioned
    } else {
        FirstBoot::EditedOffline
    }
}

/// The macOS version (major, minor) the restore image `ipsw` installs: the `ProductVersion` of its
/// [`SYSTEM_VERSION`]. An image whose version cannot be read is a `recipe` error naming it and what is missing.
pub(super) fn restore_image_version(ipsw: &Path) -> Result<(u32, u32)> {
    let unreadable = |what: String| {
        Error::new(
            ErrorKind::Recipe,
            format!(
                "cannot tell which macOS the restore image {} installs: {what}",
                ipsw.display()
            ),
        )
    };
    let file = std::fs::File::open(ipsw)
        .map_err(|e| Error::io(ErrorKind::Io, format!("cannot open {}", ipsw.display()), e))?;
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file))
        .map_err(|e| unreadable(format!("it is not a zip archive ({e})")))?;
    let mut text = String::new();
    archive
        .by_name(SYSTEM_VERSION)
        .map_err(|e| unreadable(format!("it has no readable {SYSTEM_VERSION} ({e})")))?
        .read_to_string(&mut text)
        .map_err(|e| unreadable(format!("its {SYSTEM_VERSION} cannot be read ({e})")))?;
    let version = product_version(&text)
        .map_err(|e| unreadable(format!("its {SYSTEM_VERSION} cannot be parsed ({e})")))?
        .ok_or_else(|| unreadable(format!("its {SYSTEM_VERSION} names no ProductVersion")))?;
    major_minor(&version).ok_or_else(|| unreadable(format!("its ProductVersion {version:?} is no version")))
}

/// The string the top-level dictionary of the property list `plist` holds under `ProductVersion`; `None` when it holds
/// none or holds another type there. Text that is not XML up to that value, or that ends inside an element, is an error.
fn product_version(plist: &str) -> quick_xml::Result<Option<String>> {
    let mut reader = Reader::from_str(plist);
    // The elements open around the next event: `plist`, then its `dict`, whose children have both open.
    let mut open: Vec<String> = Vec::new();
    let mut wanted = false;
    loop {
        match reader.read_event()? {
            Event::Start(start) if open.len() == 2 => {
                let name = start.name();
                let text = reader.read_text(name)?;
                let text = quick_xml::escape::unescape(&text.xml10_content())?.into_owned();
                if wanted {
                    return Ok((name.as_ref() == "string").then_some(text));
                }
                wanted = name.as_ref() == "key" && text == "ProductVersion";
            }
            Event::Empty(empty) if open.len() == 2 && wanted => {
                return Ok((empty.name().as_ref() == "string").then(String::new));
            }
            Event::Start(start) => open.push(start.name().as_ref().to_owned()),
            Event::End(_) => {
                open.pop();
            }
            Event::Eof => {
                return match open.pop() {
                    Some(element) => Err(IllFormedError::MissingEndTag(element).into()),
                    None => Ok(None),
                };
            }
            _ => {}
        }
    }
}
