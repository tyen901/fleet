use crate::inspect::{InspectionError, Mode};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, OpenOptions};
use flux::{Key, LocalFile, Recipe, Stamp};
use redb::{
    backends::FileBackend, Database, DatabaseError, ReadableDatabase, StorageBackend, StorageError,
    TableDefinition,
};
use relative_path::RelativePath;
use std::{collections::BTreeMap, io, sync::Arc};

#[cfg(test)]
mod tests;

const DATABASE_FILE: &str = "swifty-inventory-v1.redb";

/// A hint for the desktop while the actual inventory is being checked.
pub fn has_inventory(target: &std::path::Path) -> bool {
    target
        .join(crate::input::FLEET_DIRECTORY)
        .join(DATABASE_FILE)
        .is_file()
}
const FILES: TableDefinition<&str, &[u8]> = TableDefinition::new("recipes");
type Result<T> = std::result::Result<T, InspectionError>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InventoryPolicy {
    Preserve,
    RebuildCorrupt,
}

fn failure(error: impl std::fmt::Display) -> InspectionError {
    InspectionError::Inventory(error.to_string())
}

fn corrupt(error: impl std::fmt::Display) -> InspectionError {
    InspectionError::InventoryCorrupt(error.to_string())
}

// redb 4 reports a bad signature as synthetic InvalidData and a newer format
// as Corrupted. Never discard an unsupported version or a device I/O error.
fn open_error(error: DatabaseError) -> InspectionError {
    let damaged = match &error {
        DatabaseError::Storage(StorageError::Corrupted(reason)) => {
            !reason.contains("file format version")
        }
        DatabaseError::Storage(StorageError::Io(e)) => {
            e.kind() == io::ErrorKind::InvalidData && e.raw_os_error().is_none()
        }
        _ => false,
    };
    if damaged {
        corrupt(error)
    } else {
        failure(error)
    }
}

fn open_database(file: File, created: bool, mode: Mode) -> Result<Database> {
    let original = file.metadata()?;
    if !original.is_file() || original.nlink() != 1 {
        return Err(failure("invalid or shared inventory file"));
    }
    let backend = FileBackend::new(file.try_clone()?.into_std()).map_err(failure)?;
    let repair = mode == Mode::Prepare(InventoryPolicy::RebuildCorrupt);
    if !created && !repair && backend.len()? == 0 {
        return Err(corrupt("empty inventory"));
    }
    match Database::builder()
        .create_with_backend(backend)
        .map_err(open_error)
    {
        Err(InspectionError::InventoryCorrupt(_)) if repair => {
            // Reacquire redb's exclusive lock on the same open file. Never reopen
            // by name or truncate a replacement installed by another process.
            let backend = FileBackend::new(file.try_clone()?.into_std()).map_err(failure)?;
            let current = file.metadata()?;
            if current.nlink() != 1
                || current.len() != original.len()
                || current.modified()? != original.modified()?
            {
                return Err(failure("inventory changed during repair"));
            }
            backend.set_len(0)?;
            Database::builder()
                .create_with_backend(backend)
                .map_err(failure)
        }
        result => result,
    }
}

pub(super) struct Inventory(Database);
impl Inventory {
    pub fn open(root: &Dir, mode: Mode) -> Result<Self> {
        let create = mode != Mode::Check;
        let name = super::input::FLEET_DIRECTORY;
        if create {
            match root.create_dir(name) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
        }
        let area = match root.open_dir_nofollow(name) {
            Err(e) if !create && e.kind() == io::ErrorKind::NotFound => {
                return Err(InspectionError::InventoryMissing)
            }
            other => other?,
        };
        let mut options = OpenOptions::new();
        options.read(true).write(true).follow(FollowSymlinks::No);
        let (file, created) = match area.open_with(DATABASE_FILE, &options) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !create {
                    return Err(InspectionError::InventoryMissing);
                }
                (
                    area.open_with(DATABASE_FILE, options.create_new(true))?,
                    true,
                )
            }
            other => (other?, false),
        };
        let db = open_database(file, created, mode)?;
        if !db
            .begin_read()
            .map_err(failure)?
            .list_tables()
            .map_err(failure)?
            .any(|t| redb::TableHandle::name(&t) == redb::TableHandle::name(&FILES))
        {
            if !create {
                return Err(InspectionError::InventoryMissing);
            }
            let tx = db.begin_write().map_err(failure)?;
            tx.open_table(FILES).map_err(failure)?;
            tx.commit().map_err(failure)?;
        }
        Ok(Self(db))
    }
    pub fn reader(&self) -> Result<redb::ReadOnlyTable<&'static str, &'static [u8]>> {
        self.0
            .begin_read()
            .map_err(failure)?
            .open_table(FILES)
            .map_err(failure)
    }
    pub fn lookup(
        table: &redb::ReadOnlyTable<&str, &[u8]>,
        path: &RelativePath,
        live: &Stamp,
    ) -> Result<Option<Recipe>> {
        let Some(row) = table.get(path.as_str()).map_err(failure)? else {
            return Ok(None);
        };
        let ((stamp, keys), consumed): ((Stamp, Vec<Key>), usize) =
            bincode::serde::decode_from_slice(row.value(), bincode::config::standard())
                .map_err(corrupt)?;
        if consumed != row.value().len() {
            return Err(corrupt("trailing inventory bytes"));
        }
        if &stamp != live {
            return Ok(None);
        }
        let recipe = Recipe::new(keys).map_err(corrupt)?;
        if recipe.length() != stamp.length() {
            return Err(corrupt("inventory recipe length mismatch"));
        }
        Ok(Some(recipe))
    }
    pub fn update(
        &self,
        rows: &BTreeMap<Arc<RelativePath>, LocalFile>,
        retain: Option<&flux::Goal>,
    ) -> Result<()> {
        if rows.is_empty() && retain.is_none() {
            return Ok(());
        }
        let tx = self.0.begin_write().map_err(failure)?;
        let mut changed = !rows.is_empty();
        {
            let mut table = tx.open_table(FILES).map_err(failure)?;
            if let Some(goal) = retain {
                table
                    .retain(|p, _| {
                        let keep = goal
                            .files()
                            .get_key_value(RelativePath::new(p))
                            .is_some_and(|(k, _)| k.as_str() == p);
                        changed |= !keep;
                        keep
                    })
                    .map_err(failure)?;
            }
            for (path, file) in rows {
                let data = bincode::serde::encode_to_vec(
                    (&file.stamp, file.recipe.keys()),
                    bincode::config::standard(),
                )
                .map_err(failure)?;
                table
                    .insert(path.as_str(), data.as_slice())
                    .map_err(failure)?;
            }
        }
        if changed {
            tx.commit().map_err(failure)?;
        }
        Ok(())
    }
}
