use std::path::Path;

/// Nothing to do: Windows cannot open a directory as a file to flush it, and the helper does not run there.
pub(super) fn sync_dir(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}
