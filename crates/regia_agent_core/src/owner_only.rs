// SPDX-License-Identifier: MPL-2.0
//! Files only their owner can read: the agent folder, its token and its logs.

use std::fs;
use std::io::Write;
use std::path::Path;

/// Whether `dir`, or the project state folder that holds it, is a symbolic link (a Windows junction
/// counts). A project is often a cloned repository, and git stores links: `.regia/agent -> ~/.config/x`
/// would put the token and the audit log in the link's target, with the renames below replacing
/// files there. A link above the state folder is the user's own layout and is not looked at.
fn linked_agent_dir(dir: &Path) -> bool {
    let is_link = |path: &Path| {
        path.symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink())
    };
    is_link(dir)
        || dir.parent().is_some_and(|parent| {
            parent.file_name().is_some_and(|name| {
                name == regia_core::brand::PROJECT_STATE_DIR
                    || name == regia_core::brand::LEGACY_PROJECT_STATE_DIR
            }) && is_link(parent)
        })
}

#[doc(hidden)]
pub fn refuse_linked_agent_dir(dir: &Path) -> std::io::Result<()> {
    if linked_agent_dir(dir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{}: the agent folder must not be a symbolic link", dir.display()),
        ));
    }
    Ok(())
}

/// Creates the agent directory (owner-only on Unix, its parents keep the umask), refusing one that
/// is, or lies in a state folder that is, a symbolic link. Nothing is created through a refused
/// link. Every writer of the folder calls this first, so the mode holds whichever one runs first.
///
/// # Errors
/// [`std::io::ErrorKind::InvalidInput`] for a link, or the IO error of creating the folders.
pub fn prepare_dir(dir: &Path) -> std::io::Result<()> {
    refuse_linked_agent_dir(dir)?;
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    match builder.create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Creates `path` exclusively (it must not exist) for writing, readable by its owner only: mode
/// 0600 on Unix; on Windows a DACL naming only this account, `SYSTEM` and `Administrators`, set at
/// creation so the file never carries its folder's inherited entries (`BUILTIN\Users`,
/// `Authenticated Users`; ADR-5489). Other targets create a plain file.
pub(crate) fn create_owner_only(path: &Path) -> std::io::Result<fs::File> {
    #[cfg(windows)]
    {
        regia_net::private_file::create_private(path)
    }
    #[cfg(not(windows))]
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    }
}

/// Writes `dir/name` through `dir/name.<pid>.tmp` (created exclusively and owner-only: mode 0600
/// on Unix, an owner-only DACL on Windows) and a rename, which replaces whatever `name` was (a
/// symlink included) instead of following it. The rename keeps the temp file's DACL on Windows.
///
/// Public for other owner-only secrets of `.regia/agent/` (the `regia mcp --http` token, ADR-2346).
///
/// # Errors
/// IO errors creating, writing or renaming the file.
pub fn write_owner_only(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    write_owner_only_os(dir, std::ffi::OsStr::new(name), bytes)
}

/// [`write_owner_only`] for a file name that is not guaranteed to be UTF-8 (a recording
/// path taken from the command line, for example). The temporary sibling is built as an
/// [`std::ffi::OsString`], so non-UTF-8 names round-trip unchanged.
///
/// # Errors
/// IO errors creating, writing or renaming the file.
pub fn write_owner_only_os(dir: &Path, name: &std::ffi::OsStr, bytes: &[u8]) -> std::io::Result<()> {
    refuse_linked_agent_dir(dir)?;
    write_replacing(dir, name, bytes)
}

/// The temp-file-and-rename write of [`write_owner_only_os`] without its agent-folder link check,
/// for files a user places anywhere (a DCC feed recording, ADR-5597): a user's folder may well be,
/// or sit under, a symbolic link. A link planted at the temporary name is still replaced, never
/// followed.
///
/// # Errors
/// IO errors creating, writing or renaming the file.
#[doc(hidden)]
pub fn write_replacing(dir: &Path, name: &std::ffi::OsStr, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp_name = name.to_os_string();
    tmp_name.push(format!(".{}.tmp", std::process::id()));
    let tmp = dir.join(tmp_name);
    // A leftover from a crashed run (or a planted link) is removed, not opened: `remove_file`
    // unlinks a symlink itself.
    match fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut file = create_owner_only(&tmp)?;
    let written = (|| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Through the descriptor: the umask may have cleared bits of the creation mode.
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    let renamed = written.and_then(|()| fs::rename(&tmp, dir.join(name)));
    if renamed.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    renamed
}
