//! Private directories and append-only files: the creation rules the log
//! file and the telemetry files share.
//!
//! On Unix the directory is `0o700` and the file `0o600`, because the lines
//! these files gather can carry a session's own words, and the default
//! creation mask would leave them world-readable beside the sessions they
//! describe. A file that already exists with broader bits is tightened by
//! the open, so an earlier, looser creation does not outlive the run that
//! notices it.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::path::Path;

/// The mode of a private directory: owner-only.
///
/// Applied to every directory the helpers create, and tightened on the leaf
/// when it already exists.
const DIR_MODE: u32 = 0o700;

/// The mode of a private file: owner-only, read and write.
///
/// Applied on open and tightened on an existing file, so a looser earlier
/// creation does not outlive the run that notices it.
const FILE_MODE: u32 = 0o600;

/// Create `path` and its parents, every created directory private to the
/// owner; a `path` that already exists is tightened.
///
/// Every component the call creates gets the mode, not only the last,
/// since a telemetry tree with a world-readable parent is a world-readable
/// tree; components that already exist are left as they are, except the
/// leaf, which is tightened — unless the leaf is a symbolic link, whose
/// target is another directory the operator did not ask to change: a
/// shared directory a configured root points at keeps its mode, and
/// whoever it is shared with keeps their access. On a platform without the
/// Unix modes the call is an ordinary recursive create.
///
/// # Errors
///
/// The OS error behind a directory that cannot be made or a mode that
/// cannot be set.
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(DIR_MODE);
    }
    builder.recursive(true).create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let leaf: std::path::PathBuf = path.components().collect();
        if !std::fs::symlink_metadata(&leaf)?.file_type().is_symlink() {
            std::fs::set_permissions(&leaf, std::fs::Permissions::from_mode(DIR_MODE))?;
        }
    }
    Ok(())
}

/// Create `path` new and private to the owner, for writing.
///
/// The creation refuses a file that already exists rather than replacing
/// it, which is what makes a name claimable: two writers that each create
/// the same new path see one succeed and one `AlreadyExists`. The file is
/// written from its start and given the owner-only mode at creation.
///
/// # Errors
///
/// The OS error behind a file that cannot be created — `AlreadyExists`
/// when the name is taken — or a mode that cannot be set.
pub fn create_new_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(FILE_MODE);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(FILE_MODE))?;
    }
    Ok(file)
}

/// Open `path` for appending, creating it private to the owner and
/// tightening an existing file's mode.
///
/// The file is created if absent, opened to read and append, and given
/// the owner-only mode both at creation and after the open — the second
/// call is what tightens a file an earlier, looser creation left behind.
/// Appending is the only write the log file ever does through it, so nothing
/// here can truncate what a previous run wrote. The read access is for the
/// lock and the reader: Windows refuses to lock a handle opened for append
/// alone, and a reader reads through the handle it locks.
///
/// # Errors
///
/// The OS error behind a file that cannot be opened or a mode that cannot
/// be set. It reaches the caller on purpose: an unwritable file must cost
/// the run that file and nothing else.
pub fn open_append_private(path: &Path) -> io::Result<File> {
    open_private_with(path, |options| {
        options.create(true).read(true).append(true);
    })
}

/// Open `path` to read and write at its cursor, creating it private to the owner and tightening an existing file's mode.
///
/// The open for a live file whose length its holder must be able to change:
/// a rotation empties it in place, and a failed adoption's rollback sets its
/// length back. It is taken where the append mode cannot do either —
/// Windows' withholds from every append open the right `set_len` needs —
/// and the writer through it sends the cursor to the end before each write,
/// since a write lands where the cursor stands.
///
/// # Errors
///
/// As [`open_append_private`].
pub fn open_writable_private(path: &Path) -> io::Result<File> {
    open_private_with(path, |options| {
        options.create(true).read(true).write(true);
    })
}

/// Either open over the access `shape` gives, private to the owner at creation and after.
///
/// # Errors
///
/// The OS error behind a file that cannot be opened or a mode that cannot
/// be set.
fn open_private_with(path: &Path, shape: impl FnOnce(&mut OpenOptions)) -> io::Result<File> {
    let mut options = OpenOptions::new();
    shape(&mut options);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(FILE_MODE);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(FILE_MODE))?;
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_file_is_created_and_appended_to() {
        // The portable half of the contract: the open creates the file when
        // it is missing, appends to what is there, and reads through the
        // same handle. The modes are Unix's to assert, in the test below.
        use std::io::{Read as _, Seek as _, Write as _};
        let dir = tempfile::tempdir().expect("a tempdir");
        let nested = dir.path().join("telemetry").join("pending").join("inst");
        create_private_dir_all(&nested).expect("the directory is made");
        let loose = nested.join("loose.jsonl");
        std::fs::write(&loose, b"earlier\n").expect("a pre-existing file");
        let mut file = open_append_private(&loose).expect("reopened");
        file.write_all(b"later\n").expect("appended");
        assert_eq!(
            std::fs::read_to_string(&loose).expect("read back"),
            "earlier\nlater\n",
            "append-only keeps what was there"
        );
        file.rewind().expect("seeked to the start");
        let mut through = String::new();
        file.read_to_string(&mut through)
            .expect("read through the handle");
        assert_eq!(
            through, "earlier\nlater\n",
            "the handle reads as well as appends: Windows locks no append-only handle"
        );
        let fresh = nested.join("fresh.jsonl");
        open_append_private(&fresh).expect("created");
        assert!(fresh.is_file(), "the open creates the file");
    }

    // Gated as a whole: every assertion is about modes, which are Unix's.
    #[cfg(unix)]
    #[test]
    fn telemetry_files_are_private_to_the_owner() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("a tempdir");
        let nested = dir.path().join("telemetry").join("pending").join("inst");
        create_private_dir_all(&nested).expect("the directory is made");
        let mode = |path: &Path| {
            std::fs::metadata(path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(&nested), 0o700, "every created directory is private");
        assert_eq!(mode(&dir.path().join("telemetry")), 0o700, "the root too");
        let loose = dir.path().join("loose.jsonl");
        std::fs::write(&loose, b"earlier\n").expect("a pre-existing file");
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).expect("loosened");
        assert_eq!(
            mode(&loose),
            0o644,
            "a looser file is left alone until opened"
        );
        let mut file = open_append_private(&loose).expect("reopened");
        file.write_all(b"later\n").expect("appended");
        assert_eq!(mode(&loose), 0o600, "tightened by the open");
        let fresh = dir.path().join("fresh.jsonl");
        open_append_private(&fresh).expect("created");
        assert_eq!(mode(&fresh), 0o600, "created private");
        assert_eq!(
            std::fs::read_to_string(&loose).expect("read back"),
            "earlier\nlater\n",
            "append-only keeps what was there"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_pre_existing_loose_directory_is_tightened() {
        // The contract says a path that already exists is tightened: a
        // directory left world-readable by an earlier, looser creation is
        // made owner-only by the call, as a loose file is by the open.
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("a tempdir");
        let loose = dir.path().join("telemetry");
        std::fs::create_dir(&loose).expect("a plain directory");
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755))
            .expect("widened for the setup");
        create_private_dir_all(&loose).expect("tightened");
        assert_eq!(
            std::fs::metadata(&loose)
                .expect("the directory is there")
                .permissions()
                .mode()
                & 0o777,
            0o700,
            "an existing directory is tightened, not left as it was"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_root_keeps_its_targets_mode() {
        // A configured root that is a symbolic link to a directory shared
        // with others: the link is followed for the tree beneath it, and
        // the target's mode is left as it is — tightening it would take
        // the shared directory from its other readers.
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("a tempdir");
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).expect("the shared directory");
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755))
            .expect("shared with the group");
        let link = dir.path().join("telemetry");
        std::os::unix::fs::symlink(&shared, &link).expect("the configured root links to it");
        create_private_dir_all(&link).expect("made, through the link");
        assert_eq!(
            std::fs::metadata(&shared)
                .expect("the target")
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "the target keeps its mode: the call tightened the link's leaf, not its destination"
        );
        // The same link spelled with a trailing slash: a configuration may
        // write its root so, and the leaf read must still be the link.
        let slashed = std::path::PathBuf::from(format!("{}/", link.display()));
        create_private_dir_all(&slashed).expect("made, through the slashed link");
        assert_eq!(
            std::fs::metadata(&shared)
                .expect("the target")
                .permissions()
                .mode()
                & 0o777,
            0o755,
            "the trailing slash resolves the link for a plain read, not for the leaf check"
        );
    }
}
