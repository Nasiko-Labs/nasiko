//! What a published source artifact contains: one packing rule for every
//! publisher, so the CLI's pre-publish check and the registry see exactly the
//! same files.
//!
//! Left out are build output, caches, version-control state and — the reason
//! this exists — anything specific to the author's own copy of the project:
//! environment files with real values and `.nasiko/` deploy state. A
//! published project is copied into other people's projects; neither belongs
//! in theirs.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

use crate::secret_scan::is_env_file;

/// Directories never packed, at any depth.
const EXCLUDED_DIRS: &[&str] = &[
    ".git",
    ".nasiko",
    "target",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
];

/// Whether `relative_path` (slash-separated, from the project root) stays out
/// of the package.
pub fn is_excluded(relative_path: &str, is_dir: bool) -> bool {
    let name = relative_path.rsplit('/').next().unwrap_or(relative_path);
    if is_dir {
        return EXCLUDED_DIRS.contains(&name);
    }
    is_env_file(name)
        || name == ".DS_Store"
        // macOS resource forks, which `tar` on a Mac otherwise adds per file.
        || name.starts_with("._")
        || name.ends_with(".pyc")
}

/// Packs `dir` as a gzip-compressed tar, applying [`is_excluded`]. Entries
/// are added in name order, and symlinks are stored as links, not followed.
///
/// Reproducible: the same files always pack to the same bytes. Timestamps and
/// ownership are left out (`HeaderMode::Deterministic`) because they say
/// nothing about the project and change on every copy of it — a checkout, an
/// unpacked upload, another machine. With them in, publishing identical files
/// twice produced two digests, and the registry's version lock refused the
/// second as "different files".
pub fn package_dir(dir: &Path) -> Result<Vec<u8>> {
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut builder = tar::Builder::new(encoder);
    builder.follow_symlinks(false);
    builder.mode(tar::HeaderMode::Deterministic);
    append_dir_contents(&mut builder, dir, "")?;
    let encoder = builder
        .into_inner()
        .context("failed to finish the archive")?;
    encoder.finish().context("failed to compress the archive")
}

/// The files [`package_dir`] would pack, as slash-separated relative paths —
/// for telling someone what a publish will contain before it happens.
pub fn packaged_files(dir: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    collect_packaged(dir, "", &mut files)?;
    Ok(files)
}

/// Most an upload may unpack to — the size the registry can still scan for
/// secrets, so nothing is accepted that could not be checked.
pub const MAX_UNPACKED_BYTES: u64 = crate::secret_scan::MAX_SCANNED_ARCHIVE_BYTES;

/// Most entries an upload may hold.
pub const MAX_UNPACKED_ENTRIES: usize = 10_000;

/// Unpacks a `.tar.gz` that came from someone else — an upload to publish, or
/// a template to scaffold from — into `dest`.
///
/// The archive comes from someone else's machine, so it is read as hostile:
/// an entry is written only at a plain relative path inside `dest` — never
/// absolute, never through `..` — and a link is refused rather than
/// recreated, since a link is how an archive reaches outside the directory
/// it is unpacked into. Nor is anything written through a link already in
/// `dest`: a folder someone unpacks into may hold a `README.md` that points
/// at a file of theirs elsewhere. Size and entry count are capped as they are
/// read, not trusted from headers. Devices and other special files are
/// skipped. A file keeps whether it is executable and nothing else of its
/// archived mode (see [`restore_mode`]).
pub fn unpack_tar_gz(data: &[u8], dest: &Path) -> Result<()> {
    use std::io::Read;
    use tar::EntryType;

    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(data));
    let mut entries = 0usize;
    let mut unpacked = 0u64;
    for entry in archive
        .entries()
        .context("the upload is not a .tar.gz archive")?
    {
        let mut entry = entry.context("the archive is damaged or not gzip-compressed")?;
        entries += 1;
        if entries > MAX_UNPACKED_ENTRIES {
            anyhow::bail!("the archive has more than {MAX_UNPACKED_ENTRIES} entries");
        }
        let path = entry.path().context("an entry has an unreadable path")?;
        let display = path.display().to_string();
        let Some(relative) = contained(&path) else {
            anyhow::bail!("{display}: entries must be relative paths inside the archive");
        };
        if relative.as_os_str().is_empty() {
            continue; // `./` itself.
        }
        refuse_existing_links(dest, &relative, &display)?;
        let target = dest.join(&relative);
        match entry.header().entry_type() {
            EntryType::Directory => {
                fs::create_dir_all(&target).with_context(|| format!("cannot create {display}"))?;
            }
            EntryType::Regular | EntryType::Continuous => {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("cannot create {display}"))?;
                }
                let remaining = MAX_UNPACKED_BYTES - unpacked;
                let mut file =
                    fs::File::create(&target).with_context(|| format!("cannot write {display}"))?;
                let written = std::io::copy(&mut (&mut entry).take(remaining + 1), &mut file)
                    .with_context(|| format!("cannot unpack {display}"))?;
                restore_mode(&file, entry.header().mode().unwrap_or(0o644))
                    .with_context(|| format!("cannot set the mode of {display}"))?;
                unpacked += written;
                if unpacked > MAX_UNPACKED_BYTES {
                    anyhow::bail!(
                        "the archive unpacks to more than {} MiB",
                        MAX_UNPACKED_BYTES / (1024 * 1024)
                    );
                }
            }
            EntryType::Symlink | EntryType::Link => anyhow::bail!(
                "{display} is a link; links are not accepted in an upload — replace it with \
                 the file it points to"
            ),
            _ => continue,
        }
    }
    Ok(())
}

/// Refuses `relative` when a part of it already exists in `dest` as a link,
/// so a write lands where the archive says and not wherever that link
/// points. Only what is below `dest` is checked: `dest` itself may well sit
/// behind a link (`/tmp` on macOS), and that one the caller chose.
fn refuse_existing_links(dest: &Path, relative: &Path, display: &str) -> Result<()> {
    let mut at = dest.to_path_buf();
    for part in relative.components() {
        at.push(part);
        match fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => anyhow::bail!(
                "{display}: {} is already a link in the destination; refusing to write through it",
                at.strip_prefix(dest).unwrap_or(&at).display()
            ),
            Ok(_) => {}
            // Not there yet, so nothing below it is either.
            Err(_) => break,
        }
    }
    Ok(())
}

/// Gives an unpacked file `0755` when the archive marked it executable and
/// `0644` otherwise. Losing the execute bit breaks a `RUN ./setup.sh`; the
/// rest of an archived mode (setuid, sticky, group or world write) is not
/// something a stranger's archive gets to set.
#[cfg(unix)]
fn restore_mode(file: &fs::File, archived: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if archived & 0o111 != 0 { 0o755 } else { 0o644 };
    file.set_permissions(fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn restore_mode(_file: &fs::File, _archived: u32) -> std::io::Result<()> {
    Ok(())
}

/// Checks a `.tar.gz` against [`unpack_tar_gz`]'s rules without writing
/// anything: every entry a plain relative path inside the archive, no links,
/// and the same size and entry caps.
///
/// For deciding about an archive before any of it lands: a registry accepting
/// a source layer that others will unpack, and a client that must not leave
/// half a project behind when an archive is refused partway through.
pub fn check_tar_gz(data: &[u8]) -> Result<()> {
    use std::io::Read;
    use tar::EntryType;

    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(data));
    let mut entries = 0usize;
    let mut unpacked = 0u64;
    for entry in archive.entries().context("the archive is not a .tar.gz")? {
        let mut entry = entry.context("the archive is damaged or not gzip-compressed")?;
        entries += 1;
        if entries > MAX_UNPACKED_ENTRIES {
            anyhow::bail!("the archive has more than {MAX_UNPACKED_ENTRIES} entries");
        }
        let path = entry.path().context("an entry has an unreadable path")?;
        let display = path.display().to_string();
        if contained(&path).is_none() {
            anyhow::bail!("{display}: entries must be relative paths inside the archive");
        }
        if matches!(
            entry.header().entry_type(),
            EntryType::Symlink | EntryType::Link
        ) {
            anyhow::bail!(
                "{display} is a link; links are not accepted — replace it with the file it \
                 points to"
            );
        }
        // Counted as read, not from the header, as when unpacking.
        let remaining = MAX_UNPACKED_BYTES - unpacked;
        unpacked += std::io::copy(&mut (&mut entry).take(remaining + 1), &mut std::io::sink())
            .with_context(|| format!("cannot read {display}"))?;
        if unpacked > MAX_UNPACKED_BYTES {
            anyhow::bail!(
                "the archive unpacks to more than {} MiB",
                MAX_UNPACKED_BYTES / (1024 * 1024)
            );
        }
    }
    Ok(())
}

/// `path` as a relative path that stays inside the directory it is joined
/// to, or `None` when it would not.
fn contained(path: &Path) -> Option<std::path::PathBuf> {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

fn append_dir_contents<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    dir: &Path,
    prefix: &str,
) -> Result<()> {
    for (name, path, is_dir) in sorted_entries(dir)? {
        let relative = join(prefix, &name);
        if is_excluded(&relative, is_dir) {
            continue;
        }
        if is_dir {
            builder
                .append_dir(&relative, &path)
                .with_context(|| format!("failed to pack {relative}/"))?;
            append_dir_contents(builder, &path, &relative)?;
        } else {
            builder
                .append_path_with_name(&path, &relative)
                .with_context(|| format!("failed to pack {relative}"))?;
        }
    }
    Ok(())
}

fn collect_packaged(dir: &Path, prefix: &str, out: &mut Vec<String>) -> Result<()> {
    for (name, path, is_dir) in sorted_entries(dir)? {
        let relative = join(prefix, &name);
        if is_excluded(&relative, is_dir) {
            continue;
        }
        if is_dir {
            collect_packaged(&path, &relative, out)?;
        } else {
            out.push(relative);
        }
    }
    Ok(())
}

/// `(name, path, is_dir)` for each entry of `dir`, by name. A symlink counts
/// as a file even when it points at a directory, so a link can never lead
/// the walk outside the project or round in a loop.
fn sorted_entries(dir: &Path) -> Result<Vec<(String, std::path::PathBuf, bool)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let is_dir = entry.file_type()?.is_dir();
        entries.push((
            entry.file_name().to_string_lossy().into_owned(),
            entry.path(),
            is_dir,
        ));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (path, body) in [
            ("AgentCard.json", "{}"),
            ("Dockerfile", "FROM scratch"),
            ("src/agent.py", "print('hi')"),
            ("src/__pycache__/agent.cpython-312.pyc", "bytecode"),
            ("src/stale.pyc", "bytecode"),
            (".env", "OPENAI_API_KEY=real"),
            (".env.local", "OPENAI_API_KEY=real"),
            (".env.example", "OPENAI_API_KEY="),
            (".nasiko/agent.json", "{\"id\":\"deployed\"}"),
            (".git/HEAD", "ref: refs/heads/main"),
            (".DS_Store", ""),
            ("._AgentCard.json", ""),
        ] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        dir
    }

    #[test]
    fn packs_the_project_and_nothing_instance_specific() {
        let dir = project();
        assert_eq!(
            packaged_files(dir.path()).unwrap(),
            [
                ".env.example",
                "AgentCard.json",
                "Dockerfile",
                "src/agent.py",
            ]
        );
    }

    #[test]
    fn the_archive_holds_exactly_the_listed_files() {
        let dir = project();
        let archive = package_dir(dir.path()).unwrap();
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&archive[..]));
        let mut files: Vec<String> = tar
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.header().entry_type().is_file())
            .map(|e| e.path().unwrap().to_string_lossy().into_owned())
            .collect();
        files.sort();
        assert_eq!(files, packaged_files(dir.path()).unwrap());
    }

    #[test]
    fn file_contents_survive_packing() {
        let dir = project();
        let archive = package_dir(dir.path()).unwrap();
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&archive[..]));
        let mut entry = tar
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .find(|e| e.path().unwrap().to_string_lossy() == "src/agent.py")
            .unwrap();
        let mut body = String::new();
        entry.read_to_string(&mut body).unwrap();
        assert_eq!(body, "print('hi')");
    }

    /// The same files pack to the same bytes whenever and wherever they were
    /// written — what lets a retried publish of an unchanged project pass the
    /// registry's version lock.
    #[test]
    fn identical_files_pack_identically_whatever_their_timestamps() {
        let dir = project();
        let first = package_dir(dir.path()).unwrap();

        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        for path in ["AgentCard.json", "src/agent.py", "src"] {
            fs::File::open(dir.path().join(path))
                .unwrap()
                .set_modified(later)
                .unwrap();
        }
        assert_eq!(package_dir(dir.path()).unwrap(), first);

        // And an unpacked copy — a fresh checkout, or an upload the registry
        // repacks — packs back to the same bytes.
        let copy = tempfile::tempdir().unwrap();
        unpack_tar_gz(&first, copy.path()).unwrap();
        assert_eq!(package_dir(copy.path()).unwrap(), first);
    }

    #[cfg(unix)]
    #[test]
    fn packing_keeps_the_executable_bit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = project();
        let script = dir.path().join("run.sh");
        fs::write(&script, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let archive = package_dir(dir.path()).unwrap();
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&archive[..]));
        let mode = tar
            .entries()
            .unwrap()
            .map(|e| e.unwrap())
            .find(|e| e.path().unwrap().to_string_lossy() == "run.sh")
            .unwrap()
            .header()
            .mode()
            .unwrap();
        assert_eq!(mode & 0o111, 0o111, "a script must stay runnable");
    }

    #[test]
    fn env_examples_are_packed_and_env_files_are_not() {
        for name in [".env.example", ".env.sample", ".env.template"] {
            assert!(!is_excluded(name, false), "{name} documents the variables");
        }
        for name in [".env", ".env.local", ".env.production", "deploy/.env"] {
            assert!(is_excluded(name, false), "{name} holds values");
        }
    }

    /// A `.tar.gz` of `(path, entry type, body)`, written with raw headers so
    /// a test can produce what a well-behaved `tar` never would.
    fn crafted(entries: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        for (path, kind, body) in entries {
            let mut header = tar::Header::new_gnu();
            // Bypasses `set_path`'s own `..` check, as a hostile archive would.
            let name = path.as_bytes();
            header.as_old_mut().name[..name.len()].copy_from_slice(name);
            header.set_entry_type(*kind);
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            if *kind == tar::EntryType::Symlink {
                header.set_link_name("/etc/passwd").unwrap();
            }
            header.set_cksum();
            builder.append(&header, *body).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn an_upload_unpacks_to_what_was_packed() {
        let dir = project();
        let archive = package_dir(dir.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        unpack_tar_gz(&archive, out.path()).unwrap();
        assert_eq!(
            packaged_files(out.path()).unwrap(),
            packaged_files(dir.path()).unwrap()
        );
        assert_eq!(
            fs::read_to_string(out.path().join("src/agent.py")).unwrap(),
            "print('hi')"
        );
    }

    #[test]
    fn an_upload_cannot_write_outside_its_directory() {
        let parent = tempfile::tempdir().unwrap();
        let out = parent.path().join("unpacked");
        fs::create_dir(&out).unwrap();
        for path in ["../escaped.txt", "a/../../escaped.txt", "/tmp/escaped.txt"] {
            let archive = crafted(&[(path, tar::EntryType::Regular, b"x")]);
            let err = unpack_tar_gz(&archive, &out).unwrap_err();
            assert!(err.to_string().contains("relative paths"), "{path}: {err}");
        }
        assert!(!parent.path().join("escaped.txt").exists());
    }

    #[test]
    fn an_upload_may_not_carry_links() {
        let out = tempfile::tempdir().unwrap();
        let archive = crafted(&[("passwd", tar::EntryType::Symlink, b"")]);
        let err = unpack_tar_gz(&archive, out.path()).unwrap_err();
        assert!(err.to_string().contains("is a link"), "{err}");
        assert!(!out.path().join("passwd").exists());
    }

    #[test]
    fn checking_an_archive_applies_the_unpack_rules_without_writing() {
        assert!(check_tar_gz(&package_dir(project().path()).unwrap()).is_ok());
        for (path, kind, wanted) in [
            ("../escaped.txt", tar::EntryType::Regular, "relative paths"),
            (
                "/tmp/escaped.txt",
                tar::EntryType::Regular,
                "relative paths",
            ),
            ("passwd", tar::EntryType::Symlink, "is a link"),
            ("hosts", tar::EntryType::Link, "is a link"),
        ] {
            let archive = crafted(&[("ok.txt", tar::EntryType::Regular, b"x"), (path, kind, b"")]);
            let err = check_tar_gz(&archive).unwrap_err();
            assert!(err.to_string().contains(wanted), "{path}: {err}");
        }
        assert!(check_tar_gz(b"PK\x03\x04 a zip, not a tarball").is_err());
    }

    #[test]
    fn checking_an_archive_counts_what_it_unpacks_to() {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        let mut header = tar::Header::new_gnu();
        let size = MAX_UNPACKED_BYTES + 1;
        header.set_size(size);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                "zeros",
                std::io::Read::take(std::io::repeat(0), size),
            )
            .unwrap();
        let bomb = builder.into_inner().unwrap().finish().unwrap();
        let err = check_tar_gz(&bomb).unwrap_err();
        assert!(err.to_string().contains("MiB"), "{err}");
    }

    #[test]
    fn what_is_not_an_archive_is_refused() {
        let out = tempfile::tempdir().unwrap();
        assert!(unpack_tar_gz(b"PK\x03\x04 a zip, not a tarball", out.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_unpacked_file_keeps_its_execute_bit_and_nothing_else() {
        use std::os::unix::fs::PermissionsExt;
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::default(),
        ));
        for (path, mode) in [("setup.sh", 0o755), ("suid", 0o4777), ("open.txt", 0o666)] {
            let mut header = tar::Header::new_gnu();
            header.set_size(1);
            header.set_mode(mode);
            builder.append_data(&mut header, path, &b"x"[..]).unwrap();
        }
        let archive = builder.into_inner().unwrap().finish().unwrap();
        let out = tempfile::tempdir().unwrap();
        unpack_tar_gz(&archive, out.path()).unwrap();
        let mode = |name: &str| {
            fs::metadata(out.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode("setup.sh"), 0o755, "a script must stay runnable");
        assert_eq!(mode("suid"), 0o755, "setuid and world-write are dropped");
        assert_eq!(mode("open.txt"), 0o644);
    }

    #[test]
    fn an_upload_never_writes_through_a_link_already_in_its_destination() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("victim.txt"), "original").unwrap();
        let out = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("victim.txt"),
            out.path().join("README.md"),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.path(), out.path().join("src")).unwrap();

        for path in ["README.md", "src/agent.py"] {
            let archive = crafted(&[(path, tar::EntryType::Regular, b"replaced")]);
            let err = unpack_tar_gz(&archive, out.path()).unwrap_err();
            assert!(err.to_string().contains("already a link"), "{path}: {err}");
        }
        assert_eq!(
            fs::read_to_string(outside.path().join("victim.txt")).unwrap(),
            "original"
        );
        assert!(!outside.path().join("agent.py").exists());
    }

    #[test]
    fn a_symlink_is_packed_as_a_link_and_never_followed() {
        let dir = project();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("linked")).unwrap();
        let files = packaged_files(dir.path()).unwrap();
        assert!(files.contains(&"linked".to_string()));
        assert!(!files.iter().any(|f| f.contains("secret.txt")));
    }
}
