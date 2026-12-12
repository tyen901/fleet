use super::*;
use crate::input::FLEET_DIRECTORY;
use std::fs;

const REPAIR: Mode = Mode::Prepare(InventoryPolicy::RebuildCorrupt);

#[test]
fn only_explicit_repair_rebuilds_damaged_inventory() {
    let temp = tempfile::tempdir().unwrap();
    let root = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
    let area = temp.path().join(FLEET_DIRECTORY);
    let path = area.join(DATABASE_FILE);
    assert!(matches!(
        Inventory::open(&root, Mode::Check),
        Err(InspectionError::InventoryMissing)
    ));
    assert!(!area.exists());
    fs::create_dir(&area).unwrap();
    for bytes in [b"".as_slice(), b"bad signature"] {
        fs::write(&path, bytes).unwrap();
        for mode in [
            Mode::Check,
            Mode::Verify,
            Mode::Prepare(InventoryPolicy::Preserve),
        ] {
            assert!(matches!(
                Inventory::open(&root, mode),
                Err(InspectionError::InventoryCorrupt(_))
            ));
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        drop(Inventory::open(&root, REPAIR).unwrap());
        Inventory::open(&root, Mode::Check).unwrap();
    }
}

#[test]
fn repair_preserves_locked_shared_and_unsupported_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
    let path = temp.path().join(FLEET_DIRECTORY).join(DATABASE_FILE);
    let held = Inventory::open(&root, REPAIR).unwrap();
    assert!(matches!(
        Inventory::open(&root, REPAIR),
        Err(InspectionError::Inventory(_))
    ));
    drop(held);

    // redb's two commit slots follow the 64-byte header and begin with
    // the format version. Exercise actual old and future format errors.
    const FIRST_SLOT: usize = 64;
    const SLOT_SIZE: usize = 128;
    let mut data = fs::read(&path).unwrap();
    for version in [1, u8::MAX] {
        data[FIRST_SLOT] = version;
        data[FIRST_SLOT + SLOT_SIZE] = version;
        fs::write(&path, &data).unwrap();
        assert!(matches!(
            Inventory::open(&root, REPAIR),
            Err(InspectionError::Inventory(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), data);
    }

    let other = temp.path().join("unrelated");
    fs::write(&path, b"shared file").unwrap();
    fs::hard_link(&path, &other).unwrap();
    assert!(Inventory::open(&root, REPAIR).is_err());
    assert_eq!(fs::read(&other).unwrap(), b"shared file");
}

#[test]
fn database_io_failures_are_not_corruption() {
    for kind in [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::UnexpectedEof,
        io::ErrorKind::Other,
    ] {
        assert!(matches!(
            open_error(io::Error::from(kind).into()),
            InspectionError::Inventory(_)
        ));
    }
}
