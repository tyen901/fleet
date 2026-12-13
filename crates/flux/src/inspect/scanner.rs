use super::{Files, InspectionError, InventoryPolicy, Mode, Result, ScanProgress};
use crate::{
    input::FLEET_DIRECTORY,
    inventory::Inventory,
    profile::{read_manifest_parts, read_recipe},
};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use flux::{Goal, Key, LocalFile, Recipe, Stamp};
use relative_path::RelativePath;
use std::{
    collections::{BTreeSet, HashSet},
    io::{self, Read},
    path::Path,
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

// Bound both payload re-reading after interruption and tiny-file transaction size.
const CHECKPOINT_BYTES: u64 = 64 * 1024 * 1024;
const CHECKPOINT_FILES: usize = 128;
pub(super) const CHECKPOINT_EVENT: &str = "fleet.inventory.checkpoint";

struct Inspection<'a> {
    inventory: &'a Inventory,
    pending_bytes: u64,
    goal: &'a Goal,
    mode: Mode,
    cancel: &'a CancellationToken,
    progress: &'a ScanProgress,
    cached: redb::ReadOnlyTable<&'static str, &'static [u8]>,
    wanted: Option<HashSet<Key>>,
    files: Files,
    changed: Files,
    pending: Vec<(Arc<RelativePath>, Stamp)>,
    extras: Vec<(Arc<RelativePath>, u64)>,
    directories: BTreeSet<Arc<RelativePath>>,
    exact: bool,
}
struct Meter<'a> {
    file: &'a mut std::fs::File,
    cancel: &'a CancellationToken,
    progress: &'a ScanProgress,
}
impl Read for Meter<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::other("scan cancelled"));
        }
        let n = self.file.read(buf)?;
        self.progress.read(n);
        Ok(n)
    }
}

fn open_file(dir: &Dir, name: &str) -> io::Result<std::fs::File> {
    let mut opts = OpenOptions::new();
    opts.read(true).follow(FollowSymlinks::No);
    Ok(dir.open_with(name, &opts)?.into_std())
}

fn open_parent(root: &Dir, parent: Option<&RelativePath>) -> io::Result<Dir> {
    let mut dir = root.try_clone()?;
    for component in parent.into_iter().flat_map(|path| path.iter()) {
        dir = dir.open_dir_nofollow(component)?;
    }
    Ok(dir)
}

fn same_part_lengths(left: &Recipe, right: &Recipe) -> bool {
    left.keys()
        .iter()
        .map(Key::length)
        .eq(right.keys().iter().map(Key::length))
}

impl Inspection<'_> {
    fn checkpoint(&mut self) -> Result<()> {
        if self.changed.is_empty() {
            return Ok(());
        }
        self.inventory.update(&self.changed, None)?;
        self.cached = self.inventory.reader()?;
        tracing::debug!(name: CHECKPOINT_EVENT, files=self.changed.len(),bytes=self.pending_bytes,"committed scan checkpoint");
        self.changed.clear();
        self.pending_bytes = 0;
        Ok(())
    }

    fn cached_file(&self, path: &RelativePath, stamp: &Stamp) -> Result<Option<LocalFile>> {
        if self.mode == Mode::Verify {
            return Ok(None);
        }
        let recipe = match Inventory::lookup(&self.cached, path, stamp) {
            // A malformed value needs only one fresh observation, not a database reset.
            Err(InspectionError::InventoryCorrupt(_))
                if self.mode == Mode::Prepare(InventoryPolicy::RebuildCorrupt) =>
            {
                return Ok(None)
            }
            result => result?,
        };
        if let (Mode::Prepare(_), Some(observed), Some(expected)) =
            (self.mode, &recipe, self.goal.files().get(path))
        {
            if observed.length() == expected.length() && !same_part_lengths(observed, expected) {
                // The stamp is still valid, but the old observation cannot answer
                // whether the file matches the new part layout.
                return Ok(None);
            }
        }
        Ok(recipe.map(|recipe| LocalFile {
            stamp: stamp.clone(),
            recipe,
        }))
    }

    fn record_expected(&mut self, path: Arc<RelativePath>, file: LocalFile) {
        self.exact &= self.goal.files().get(&path) == Some(&file.recipe);
        self.files.insert(path, file);
    }

    fn read_file(
        &mut self,
        dir: &Dir,
        name: &str,
        path: &Arc<RelativePath>,
        mut file: std::fs::File,
        stamp: Stamp,
    ) -> Result<LocalFile> {
        let mut reader = Meter {
            file: &mut file,
            cancel: self.cancel,
            progress: self.progress,
        };
        let expected = self.goal.files().get(path);
        let recipe = match expected {
            Some(expected) if expected.length() == stamp.length() => {
                read_manifest_parts(&mut reader, expected)
            }
            _ => read_recipe(path, stamp.length(), &mut reader),
        };
        if self.cancel.is_cancelled() {
            return Err(flux::Error::Cancelled.into());
        }
        let mut recipe = recipe?;
        if recipe.length() != stamp.length()
            || Stamp::from_file(&file)? != stamp
            || Stamp::from_file(&open_file(dir, name)?)? != stamp
        {
            return Err(flux::Error::Conflict(format!("changed during scan: {path}")).into());
        }
        if let Some(expected) =
            expected.filter(|expected| *expected != &recipe && expected.length() == stamp.length())
        {
            // A previous layout can still supply parts to the new goal, even
            // when its new boundaries cut across those parts.
            match Inventory::lookup(&self.cached, path, &stamp) {
                Ok(Some(previous)) if !same_part_lengths(&previous, expected) => {
                    let wanted = self.wanted.get_or_insert_with(|| {
                        self.goal
                            .files()
                            .values()
                            .flat_map(|file| file.keys())
                            .cloned()
                            .collect()
                    });
                    let reusable_bytes = |recipe: &Recipe| -> u64 {
                        recipe
                            .keys()
                            .iter()
                            .filter(|key| wanted.contains(*key))
                            .collect::<HashSet<_>>()
                            .into_iter()
                            .map(Key::length)
                            .sum()
                    };
                    if reusable_bytes(&previous) > reusable_bytes(&recipe) {
                        recipe = previous;
                    }
                }
                Ok(_) | Err(InspectionError::InventoryCorrupt(_)) => {}
                Err(error) => return Err(error),
            }
        }
        let observed = LocalFile { stamp, recipe };
        self.pending_bytes = self.pending_bytes.saturating_add(observed.stamp.length());
        self.changed.insert(path.clone(), observed.clone());
        if self.pending_bytes >= CHECKPOINT_BYTES || self.changed.len() >= CHECKPOINT_FILES {
            self.checkpoint()?;
        }
        Ok(observed)
    }

    fn scan_pending(&mut self, root: &Dir) -> Result<()> {
        if self.mode == Mode::Check {
            return Ok(());
        }
        let mut pending = std::mem::take(&mut self.pending);
        let total = pending
            .iter()
            .fold(0u64, |sum, (_, stamp)| sum.saturating_add(stamp.length()));
        let total = self
            .extras
            .iter()
            .fold(total, |sum, (_, length)| sum.saturating_add(*length));
        self.progress.plan(total, !self.extras.is_empty());
        pending.sort_by(|(left, _), (right, _)| left.parent().cmp(&right.parent()));
        for group in pending.chunk_by(|(left, _), (right, _)| left.parent() == right.parent()) {
            let dir = open_parent(root, group[0].0.parent())?;
            for (path, expected) in group {
                if self.cancel.is_cancelled() {
                    return Err(flux::Error::Cancelled.into());
                }
                let name = path.file_name().expect("enumerated file name");
                let file = open_file(&dir, name)?;
                if Stamp::from_file(&file)? != *expected {
                    return Err(
                        flux::Error::Conflict(format!("changed during scan: {path}")).into(),
                    );
                }
                let file = self.read_file(&dir, name, path, file, expected.clone())?;
                self.record_expected(path.clone(), file);
            }
        }
        Ok(())
    }

    fn find_extra_donors(&mut self, root: &Dir) -> Result<()> {
        if self.extras.is_empty() {
            return Ok(());
        }
        let mut missing: HashSet<_> = self
            .goal
            .files()
            .iter()
            .filter(|(p, r)| self.files.get(*p).is_none_or(|f| &f.recipe != *r))
            .flat_map(|(_, r)| r.keys())
            .cloned()
            .collect();
        for file in self.files.values() {
            for key in file.recipe.keys() {
                missing.remove(key);
            }
        }
        if missing.is_empty() {
            self.progress.plan(self.progress.sample().bytes_read, false);
            return Ok(());
        }
        // The donor search can stop early once every remaining part is available.
        let mut total = self
            .extras
            .iter()
            .fold(self.progress.sample().bytes_read, |sum, (_, length)| {
                sum.saturating_add(*length)
            });
        self.progress.plan(total, true);
        for (path, planned_length) in std::mem::take(&mut self.extras) {
            if missing.is_empty() {
                break;
            }
            if self.cancel.is_cancelled() {
                return Err(flux::Error::Cancelled.into());
            }
            let dir = open_parent(root, path.parent())?;
            let name = path.file_name().expect("enumerated file name");
            let file = open_file(&dir, name)?;
            let stamp = Stamp::from_file(&file)?;
            let observed = match self.cached_file(&path, &stamp)? {
                Some(cached) => {
                    total = total.saturating_sub(planned_length);
                    self.progress.plan(total, true);
                    cached
                }
                None => {
                    if stamp.length() != planned_length {
                        total = total
                            .saturating_sub(planned_length)
                            .saturating_add(stamp.length());
                        self.progress.plan(total, true);
                    }
                    self.read_file(&dir, name, &path, file, stamp)?
                }
            };
            for key in observed.recipe.keys() {
                missing.remove(key);
            }
            self.files.insert(path, observed);
        }
        self.progress.plan(self.progress.sample().bytes_read, false);
        Ok(())
    }
    fn walk(&mut self, dir: &Dir, prefix: &RelativePath) -> Result<bool> {
        let mut private = false;
        let mut visible = false;
        for entry in dir.entries()? {
            if self.cancel.is_cancelled() {
                return Err(flux::Error::Cancelled.into());
            }
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                self.exact = false;
                continue;
            };
            if name.eq_ignore_ascii_case(FLEET_DIRECTORY)
                || name.eq_ignore_ascii_case(flux::PRIVATE_DIRECTORY)
            {
                private = true;
                continue;
            }
            let meta = dir.symlink_metadata(name)?;
            #[cfg(windows)]
            {
                use cap_std::fs::MetadataExt;
                if meta.file_attributes()
                    & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
                    != 0
                {
                    return Err(flux::Error::Conflict(format!(
                        "target contains a reparse point: {name}"
                    ))
                    .into());
                }
            }
            let path: Arc<RelativePath> = prefix.join(name).into();
            if meta.is_dir() {
                let only_private = self.walk(&dir.open_dir_nofollow(name)?, &path)?;
                if self.goal.directories().contains(&path) {
                    self.directories.insert(path);
                } else if !only_private {
                    self.exact = false;
                }
                private |= only_private;
                visible |= !only_private;
            } else if meta.is_file() {
                self.progress.found(meta.len());
                visible = true;
                if !self.goal.files().contains_key(&path) {
                    self.exact = false;
                    if matches!(self.mode, Mode::Prepare(_)) {
                        self.extras.push((path, meta.len()));
                    }
                    continue;
                }
                let stamp = Stamp::from_file(&open_file(dir, name)?)?;
                if let Some(file) = self.cached_file(&path, &stamp)? {
                    self.record_expected(path, file);
                } else if self.mode == Mode::Check {
                    self.exact = false;
                } else {
                    self.pending.push((path, stamp));
                }
            } else {
                return Err(
                    flux::Error::Conflict(format!("unsupported target entry: {path}")).into(),
                );
            }
        }
        Ok(private && !visible)
    }
}

pub(super) fn root(path: &Path, create: bool) -> Result<Dir> {
    if create {
        std::fs::create_dir_all(path)?;
    }
    let meta = std::fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
        {
            return Err(flux::Error::Conflict("target is a reparse point".into()).into());
        }
    }
    if !meta.is_dir() || meta.is_symlink() {
        return Err(flux::Error::Conflict("invalid target directory".into()).into());
    }
    Ok(Dir::open_ambient_dir(path, ambient_authority())?)
}
pub(super) fn observe(
    root: &Dir,
    inventory: &Inventory,
    goal: &Goal,
    mode: Mode,
    cancel: &CancellationToken,
    progress: &ScanProgress,
) -> Result<(bool, Files)> {
    let mut scan = Inspection {
        pending_bytes: 0,
        inventory,
        goal,
        mode,
        cancel,
        progress,
        cached: inventory.reader()?,
        wanted: None,
        files: Files::new(),
        changed: Files::new(),
        pending: Vec::new(),
        extras: Vec::new(),
        directories: Default::default(),
        exact: true,
    };
    let scanned = scan
        .walk(root, RelativePath::new(""))
        .and_then(|_| scan.scan_pending(root))
        .and_then(|_| scan.find_extra_donors(root));
    scan.checkpoint()?;
    scanned?;
    let exact = scan.exact
        && scan.files.len() == goal.files().len()
        && scan.directories.len() == goal.directories().len();
    Ok((exact, scan.files))
}
