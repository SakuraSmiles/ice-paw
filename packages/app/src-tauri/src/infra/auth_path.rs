//! Filesystem-aware path resolution for authorization decisions.
//!
//! A missing leaf is not evidence that its parent directories are ordinary
//! directories: an existing ancestor may be a symlink or a Windows junction.
//! Keep the lexical helpers in `path_norm` separate; callers may normalize this
//! resolved path for comparison, but must not normalize away `link/..` first.
//!
//! This resolves a snapshot of the filesystem. It does not prevent another
//! process from replacing a link between authorization and the actual operation.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Resolve the real location of an existing path or a not-yet-created target.
///
/// Relative inputs use the process current directory, as the file tools do.
/// Existing ancestors are resolved before applying subsequent `..` components.
/// Only genuinely missing components become a new suffix; inaccessible paths,
/// dangling links, link cycles and non-directory parents return an error.
///
/// The result is absolute and retains the platform's canonical representation
/// (including Windows verbatim/UNC prefixes). No filesystem writes are made.
pub fn resolve(path: &Path) -> io::Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty authorization path",
        ));
    }

    match fs::canonicalize(path) {
        Ok(resolved) => return Ok(resolved),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    // On Unix absolute() preserves `..`; it must be interpreted only after the
    // preceding link has been resolved. On Windows absolute() applies native
    // Win32 absolute-path rules, including drive-relative paths, and preserves
    // verbatim paths. Do not use path_norm::lexical_normalize here.
    let absolute = std::path::absolute(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        let verbatim = matches!(
            absolute.components().next(),
            Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim()
        );
        if verbatim
            && absolute
                .components()
                .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
        {
            // Verbatim paths deliberately bypass Win32 dot-component processing.
            // If the OS could not resolve one, do not invent a Unix interpretation
            // of `..` and accidentally grant access to a different location.
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unresolved dot component in a Windows verbatim authorization path",
            ));
        }
        if !verbatim
            && path.components().any(|component| match component {
                Component::Normal(name) => matches!(name.encode_wide().last(), Some(32 | 46)),
                _ => false,
            })
        {
            // A trailing dot/space can resolve differently as the final name
            // and as an ancestor of a missing leaf. Canonicalizing that parent
            // and appending the leaf is therefore not a reliable prediction of
            // the actual operation. Refuse to invent a location; callers can
            // request approval without caching a path/directory grant.
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "ambiguous trailing dot or space in an unresolved Windows authorization path",
            ));
        }
    }
    let mut components = absolute.components().peekable();
    let mut anchor = PathBuf::new();
    while matches!(
        components.peek(),
        Some(Component::Prefix(_) | Component::RootDir)
    ) {
        anchor.push(
            components
                .next()
                .expect("peeked path component")
                .as_os_str(),
        );
    }
    if !anchor.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "authorization path has no absolute filesystem root",
        ));
    }

    // A missing/unavailable drive or UNC share is not a creatable suffix.
    let mut resolved = fs::canonicalize(anchor)?;
    let mut missing_components = 0usize;
    for component in components {
        match component {
            Component::Normal(name) => {
                if missing_components != 0 {
                    resolved.push(name);
                    missing_components += 1;
                    continue;
                }

                require_directory(&resolved)?;
                let candidate = resolved.join(name);
                match fs::symlink_metadata(&candidate) {
                    // Metadata without following links distinguishes a missing
                    // name from an existing link whose target does not exist.
                    // Canonicalization must succeed for every existing entry.
                    Ok(_) => resolved = fs::canonicalize(candidate)?,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        resolved = candidate;
                        missing_components = 1;
                    }
                    Err(error) => return Err(error),
                }
            }
            Component::ParentDir => {
                if missing_components == 0 {
                    require_directory(&resolved)?;
                } else {
                    missing_components -= 1;
                }
                // pop() does not escape a drive/share/filesystem root. Once the
                // missing suffix is exhausted, later components are probed
                // again so `missing/../another-link/new` resolves that link.
                resolved.pop();
            }
            Component::CurDir => {
                if missing_components == 0 {
                    require_directory(&resolved)?;
                }
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "unexpected root in authorization path",
                ));
            }
        }
    }
    Ok(resolved)
}

fn require_directory(path: &Path) -> io::Result<()> {
    if fs::metadata(path)?.is_dir() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "authorization path traverses a non-directory",
        ))
    }
}

/// Shared isolated link fixtures for authorization integration tests.
#[cfg(test)]
pub(crate) mod test_support {
    use std::fs;
    use std::path::{Component, Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TREE: AtomicU64 = AtomicU64::new(0);
    const TREE_PREFIX: &str = "ice-paw-auth-path-";

    pub(crate) struct TestTree {
        pub(crate) root: PathBuf,
        parent: PathBuf,
        links: Vec<PathBuf>,
    }

    impl TestTree {
        pub(crate) fn new() -> Self {
            Self::in_parent(&std::env::temp_dir())
        }

        pub(crate) fn in_parent(parent: &Path) -> Self {
            fs::create_dir_all(parent).expect("create isolated fixture parent");
            let parent = parent.canonicalize().expect("canonical fixture parent");
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock")
                .as_nanos();
            let name = format!(
                "{TREE_PREFIX}{}-{nonce}-{}",
                std::process::id(),
                NEXT_TREE.fetch_add(1, Ordering::Relaxed)
            );
            let root = parent.join(name);
            fs::create_dir(&root).expect("create unique isolated fixture");
            let root = root.canonicalize().expect("canonical isolated fixture");
            Self {
                root,
                parent,
                links: Vec::new(),
            }
        }

        pub(crate) fn path(&self, relative: &str) -> PathBuf {
            let relative = Path::new(relative);
            assert!(
                relative
                    .components()
                    .all(|part| matches!(part, Component::Normal(_))),
                "fixture paths must remain within their isolated root"
            );
            self.root.join(relative)
        }

        pub(crate) fn dir(&self, relative: &str) -> PathBuf {
            let path = self.path(relative);
            fs::create_dir_all(&path).expect("create fixture directory");
            path
        }

        pub(crate) fn file(&self, relative: &str) -> PathBuf {
            let path = self.path(relative);
            fs::create_dir_all(path.parent().expect("fixture file parent"))
                .expect("create fixture file parent");
            fs::write(&path, b"fixture").expect("create fixture file");
            path
        }

        pub(crate) fn link_dir(&mut self, relative: &str, target: &Path) -> PathBuf {
            assert!(target.is_absolute() && target.starts_with(&self.root));
            let link = self.path(relative);
            fs::create_dir_all(link.parent().expect("fixture link parent"))
                .expect("create fixture link parent");
            self.links.push(link.clone());

            #[cfg(unix)]
            std::os::unix::fs::symlink(target, &link).expect("create fixture directory symlink");

            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;

                // Junction creation requires no administrator/developer-mode
                // privilege. Values enter quoted environment expansions, not
                // interpolated shell code; all paths belong to this fixture.
                let output = std::process::Command::new("cmd.exe")
                    .args(["/D", "/C"])
                    .raw_arg("mklink /J \"%ICEPAW_AUTH_TEST_LINK%\" \"%ICEPAW_AUTH_TEST_TARGET%\"")
                    .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                    .env("ICEPAW_AUTH_TEST_LINK", ordinary_windows_path(&link))
                    .env("ICEPAW_AUTH_TEST_TARGET", ordinary_windows_path(target))
                    .output()
                    .expect("launch junction creation for isolated fixture");
                assert!(
                    output.status.success(),
                    "fixture junction failed: {} {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            link
        }

        /// Remove only a registered link so a test can safely retarget it.
        pub(crate) fn unlink_dir(&mut self, relative: &str) {
            let link = self.path(relative);
            let index = self
                .links
                .iter()
                .position(|registered| registered == &link)
                .expect("only registered fixture links may be unlinked");
            fs::read_link(&link).expect("registered fixture path must still be a link");
            #[cfg(windows)]
            fs::remove_dir(&link).expect("unlink fixture junction without following it");
            #[cfg(unix)]
            fs::remove_file(&link).expect("unlink fixture symlink without following it");
            self.links.remove(index);
        }
    }

    #[cfg(windows)]
    pub(super) fn ordinary_windows_path(path: &Path) -> PathBuf {
        let text = path.as_os_str().to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            PathBuf::from(format!(r"\\{rest}"))
        } else if let Some(rest) = text.strip_prefix(r"\\?\") {
            PathBuf::from(rest)
        } else {
            path.to_path_buf()
        }
    }

    impl Drop for TestTree {
        fn drop(&mut self) {
            // Remove junctions/symlinks themselves before recursive cleanup.
            // A failed unlink leaves the isolated tree for diagnosis instead of
            // recursively deleting through an uncertain link.
            for link in self.links.iter().rev() {
                #[cfg(windows)]
                let result = fs::remove_dir(link);
                #[cfg(unix)]
                let result = fs::remove_file(link);
                match result {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        eprintln!("leaving isolated link fixture after unlink error: {error}");
                        return;
                    }
                }
            }

            // Verify the final absolute deletion target, including its current
            // real identity, before any recursive removal on Windows or Unix.
            let is_our_root = self.root.is_absolute()
                && self.root.parent() == Some(self.parent.as_path())
                && self
                    .root
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(TREE_PREFIX))
                && fs::canonicalize(&self.root).is_ok_and(|path| path == self.root);
            if !is_our_root {
                eprintln!("leaving isolated fixture whose cleanup identity could not be verified");
                return;
            }
            if let Err(error) = fs::remove_dir_all(&self.root) {
                eprintln!("isolated fixture cleanup failed: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::TestTree;
    use super::*;

    #[test]
    fn new_and_existing_targets_follow_external_directory_links() {
        let mut tree = TestTree::new();
        tree.dir("workspace");
        let outside = tree.dir("outside");
        let existing = tree.file("outside/existing.txt");
        let link = tree.link_dir("workspace/link", &outside);

        assert_eq!(
            resolve(&link.join("existing.txt")).unwrap(),
            existing.canonicalize().unwrap()
        );
        assert_eq!(
            resolve(&link.join("new.txt")).unwrap(),
            outside.join("new.txt")
        );
        assert_eq!(
            resolve(&link.join("new/deep/leaf.txt")).unwrap(),
            outside.join("new/deep/leaf.txt")
        );
        assert!(
            !outside.join("new.txt").exists(),
            "resolution does not create targets"
        );
    }

    #[test]
    fn ordinary_new_paths_and_internal_links_keep_their_actual_location() {
        let mut tree = TestTree::new();
        let workspace = tree.dir("workspace");
        let inner = tree.dir("workspace/inner");
        let link = tree.link_dir("workspace/link", &inner);
        assert_eq!(
            resolve(&workspace.join("new/deep/file.txt")).unwrap(),
            workspace.join("new/deep/file.txt")
        );
        assert_eq!(
            resolve(&link.join("new.txt")).unwrap(),
            inner.join("new.txt")
        );
        assert_eq!(resolve(&workspace).unwrap(), workspace);
    }

    #[test]
    fn chained_links_are_resolved_before_appending_missing_components() {
        let mut tree = TestTree::new();
        let outside = tree.dir("outside");
        let first = tree.link_dir("first", &outside);
        let second = tree.link_dir("workspace/second", &first);
        assert_eq!(
            resolve(&second.join("missing/file.txt")).unwrap(),
            outside.join("missing/file.txt")
        );
    }

    #[test]
    fn dangling_links_and_link_cycles_are_errors() {
        let mut tree = TestTree::new();
        let target = tree.dir("temporary-target");
        let dangling = tree.link_dir("dangling", &target);
        fs::remove_dir(target).unwrap();
        assert!(resolve(&dangling).is_err());
        assert!(resolve(&dangling.join("new/deep.txt")).is_err());

        let second = tree.path("loop-b");
        let first = tree.link_dir("loop-a", &second);
        tree.link_dir("loop-b", &first);
        assert!(resolve(&first.join("new.txt")).is_err());
    }

    #[test]
    fn registered_link_can_be_retargeted_without_touching_the_old_target() {
        let mut tree = TestTree::new();
        let first = tree.dir("first");
        let second = tree.dir("second");
        let marker = tree.file("first/keep.txt");
        let link = tree.link_dir("workspace/link", &first);
        assert_eq!(
            resolve(&link.join("new.txt")).unwrap(),
            first.join("new.txt")
        );
        tree.unlink_dir("workspace/link");
        assert!(
            marker.exists(),
            "unlinking never deletes the linked directory contents"
        );
        tree.link_dir("workspace/link", &second);
        assert_eq!(
            resolve(&link.join("new.txt")).unwrap(),
            second.join("new.txt")
        );
        assert!(marker.exists());
    }

    #[test]
    fn parent_components_follow_native_link_resolution_order() {
        let mut tree = TestTree::new();
        tree.dir("workspace");
        let nested = tree.dir("outside/nested");
        let link = tree.link_dir("workspace/link", &nested);
        let parent = link.join("..");
        let actual_parent = parent.canonicalize().unwrap();
        assert_eq!(
            resolve(&parent.join("new.txt")).unwrap(),
            actual_parent.join("new.txt")
        );
        #[cfg(unix)]
        assert_eq!(
            actual_parent,
            tree.path("outside"),
            "Unix must resolve link before .."
        );
    }

    #[test]
    fn leaving_a_missing_suffix_resumes_link_and_directory_checks() {
        let mut tree = TestTree::new();
        let workspace = tree.dir("workspace");
        let outside = tree.dir("outside");
        tree.link_dir("workspace/link", &outside);
        tree.file("workspace/plain-file");
        assert_eq!(
            resolve(&workspace.join("missing/deep/../../link/new.txt")).unwrap(),
            outside.join("new.txt")
        );
        assert!(resolve(&workspace.join("missing/../plain-file/child.txt")).is_err());
        assert!(resolve(&workspace.join("plain-file/child.txt")).is_err());
        #[cfg(unix)]
        assert!(resolve(&workspace.join("plain-file/../new.txt")).is_err());
    }

    #[test]
    fn empty_paths_are_rejected_and_relative_paths_use_process_cwd() {
        assert_eq!(
            resolve(Path::new("")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        // No global set_current_dir: other tests may run concurrently.
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let tree = TestTree::in_parent(&cwd.join("test-results"));
        let target = tree.path("new/deep.txt");
        let relative = target.strip_prefix(&cwd).unwrap();
        assert_eq!(resolve(relative).unwrap(), target);
    }

    #[cfg(windows)]
    #[test]
    fn windows_verbatim_inputs_keep_the_same_physical_target() {
        let mut tree = TestTree::new();
        let outside = tree.dir("outside");
        let link = tree.link_dir("workspace/link", &outside);
        assert!(tree.root.to_string_lossy().starts_with(r"\\?\"));
        assert_eq!(
            resolve(&link.join("new/deep.txt")).unwrap(),
            outside.join("new/deep.txt")
        );
        let ordinary = test_support::ordinary_windows_path(&link);
        assert_eq!(
            resolve(&ordinary.join("new/deep.txt")).unwrap(),
            outside.join("new/deep.txt")
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_unresolved_alias_components_do_not_invent_locations() {
        let mut tree = TestTree::new();
        let workspace = tree.dir("workspace");
        let outside = tree.dir("outside");
        tree.link_dir("workspace/link", &outside);
        let ordinary = test_support::ordinary_windows_path(&workspace);
        for name in ["link.", "link ", "link. ", "new.", "new "] {
            let target = ordinary.join(name).join("new.txt");
            assert_eq!(
                resolve(&target).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "unresolved Win32 aliases cannot create remembered grants: {name}"
            );
        }
    }
}
