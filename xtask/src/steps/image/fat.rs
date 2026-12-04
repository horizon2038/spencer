//! Work around fatfs 0.3's noncanonical dot entries in newly generated FAT32
//! volumes. This is not a repair operation for an existing user filesystem.
use anyhow::{Result, ensure};
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};

const DIRECTORY_ENTRY_BYTES: usize = 32;
const DIRECTORY_ATTRIBUTE: u8 = 0x10;
const LONG_NAME_ATTRIBUTE: u8 = 0x0f;
const DELETED_ENTRY: u8 = 0xe5;
const FAT32_CLUSTER_MASK: u32 = 0x0fff_ffff;
const FAT32_CHAIN_END: u32 = 0x0fff_fff8;
const DOT: &[u8; 11] = b".          ";
const DOTDOT: &[u8; 11] = b"..         ";

fn le16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes(bytes.try_into().expect("two-byte FAT field"))
}

fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().expect("four-byte FAT field"))
}

fn first_cluster(entry: &[u8]) -> u32 {
    u32::from(le16(&entry[20..22])) << 16 | u32::from(le16(&entry[26..28]))
}

pub(super) fn normalize_new_volume<T: Read + Write + Seek>(volume: &mut T) -> Result<()> {
    let mut boot = [0u8; 512];
    volume.seek(SeekFrom::Start(0))?;
    volume.read_exact(&mut boot)?;
    ensure!(
        &boot[510..] == [0x55, 0xaa] && le16(&boot[17..19]) == 0 && le16(&boot[22..24]) == 0,
        "expected a new FAT32 volume"
    );
    let sector_bytes = u64::from(le16(&boot[11..13]));
    let sectors_per_cluster = u64::from(boot[13]);
    let reserved = u64::from(le16(&boot[14..16]));
    let fats = u64::from(boot[16]);
    let fat_sectors = u64::from(le32(&boot[36..40]));
    let total_sectors = u64::from(le32(&boot[32..36]));
    let root = le32(&boot[44..48]);
    ensure!(
        sector_bytes == 512
            && sectors_per_cluster.is_power_of_two()
            && sectors_per_cluster <= 128
            && reserved > 0
            && (1..=2).contains(&fats)
            && fat_sectors > 0,
        "invalid FAT32 geometry"
    );
    let data_sector = reserved + fats * fat_sectors;
    ensure!(
        total_sectors > data_sector
            && total_sectors * sector_bytes <= volume.seek(SeekFrom::End(0))?,
        "FAT32 volume exceeds partition"
    );
    let clusters = (total_sectors - data_sector) / sectors_per_cluster;
    let cluster_bytes = sectors_per_cluster * sector_bytes;
    let cluster_offset = |cluster: u32| -> Result<u64> {
        ensure!(
            cluster >= 2 && u64::from(cluster) - 2 < clusters,
            "invalid directory cluster"
        );
        Ok(data_sector * sector_bytes + (u64::from(cluster) - 2) * cluster_bytes)
    };
    let mut fat = vec![0u8; (fat_sectors * sector_bytes) as usize];
    volume.seek(SeekFrom::Start(reserved * sector_bytes))?;
    volume.read_exact(&mut fat)?;
    ensure!((clusters + 2) * 4 <= fat.len() as u64, "FAT is too short");

    let mut directories = vec![(root, 0)];
    let mut visited = HashSet::new();
    let mut data = vec![0u8; cluster_bytes as usize];
    while let Some((first, parent)) = directories.pop() {
        if first != root {
            let offset = cluster_offset(first)?;
            let mut prefix = [0u8; 4 * DIRECTORY_ENTRY_BYTES];
            volume.seek(SeekFrom::Start(offset))?;
            volume.read_exact(&mut prefix)?;
            ensure!(
                prefix[11] == LONG_NAME_ATTRIBUTE
                    && prefix[75] == LONG_NAME_ATTRIBUTE
                    && &prefix[32..43] == DOT
                    && &prefix[96..107] == DOTDOT
                    && prefix[43] == DIRECTORY_ATTRIBUTE
                    && prefix[107] == DIRECTORY_ATTRIBUTE
                    && first_cluster(&prefix[32..64]) == first,
                "unexpected fatfs directory prefix"
            );
            // fatfs emits LFN("."), SFN("."), LFN(".."), SFN("..").
            // Keep the SFNs in the required first two slots, without moving
            // ordinary entries or changing any file's cluster chain.
            prefix.copy_within(32..64, 0);
            prefix.copy_within(96..128, 32);
            prefix[52..54].copy_from_slice(&((parent >> 16) as u16).to_le_bytes());
            prefix[58..60].copy_from_slice(&(parent as u16).to_le_bytes());
            prefix[64..].fill(0);
            prefix[64] = DELETED_ENTRY;
            prefix[96] = DELETED_ENTRY;
            volume.seek(SeekFrom::Start(offset))?;
            volume.write_all(&prefix)?;
        }
        let mut cluster = first;
        'chain: loop {
            ensure!(visited.insert(cluster), "directory cluster reused");
            volume.seek(SeekFrom::Start(cluster_offset(cluster)?))?;
            volume.read_exact(&mut data)?;
            for entry in data.chunks_exact(DIRECTORY_ENTRY_BYTES) {
                if entry[0] == 0 {
                    break 'chain;
                }
                if entry[0] == DELETED_ENTRY
                    || entry[11] & DIRECTORY_ATTRIBUTE == 0
                    || &entry[..11] == DOT
                    || &entry[..11] == DOTDOT
                {
                    continue;
                }
                let parent = if first == root { 0 } else { first };
                directories.push((first_cluster(entry), parent));
            }
            let index = cluster as usize * 4;
            let next = le32(&fat[index..index + 4]) & FAT32_CLUSTER_MASK;
            if next >= FAT32_CHAIN_END {
                break;
            }
            cluster = next;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn canonical_dot_entries_preserve_files_and_long_names() {
        let mut disk = Cursor::new(vec![0u8; 64 * 1024 * 1024]);
        fatfs::format_volume(
            &mut disk,
            fatfs::FormatVolumeOptions::new().fat_type(fatfs::FatType::Fat32),
        )
        .unwrap();
        disk.set_position(0);
        let fs = fatfs::FileSystem::new(&mut disk, fatfs::FsOptions::new()).unwrap();
        {
            let root = fs.root_dir();
            let efi = root.create_dir("EFI").unwrap();
            let boot = efi.create_dir("BOOT").unwrap();
            root.create_dir("empty directory").unwrap();
            for index in 0..30 {
                boot.create_file(&format!("long filename {index}.efi"))
                    .unwrap()
                    .write_all(b"unchanged payload")
                    .unwrap();
            }
            boot.create_dir("nested after files")
                .unwrap()
                .create_file("payload.dat")
                .unwrap()
                .write_all(b"nested payload")
                .unwrap();
        }
        fs.stats().unwrap();
        fs.unmount().unwrap();
        normalize_new_volume(&mut disk).unwrap();

        let bytes = disk.get_ref();
        let data_sector = u64::from(le16(&bytes[14..16]))
            + u64::from(bytes[16]) * u64::from(le32(&bytes[36..40]));
        let sector_bytes = u64::from(le16(&bytes[11..13]));
        let cluster_bytes = u64::from(bytes[13]) * sector_bytes;
        // format_volume uses cluster 2 for root, then these three directories
        // are allocated before any file, independently of directory entry size.
        for (cluster, parent) in [(3, 0), (4, 3), (5, 0)] {
            let offset = (data_sector * sector_bytes + (cluster - 2) * cluster_bytes) as usize;
            assert_eq!(&bytes[offset..offset + 11], DOT);
            assert_eq!(&bytes[offset + 32..offset + 43], DOTDOT);
            assert_eq!(first_cluster(&bytes[offset..offset + 32]), cluster as u32);
            assert_eq!(first_cluster(&bytes[offset + 32..offset + 64]), parent);
        }
        disk.set_position(0);
        let fs = fatfs::FileSystem::new(&mut disk, fatfs::FsOptions::new()).unwrap();
        {
            let root = fs.root_dir();
            root.open_dir("empty directory").unwrap();
            for index in 0..30 {
                let mut contents = Vec::new();
                root.open_file(&format!("EFI/BOOT/long filename {index}.efi"))
                    .unwrap()
                    .read_to_end(&mut contents)
                    .unwrap();
                assert_eq!(contents, b"unchanged payload");
            }
            let mut contents = Vec::new();
            root.open_file("EFI/BOOT/nested after files/payload.dat")
                .unwrap()
                .read_to_end(&mut contents)
                .unwrap();
            assert_eq!(contents, b"nested payload");
        }
        fs.unmount().unwrap();
    }
}
